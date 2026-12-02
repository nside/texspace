//! Global shard routing (`router.txg` ATTR + ADMIN prominence) and query span generation.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::Result;
use texspace_spatial::haversine_meters;
use texspace_text::{
    decompound_street_variants, fuzzy_canonicalize_suffix_subseq, is_bare_street_affix,
    is_international_postal_token, normalize_attribute, romanize_to_latin_variants,
    strip_directional_affix,
};
use texspace_text::query_parse::*;

use crate::codec::BlockRef;
use crate::format::*;
use super::cache::TxgCache;
use super::types::*;

#[derive(Clone, Debug)]
pub(super) struct SpanCandidate {
    pub(super) start: usize,
    pub(super) len: usize,
    pub(super) mask: u64,
    pub(super) raw_norm: String,
    /// `(lookup_norm, text_score, is_exact, is_coemit)`
    pub(super) lookups: Vec<(String, f64, bool, bool)>,
}


pub(super) fn build_query_spans(tokens: &[String], unit_mask: u64, paren_mask: u64) -> Vec<SpanCandidate> {
    let subseqs = enumerate_subsequences_with_paren(tokens, 8, unit_mask, paren_mask);
    let mut out = Vec::with_capacity(subseqs.len());
    for sub in subseqs {
        if sub.text.len() < 2 {
            continue;
        }
        let mut lookups: Vec<(String, f64, bool, bool)> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut push_lk = |norm: String, score: f64, exact: bool, coemit: bool| {
            if norm.len() >= 2 && seen.insert(norm.clone()) {
                lookups.push((norm, score, exact, coemit));
            }
        };

        // 1a. Standalone 3-letter ASCII IATA airport code priority (`"lhr"` -> `"lhr airport"`):
        // checked before the bare 3-letter token so `router.txg` routes directly to the exact
        // airport shard (avoiding Arabic/street transliteration collisions), while non-airport
        // 3-letter codes like `"nyc"` fall straight through to the verbatim token.
        if tokens.len() == 1
            && sub.len == 1
            && sub.text.len() == 3
            && sub.text.bytes().all(|b| b.is_ascii_alphabetic())
        {
            push_lk(format!("{} airport", sub.text), 1.0, true, true);
        }

        // 1a2. Spaced Canadian (`"h3b 2y5"` -> `"h3b2y5"`) & Dutch (`"1012 js"` -> `"1012js"`)
        // fine unit postcodes: emit compact form as exact co-emit before verbatim so both
        // `router.txg` and the target shard resolve the exact unit postcode directly.
        if sub.len == 2 {
            if let Some(glued) = spaced_fine_postcode_glued(&sub.text) {
                push_lk(glued, 1.0, true, true);
            }
        }

        // 1b. Verbatim exact subsequence.
        push_lk(sub.text.clone(), 1.0, true, false);

        // 2. Co-emitted structural street aliases (directional swaps, Romance article drops,
        //    North American highways + NB/SB/EB/WB/SVRD frontage roads, Germanic decompounding).
        //    Keep synthetic divided-highway `eastbound`/`westbound`/`northbound`/`southbound`
        //    aliases below the base highway score when the query did NOT specify `nb`/`sb`/`eb`/`wb`,
        //    so `5145 N FM 620` prefers `North Farm to Market 620` while still resolving
        //    `11300 E US 290 Hwy` -> `East United States Highway 290 Westbound`!
        let query_has_bound = sub.text.split_whitespace().any(|t| {
            matches!(
                t,
                "nb" | "sb" | "eb" | "wb" | "northbound" | "southbound" | "eastbound" | "westbound"
            )
        });
        if sub.len >= 2 {
            for alias in street_coemit_aliases(&sub.text)
                .into_iter()
                .chain(decompound_street_variants(&sub.text))
            {
                let is_synthetic_bound = !query_has_bound
                    && (alias.ends_with(" eastbound")
                        || alias.ends_with(" westbound")
                        || alias.ends_with(" northbound")
                        || alias.ends_with(" southbound"));
                if is_synthetic_bound {
                    push_lk(alias, 0.94, false, true);
                } else {
                    push_lk(alias, 0.99, true, true);
                }
            }
        } else {
            for alias in decompound_street_variants(&sub.text) {
                push_lk(alias, 0.99, true, true);
            }
        }

        // 3. Compound variants (transit station aliases, Lithuanian/intl suffixes, merged/split
        //    compound names, Dutch `2012st` <-> `2012 st`).
        for cand in generate_compound_variants(&sub, false) {
            let coemit = cand.contains("bound")
                || cand.contains("service rd")
                || cand.contains("station");
            push_lk(cand, 0.96, false, coemit);
        }

        // 4. Fuzzy street-suffix canonicalization (`"fell streat"` -> `"fell st"`).
        if let Some(fixed) = fuzzy_canonicalize_suffix_subseq(&sub.text) {
            push_lk(fixed, 0.94, false, false);
        }

        // 5. Stripped directional prefix fallback (`"n mission st"` -> `"mission st"`).
        if let Some(stripped) = strip_directional_affix(&sub.text) {
            push_lk(stripped, 0.92, false, false);
        }

        // 6. Non-Latin romanization variants.
        if !sub.text.is_ascii() {
            for rom in romanize_to_latin_variants(&sub.text) {
                let rn = normalize_attribute(&rom);
                push_lk(rn, 0.95, false, true);
            }
        }

        out.push(SpanCandidate {
            start: sub.start,
            len: sub.len,
            mask: sub.mask,
            raw_norm: sub.text,
            lookups,
        });
    }
    out
}

