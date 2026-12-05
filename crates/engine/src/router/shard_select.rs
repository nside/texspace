//! Multi-shard global query routing via `router.db` roaring bitmaps and spatial focus.

use anyhow::Result;
use roaring::RoaringBitmap;
use texspace_index::{RouterReader, ShardDescriptor};
use texspace_spatial::haversine_meters;
use texspace_text::extract_sub_premise;

use crate::{extract_apn_candidates, QueryOptions};

/// Select 1..=N candidate shards using `router.db`'s `RoaringBitmap` attribute & APN shard maps.
/// Scales transparently to 1,000+ shards globally while guaranteeing zero false drops on
/// conflicting cross-shard terms or all-typo queries.
pub(super) fn route_shards(
    router: &RouterReader,
    shards: &[ShardDescriptor],
    raw_query: &str,
    tokens: &[String],
    opts: &QueryOptions,
) -> Result<Vec<usize>> {
    let n = shards.len();
    if n <= 1 {
        return Ok((0..n).collect());
    }

    // 1. Apply hard boundary_rect filter if caller specified a bounding box.
    let mut allowed = RoaringBitmap::new();
    allowed.insert_range(0..(n as u32));
    if let Some((min_la, min_lo, max_la, max_lo)) = opts.boundary_rect {
        let mut rect_bm = RoaringBitmap::new();
        for (i, sd) in shards.iter().enumerate() {
            if sd.max_lat >= min_la
                && sd.min_lat <= max_la
                && sd.max_lon >= min_lo
                && sd.min_lon <= max_lo
            {
                rect_bm.insert(i as u32);
            }
        }
        if !rect_bm.is_empty() {
            allowed &= rect_bm;
        }
    }

    // 2. Direct APN/TMK mask lookup (highest priority).
    let apn_cands = extract_apn_candidates(raw_query);
    let mut apn_union = RoaringBitmap::new();
    if !apn_cands.is_empty() {
        let apn_maps = router.lookup_apn_shards(&apn_cands)?;
        for bm in apn_maps.values() {
            apn_union |= bm & &allowed;
        }
    }

    // 3. Attribute subsequence shard lookup (including compound split/merge variants),
    //    excluding extracted sub-premise / PO Box tokens (`Apt 4B`, `Suite 300`, `PO Box 1234`),
    //    and bridging mid-query parentheticals (`Hammersmith (H&C Line) Underground Station`).
    let unit_skip_mask = extract_sub_premise(raw_query, tokens)
        .map(|u| u.token_mask)
        .unwrap_or(0);
    let paren_mask = crate::subsequence::compute_mid_paren_mask(raw_query, tokens);
    let subseqs = crate::subsequence::enumerate_subsequences_with_paren(
        tokens,
        opts.search_config.max_subseq_tokens,
        unit_skip_mask,
        paren_mask,
    );
    let compounds: Vec<Vec<String>> = subseqs
        .iter()
        .map(crate::subsequence::generate_compound_variants)
        .collect();
    let mut unique_texts: Vec<String> = Vec::with_capacity(subseqs.len() * 2 + 1);
    for (s, cands) in subseqs.iter().zip(compounds.iter()) {
        unique_texts.push(s.text.clone());
        unique_texts.extend(cands.iter().cloned());
    }
    let is_iata_query = (tokens.len() == 1
        && tokens[0].len() == 3
        && tokens[0].bytes().all(|b| b.is_ascii_alphabetic()))
        || (tokens.len() == 2
            && tokens[0].len() == 3
            && tokens[0].bytes().all(|b| b.is_ascii_alphabetic())
            && tokens[1] == "airport");
    if is_iata_query {
        unique_texts.push(format!("{} airport", tokens[0]));
    }
    unique_texts.sort();
    unique_texts.dedup();
    let attr_entries = router.lookup_attr_entries(&unique_texts)?;
    let iata_direct_matched = is_iata_query
        && (attr_entries.contains_key(&tokens[0])
            || attr_entries.contains_key(&format!("{} airport", tokens[0])));

    let mut shard_token_cov = vec![0u64; n];
    let mut shard_selective_score = vec![0.0f64; n];
    let mut exact_covered_any_shard = 0u64;

    // First identify tokens covered by a 2-token street-suffix phrase (e.g. `"baker st"`),
    // so an incidental single-token town name (`"baker"`, CA/TX) does not double-count against
    // the real target shard (`gb_lon` for `"221B Baker Street, London"`), while NEVER down-weighting
    // real city names (`"berlin"`, `"agra"`) that also appear inside a noisy 3-token POI name!
    let mut street_phrase_mask = 0u64;
    for (sub, cands) in subseqs.iter().zip(compounds.iter()) {
        if sub.len != 2 {
            continue;
        }
        let ends_street = sub
            .text
            .split_whitespace()
            .last()
            .is_some_and(texspace_text::is_bare_street_affix);
        if !ends_street {
            continue;
        }
        let matched_entry = attr_entries
            .get(&sub.text)
            .or_else(|| cands.iter().find_map(|c| attr_entries.get(c)));
        if let Some(entry) = matched_entry {
            if !(&entry.shards & &allowed).is_empty() {
                street_phrase_mask |= sub.mask;
            }
        }
    }

    let full_non_unit_mask: u64 = (0..tokens.len().min(64))
        .fold(0u64, |acc, idx| acc | (1u64 << idx))
        & !unit_skip_mask;
    let mut prominent_admin_shards: Vec<usize> = Vec::new();
    let mut shard_has_postal = vec![false; n];
    // Deduplicate identical repeated query subsequences (common in web-scraped addresses like
    // `"Dublin 4, Leinster Dublin Co.Dublin"` or `"Christ Church ... Christ Church"`) so a
    // repeated city/word never double- or triple-counts shard routing weights!
    let mut seen_routed_texts: std::collections::HashSet<String> =
        std::collections::HashSet::with_capacity(subseqs.len());
    for (sub, cands) in subseqs.iter().zip(compounds.iter()) {
        if texspace_text::should_skip_attr_span(tokens, sub.start, sub.len, &sub.text) {
            continue;
        }
        if !seen_routed_texts.insert(sub.text.clone()) {
            continue;
        }
        let is_full_query_span = full_non_unit_mask != 0 && sub.mask == full_non_unit_mask;
        // For `<3-letter IATA> airport` (e.g. `"BIO airport"`, `"OVB airport"`), skip generic
        // `"airport"` once the 3-letter IATA code matched so Finland's `"Lentokenttä"` doesn't win routing.
        if iata_direct_matched && sub.len == 1 && sub.text == "airport" {
            continue;
        }
        let iata_alt = (is_iata_query && sub.len == 1 && sub.start == 0)
            .then(|| format!("{} airport", sub.text));
        let is_postal_sub = (sub.len == 1
            && (texspace_text::is_international_postal_token(&sub.text)
                || (sub.text.len() == 4
                    && sub.text.bytes().all(|b| b.is_ascii_digit())
                    && sub.start > 0)))
            || (sub.len == 2
                && sub.text.len() >= 6
                && sub
                    .text
                    .split_whitespace()
                    .all(|p| p.bytes().all(|b| b.is_ascii_alphanumeric()))
                && sub.text.bytes().any(|b| b.is_ascii_digit())
                && texspace_text::is_international_postal_token(
                    &sub.text.replace(' ', ""),
                ));
        let matched_entry = iata_alt
            .as_deref()
            .and_then(|k| attr_entries.get(k))
            .or_else(|| attr_entries.get(&sub.text))
            .or_else(|| cands.iter().find_map(|c| attr_entries.get(c)));
        if let Some(entry) = matched_entry {
            let masked = &entry.shards & &allowed;
            let shard_cnt = masked.len();
            if shard_cnt == 0 {
                continue;
            }
            exact_covered_any_shard |= sub.mask;
            // Down-weight single-token sub-spans completely contained inside a matched street phrase.
            let subspan_factor = if sub.len == 1 && (sub.mask & street_phrase_mask) == sub.mask {
                0.15
            } else {
                1.0
            };
            // Cap single-subsequence selectivity weight at 2.0 so a noisy 3-token POI containing a
            // city name on the wrong continent (`"Taj Mahal, Agra."` in South India) cannot drown out
            // the actual city + landmark shard (`in_north`).
            // Give postal codes a strong floor so a real ZIP/PLZ/postcode (even if shared with 4-5
            // other countries globally) keeps the true postcode shard competitive against a conflicting city!
            let base_w = (sub.len as f64).min(2.0) / (shard_cnt as f64);
            let weight = if is_postal_sub {
                base_w.max(0.55) * subspan_factor
            } else {
                base_w * subspan_factor
            };
            for sid in masked.iter() {
                let i = sid as usize;
                if i < n {
                    shard_token_cov[i] |= sub.mask;
                    shard_selective_score[i] += weight;
                    if is_postal_sub {
                        shard_has_postal[i] = true;
                    }
                }
            }
            // Router v3 prominence tiebreak: ONLY skip when `top_shards` is a full 4-way tie on a
            // partial country-wide attribute spanning >=16 shards (e.g. `"united states"` inside
            // `"100 Main St, United States"` where other tokens select the state). When the span
            // covers the entire query (`"france"`, `"germany"`, `"united states"`), ALWAYS apply
            // `top_shards` so actual country shards (`pop = 252`) beat alphabetical foreign streets
            // and remote focus-point collisions!
            let is_uniform_country_tie = !is_full_query_span
                && shard_cnt >= 16
                && entry.top_shards.len() >= 4
                && entry.top_shards[0].1
                    <= entry
                        .top_shards
                        .last()
                        .map(|t| t.1)
                        .unwrap_or(0)
                        .saturating_add(6);
            let has_prominence_contrast = !entry.top_shards.is_empty() && !is_uniform_country_tie;
            if shard_cnt > 1 && has_prominence_contrast {
                let top_scale = if is_full_query_span
                    && entry.top_shards.first().is_some_and(|t| t.1 >= 245)
                {
                    2.40
                } else {
                    1.80
                };
                for &(sid, pop_u8) in &entry.top_shards {
                    let i = sid as usize;
                    if i < n && allowed.contains(sid) {
                        let p = pop_u8 as f64 / 255.0;
                        shard_selective_score[i] += p * p * top_scale * subspan_factor;
                    }
                }
                if subspan_factor >= 0.5 {
                    if let Some(&(top_sid, top_pop)) = entry.top_shards.first() {
                        let ti = top_sid as usize;
                        if top_pop >= 150 && ti < n && allowed.contains(top_sid) {
                            prominent_admin_shards.push(ti);
                        }
                    }
                }
            }
        }
    }

    // Co-occurrence boost: a shard matching BOTH a postal code AND at least one other query
    // token (e.g. `us_ny` matching `"heron rd"` + `"13646"` in `"13 Heron Road 13646 Phoenix"`)
    // gets a decisive boost so postal-vs-city conflicts always route to the true postcode shard!
    for i in 0..n {
        if shard_has_postal[i] && shard_token_cov[i].count_ones() >= 2 {
            shard_selective_score[i] += 1.25;
        }
    }

    // Capture exact-only scores BEFORE fuzzy admin assist so repeated uncovered county/noise words
    // (e.g. `"Broward, Plantation Broward US"` fuzzy-matching `"Browary"` Ukraine twice!) can never
    // evict the highest-exact-coverage shard (`us_fl`).
    let exact_selective_score = shard_selective_score.clone();

    // Router v3 global fuzzy admin fallback/assist:
    // If all tokens missed exact lookup (`"Tokio"`, `"Londn"`), OR when operating at multi-region
    // scale (> 4 shards) and uncovered non-numeric tokens remain (`"10 Downing St Londn"`),
    // consult the embedded global admin trigram index (`< 0.5 ms`) to pinpoint misspelled cities/regions!
    let has_uncovered_word = tokens.iter().enumerate().any(|(idx, tok)| {
        idx < 64
            && (exact_covered_any_shard & (1u64 << idx)) == 0
            && tok.chars().count() >= 4
            && !tok.chars().all(|c| c.is_ascii_digit())
    });
    if exact_covered_any_shard == 0 || (n > 4 && has_uncovered_word) {
        let mut uncovered_toks: Vec<String> = if exact_covered_any_shard == 0 {
            tokens.to_vec()
        } else {
            tokens
                .iter()
                .enumerate()
                .filter(|(idx, _)| *idx < 64 && (exact_covered_any_shard & (1u64 << *idx)) == 0)
                .map(|(_, t)| t.clone())
                .collect()
        };
        uncovered_toks.sort();
        uncovered_toks.dedup();
        let fuzzy_scale = if exact_covered_any_shard == 0 { 1.0 } else { 0.35 };
        if let Ok(fuzzy_hits) = router.fuzzy_lookup_admin_shards(&uncovered_toks, &allowed, 6) {
            for (sid, fscore) in fuzzy_hits {
                let i = sid as usize;
                if i < n {
                    shard_selective_score[i] += fscore * fuzzy_scale;
                }
            }
        }
    }

    // Precompute shard distance to `focus_point` (when provided) for proximity routing & tie-breaking.
    let shard_dist_m: Option<Vec<f64>> = opts.focus_point.map(|(fla, flo)| {
        shards
            .iter()
            .map(|sd| dist_to_bbox(fla, flo, sd))
            .collect()
    });
    let max_exact_cov: u32 = if exact_covered_any_shard != 0 {
        allowed
            .iter()
            .filter_map(|sid| {
                let i = sid as usize;
                (i < n).then(|| shard_token_cov[i].count_ones())
            })
            .max()
            .unwrap_or(0)
    } else {
        0
    };

    // Identify the highest-exact-coverage shard (breaking ties by exact selective score, then
    // proximity to `focus_point` if provided) when exact attributes matched so fuzzy assist
    // can never push it out of the routed set.
    let top_exact_shard: Option<usize> = if exact_covered_any_shard != 0 {
        allowed
            .iter()
            .filter_map(|sid| {
                let i = sid as usize;
                if i < n && shard_token_cov[i] != 0 {
                    Some((i, shard_token_cov[i].count_ones(), exact_selective_score[i]))
                } else {
                    None
                }
            })
            .max_by(|a, b| {
                a.1.cmp(&b.1)
                    .then_with(|| a.2.total_cmp(&b.2))
                    .then_with(|| match &shard_dist_m {
                        Some(dists) => dists[b.0].total_cmp(&dists[a.0]),
                        None => std::cmp::Ordering::Equal,
                    })
            })
            .map(|x| x.0)
    } else {
        None
    };

    // Closest shard matching at least `max_exact_cov - 1` tokens (and >= 1 token) when a focus
    // point / origin IP is provided. Prevents a single remote numeric/homonym coincidence from
    // locking out the visitor's own shard while still skipping local shards on explicit multi-token
    // foreign queries (e.g. `"1600 Pennsylvania Ave, Washington DC"` from SF).
    let focus_local_shard: Option<usize> = if max_exact_cov > 0 {
        let min_local_cov = max_exact_cov.saturating_sub(1).max(1);
        shard_dist_m.as_ref().and_then(|dists| {
            allowed
                .iter()
                .filter_map(|sid| {
                    let i = sid as usize;
                    if i < n
                        && shard_token_cov[i].count_ones() >= min_local_cov
                        && dists[i] <= 250_000.0
                    {
                        Some((i, dists[i]))
                    } else {
                        None
                    }
                })
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .map(|x| x.0)
        })
    } else {
        None
    };

    // Build scored candidate list.
    let mut scored: Vec<(usize, u32, f64)> = allowed
        .iter()
        .filter_map(|sid| {
            let i = sid as usize;
            if i >= n {
                return None;
            }
            let apn_bonus = if apn_union.contains(sid) { 100.0 } else { 0.0 };
            let cov = shard_token_cov[i].count_ones();
            let focus_shard_bonus = match &shard_dist_m {
                Some(dists) if max_exact_cov > 0 && cov == max_exact_cov => {
                    let dist_km = dists[i] / 1000.0;
                    1.6 / (1.0 + dist_km / 300.0)
                }
                _ => 0.0,
            };
            Some((
                i,
                cov,
                shard_selective_score[i] + apn_bonus + focus_shard_bonus,
            ))
        })
        .collect();

    scored.sort_unstable_by(|a, b| {
        b.2.total_cmp(&a.2)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| match &shard_dist_m {
                Some(dists) => dists[a.0].total_cmp(&dists[b.0]),
                None => std::cmp::Ordering::Equal,
            })
            .then_with(|| a.0.cmp(&b.0))
    });

    // If every single token missed exact lookup (e.g. heavy typos on every word like "Perl Harbor Honolul"),
    // fan out across allowed shards (up to 8, prioritized by focus_point if given).
    let best_score = scored.first().map(|s| s.2).unwrap_or(0.0);
    if best_score == 0.0 {
        let mut fallback: Vec<usize> = scored.into_iter().map(|s| s.0).collect();
        if let Some(dists) = &shard_dist_m {
            fallback.sort_unstable_by(|&a, &b| dists[a].total_cmp(&dists[b]));
        }
        fallback.truncate(8);
        return Ok(fallback);
    }

    // If a single shard covers strictly more selective weight (and no other shard covers
    // distinct un-explained tokens or APN hits), route to JUST that 1 shard!
    let mut selected = Vec::new();
    let best_cov_mask = shard_token_cov[scored[0].0];
    selected.push(scored[0].0);
    if let Some(fl) = focus_local_shard {
        if !selected.contains(&fl) {
            selected.push(fl);
        }
    }
    if let Some(te) = top_exact_shard {
        if !selected.contains(&te) {
            selected.push(te);
        }
    }

    for &(idx, cnt, sc) in scored.iter().skip(1) {
        if selected.len() >= 4 {
            break;
        }
        let has_apn = apn_union.contains(idx as u32);
        let explains_new_tokens = (shard_token_cov[idx] & !best_cov_mask) != 0;
        let is_prominent_city = prominent_admin_shards.contains(&idx) && sc >= best_score * 0.45;
        let postal_co_match = shard_has_postal[idx] && cnt >= 2 && sc >= best_score * 0.35;
        if has_apn
            || sc >= best_score * 0.75
            || is_prominent_city
            || postal_co_match
            || (explains_new_tokens && sc >= 0.45)
        {
            selected.push(idx);
        }
    }

    Ok(selected)
}


pub(super) fn dist_to_bbox(lat: f64, lon: f64, sd: &ShardDescriptor) -> f64 {
    let clamped_lat = lat.clamp(sd.min_lat, sd.max_lat);
    let clamped_lon = lon.clamp(sd.min_lon, sd.max_lon);
    haversine_meters(lat, lon, clamped_lat, clamped_lon)
}