pub(super) type RoutedShardList = Vec<(String, Option<u32>)>;

pub(super) fn route_query_shards(
    router_path: &str,
    router: &RouterRoot,
    cache: &mut TxgCache,
    tokens: &[String],
    spans: &[SpanCandidate],
    focus_pt: Option<(f64, f64)>,
    missing: &mut Vec<RangeReq>,
) -> Result<Option<RoutedShardList>> {
    let is_admin_prominence_span = |sc: &SpanCandidate| -> bool {
        (1..=3).contains(&sc.len)
            && sc.raw_norm.len() >= 2
            && !sc.raw_norm.bytes().all(|b| b.is_ascii_digit())
            && !texspace_text::is_stopword(&sc.raw_norm)
            && !sc
                .raw_norm
                .split_whitespace()
                .last()
                .is_some_and(is_bare_street_affix)
    };

    let mut needed: Vec<BlockRef> = Vec::new();
    let mut needed_admin: Vec<BlockRef> = Vec::new();
    for sc in spans {
        if should_skip_attr_span(tokens, sc.start, sc.len, &sc.raw_norm) {
            continue;
        }
        // In router.txg, only look up primary verbatim + structural exact/co-emit aliases.
        for (lk, score, is_exact, is_coemit) in &sc.lookups {
            if !*is_exact && !*is_coemit && *score < 0.95 {
                continue;
            }
            if let Some(f) = router.find_attr_block(lk) {
                if !needed.contains(&f.block) {
                    needed.push(f.block);
                }
            }
        }
        // Piggyback `router.txg` global ADMIN prominence blocks in the exact same parallel RTT.
        if is_admin_prominence_span(sc) {
            for f in router.find_admin_prefix_blocks(&sc.raw_norm, 2) {
                if !needed_admin.contains(&f.block) {
                    needed_admin.push(f.block);
                }
            }
        }
    }
    let mut block_map: HashMap<u64, Vec<AttrShardRow>> = HashMap::new();
    for bref in needed {
        if let Some(rows) =
            cache.get_router_attr_block(router_path, router.compression, bref, missing)?
        {
            block_map.insert(bref.offset, rows);
        }
    }
    let mut admin_block_map: HashMap<u64, Vec<RouterAdminRow>> = HashMap::new();
    for bref in needed_admin {
        if let Some(rows) =
            cache.get_router_admin_block(router_path, router.compression, bref, missing)?
        {
            admin_block_map.insert(bref.offset, rows);
        }
    }
    if !missing.is_empty() {
        return Ok(None);
    }

    let lookup_mask = |key: &str| -> Option<u128> {
        let f = router.find_attr_block(key)?;
        let rows = block_map.get(&f.block.offset)?;
        let idx = rows.binary_search_by(|r| r.attr_norm.as_str().cmp(key)).ok()?;
        Some(rows[idx].shard_mask)
    };

    // Identify tokens covered by a matched 2-token street phrase (`"baker st"`) so incidental
    // 1-token town collisions (`"baker"`) are down-weighted.
    let mut street_phrase_mask = 0u64;
    for sc in spans {
        if sc.len != 2 {
            continue;
        }
        let ends_street = sc
            .raw_norm
            .split_whitespace()
            .last()
            .is_some_and(is_bare_street_affix);
        if !ends_street {
            continue;
        }
        if sc.lookups.iter().any(|(lk, _, _, _)| lookup_mask(lk).is_some()) {
            street_phrase_mask |= sc.mask;
        }
    }

    let n = router.shards.len();
    let mut shard_masks: Vec<u64> = vec![0u64; n];
    let mut shard_weight: Vec<f64> = vec![0.0; n];
    let mut shard_has_postal: Vec<bool> = vec![false; n];

    for sc in spans {
        if should_skip_attr_span(tokens, sc.start, sc.len, &sc.raw_norm) {
            continue;
        }

        let is_postal_sub = (sc.len == 1
            && (is_international_postal_token(&sc.raw_norm)
                || (sc.raw_norm.len() == 4
                    && sc.raw_norm.bytes().all(|b| b.is_ascii_digit())
                    && sc.start > 0)))
            || (sc.len == 2
                && sc.raw_norm.len() >= 6
                && sc
                    .raw_norm
                    .split_whitespace()
                    .all(|p| p.bytes().all(|b| b.is_ascii_alphanumeric()))
                && sc.raw_norm.bytes().any(|b| b.is_ascii_digit())
                && is_international_postal_token(&sc.raw_norm.replace(' ', "")));

        let Some(sm) = sc.lookups.iter().find_map(|(lk, _, _, _)| lookup_mask(lk)) else {
            continue;
        };
        let shard_cnt = sm.count_ones().max(1) as f64;
        let subspan_factor = if sc.len == 1 && (sc.mask & street_phrase_mask) == sc.mask {
            0.15
        } else {
            1.0
        };
        let base_w = (sc.len as f64).min(2.0) / shard_cnt;
        let weight = if is_postal_sub {
            base_w.max(0.55) * subspan_factor
        } else {
            base_w * subspan_factor
        };

        let mut m = sm;
        while m != 0 {
            let bit = m.trailing_zeros() as usize;
            if bit < n {
                shard_masks[bit] |= sc.mask;
                shard_weight[bit] += weight;
                if is_postal_sub {
                    shard_has_postal[bit] = true;
                }
            }
            m &= m - 1;
        }

        // Global admin prominence tiebreak from `router.txg` `ADMIN` rows (mirrors SQLite Router v3
        // `top_shards` prominence weighting): only fires when `pop_q8` genuinely differentiates shards
        // (never on uniform country-wide ties like `"united states"` inside a multi-token address).
        // When the entire query IS a standalone country/region/city (`sc.len == tokens.len()`),
        // always use admin prominence + centroid-shard selection so `"France"` / `"California"` /
        // `"Canada"` route directly to their own shard instead of an alphabetical street collision.
        if shard_cnt > 1.0 && is_admin_prominence_span(sc) {
            let is_standalone_span = sc.len == tokens.len();
            let mut best_by_shard: BTreeMap<usize, (u8, u8, f64, f64)> = BTreeMap::new();
            for f in router.find_admin_prefix_blocks(&sc.raw_norm, 2) {
                if let Some(rows) = admin_block_map.get(&f.block.offset) {
                    for r in rows {
                        if r.name_norm == sc.raw_norm {
                            let sid = r.shard_idx as usize;
                            if sid < n && (sm & (1u128 << sid)) != 0 {
                                best_by_shard
                                    .entry(sid)
                                    .and_modify(|e| {
                                        if r.pop_q8 > e.0 || (r.pop_q8 == e.0 && r.layer < e.1) {
                                            *e = (r.pop_q8, r.layer, r.lat, r.lon);
                                        }
                                    })
                                    .or_insert((r.pop_q8, r.layer, r.lat, r.lon));
                            }
                        }
                    }
                }
            }
            if !best_by_shard.is_empty() {
                let mut top: Vec<(usize, u8, u8, f64, f64)> = best_by_shard
                    .iter()
                    .map(|(&sid, &(pop, lyr, la, lo))| (sid, pop, lyr, la, lo))
                    .collect();
                top.sort_by(|a, b| {
                    b.1.cmp(&a.1)
                        .then_with(|| a.2.cmp(&b.2))
                        .then_with(|| a.0.cmp(&b.0))
                });
                let total_admin_shards = top.len();
                let top_pop = top[0].1;
                let center_sid = if is_standalone_span && top[0].2 <= 3 {
                    pick_shard_for_point(&router.shards, top[0].3, top[0].4)
                        .and_then(|s| router.shards.iter().position(|x| x.rel_path == s.rel_path))
                } else {
                    None
                };
                top.truncate(6);
                let low_pop = top.last().map(|t| t.1).unwrap_or(0);
                let uniform_country_tie = !is_standalone_span
                    && total_admin_shards > 8
                    && top_pop <= low_pop.saturating_add(6);
                let has_contrast = is_standalone_span
                    || (!uniform_country_tie
                        && (shard_cnt <= 6.0
                            || top_pop > low_pop.saturating_add(6)
                            || total_admin_shards < shard_cnt as usize));
                if has_contrast {
                    for (sid, pop_u8, layer, _, _) in top {
                        let p = (pop_u8 as f64) / 255.0;
                        let layer_mult = if layer <= 3 {
                            if is_standalone_span { 1.4 } else { 1.0 }
                        } else {
                            0.45
                        };
                        shard_weight[sid] += p * p * 1.80 * layer_mult * subspan_factor;
                    }
                    if let Some(csid) = center_sid {
                        if best_by_shard.contains_key(&csid) {
                            shard_weight[csid] += 0.85;
                        }
                    }
                }
            }
        }
    }

    // Co-occurrence boost: a shard matching BOTH a postal code AND >= 1 other token gets +1.25.
    for i in 0..n {
        if shard_has_postal[i] && shard_masks[i].count_ones() >= 2 {
            shard_weight[i] += 1.25;
        }
    }

    let mut ranked: Vec<(usize, u32, f64)> = (0..n)
        .filter(|&i| shard_masks[i] != 0)
        .map(|i| {
            let cov = shard_masks[i].count_ones();
            let prox = focus_pt
                .map(|(la, lo)| {
                    let d_km = dist_to_shard_bbox_km(la, lo, &router.shards[i]);
                    2.5 / (1.0 + d_km / 60.0)
                })
                .unwrap_or(0.0);
            (i, cov, shard_weight[i] + prox)
        })
        .collect();
    // Rank by weighted score + coverage together so a single lucky noisy POI on another continent
    // cannot beat a shard with matching postcode + city + country!
    ranked.sort_by(|a, b| {
        let sa = (a.1 as f64) * 1.15 + a.2;
        let sb = (b.1 as f64) * 1.15 + b.2;
        sb.total_cmp(&sa)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.0.cmp(&b.0))
    });

    let take_n = if ranked.len() >= 2
        && ranked[0].1 > ranked[1].1
        && ranked[0].2 >= ranked[1].2
    {
        1
    } else if ranked.len() >= 3
        && ranked[2].1 >= ranked[0].1
        && ((ranked[0].1 as f64) * 1.15 + ranked[0].2)
            - ((ranked[2].1 as f64) * 1.15 + ranked[2].2)
            < 0.35
    {
        3
    } else {
        ranked.len().min(2)
    };
    let max_cov = ranked.iter().map(|r| r.1).max().unwrap_or(0);
    let mut out: Vec<(String, Option<u32>)> = ranked
        .iter()
        .take(take_n)
        .map(|&(i, _, _)| {
            let s = &router.shards[i];
            (s.rel_path.clone(), Some(s.shard_root_end))
        })
        .collect();

    // When a focus point is provided, ensure the enclosing focus shard is eligible if it matches
    // within 1 token of `max_cov` (prevents a single remote token coincidence from locking out
    // the visitor's own shard while avoiding local fan-out on explicit multi-token foreign queries).
    if let Some((la, lo)) = focus_pt {
        if let Some(s) = pick_shard_for_point(&router.shards, la, lo) {
            let already = out.iter().any(|(p, _)| p == &s.rel_path);
            let local_cov = router
                .shards
                .iter()
                .position(|x| x.rel_path == s.rel_path)
                .map(|i| shard_masks[i].count_ones())
                .unwrap_or(0);
            if !already && (out.is_empty() || (local_cov > 0 && local_cov + 1 >= max_cov)) {
                out.push((s.rel_path.clone(), Some(s.shard_root_end)));
            }
        }
    }
    Ok(Some(out))
}


pub(super) fn pick_shard_for_point(
    shards: &[ShardCatalogEntry],
    lat: f64,
    lon: f64,
) -> Option<&ShardCatalogEntry> {
    shards
        .iter()
        .filter(|s| lat >= s.min_lat && lat <= s.max_lat && lon >= s.min_lon && lon <= s.max_lon)
        .min_by(|a, b| {
            let area_a = (a.max_lat - a.min_lat).abs() * (a.max_lon - a.min_lon).abs();
            let area_b = (b.max_lat - b.min_lat).abs() * (b.max_lon - b.min_lon).abs();
            area_a.total_cmp(&area_b)
        })
        .or_else(|| {
            shards.iter().min_by(|a, b| {
                dist_to_shard_bbox_km(lat, lon, a).total_cmp(&dist_to_shard_bbox_km(lat, lon, b))
            })
        })
}

pub(super) fn dist_to_shard_bbox_km(lat: f64, lon: f64, s: &ShardCatalogEntry) -> f64 {
    let cla = lat.clamp(s.min_lat, s.max_lat);
    let clo = lon.clamp(s.min_lon, s.max_lon);
    haversine_meters(lat, lon, cla, clo) / 1000.0
}

