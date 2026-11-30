use std::collections::{HashMap, HashSet};

use anyhow::Result;
use texspace_index::{AttributeRow, IndexReader};
use texspace_text::{
    decompound_street_variants, enumerate_subsequences, extract_trigrams,
    fuzzy_canonicalize_suffix_subseq, is_bare_street_affix, is_eligible_for_fuzzy,
    score_fuzzy_similarity, Subsequence,
};

use crate::search::{Amr, SearchConfig};

/// Two-tier batched subsequence mapping:
///   1. Exact lookup of all query subsequences in one SQLite `IN` query.
///   2. Roaring-bitmap trigram fuzzy lookup for eligible non-exact subsequences, verified with
///      Damerau-Levenshtein similarity before fetching footprints in one batched query.
pub fn map_subsequences(
    reader: &IndexReader,
    tokens: &[String],
    config: &SearchConfig,
) -> Result<Vec<Amr>> {
    map_subsequences_with_skip(reader, tokens, config, 0)
}

/// Identify token indices enclosed in a mid-query parenthetical note such as
/// `"Hammersmith (H&C Line) Underground Station, London"` or `"Edgware Road (Bakerloo) Underground Station"`.
/// Trailing parentheticals (e.g. `"Paris (TX)"`, `"Portland (OR)"`) are NEVER masked because they
/// often carry disambiguating region/country codes.
pub(crate) fn compute_mid_paren_mask(raw_query: &str, tokens: &[String]) -> u64 {
    if !raw_query.contains('(') || !raw_query.contains(')') {
        return 0;
    }
    let mut mask = 0u64;
    let mut search_start = 0usize;
    while let Some(rel_open) = raw_query[search_start..].find('(') {
        let open = search_start + rel_open;
        let Some(rel_close) = raw_query[open + 1..].find(')') else {
            break;
        };
        let close = open + 1 + rel_close;
        let before = &raw_query[..open];
        let inside = &raw_query[open + 1..close];
        let after = raw_query[close + 1..].trim_start_matches(|c: char| {
            c.is_whitespace() || matches!(c, ',' | ';' | '-' | '/')
        });
        // Only treat as a mid-query parenthetical when meaningful text exists BOTH before AND after it.
        if before.chars().any(|c| c.is_alphanumeric())
            && after.chars().any(|c| c.is_alphanumeric())
        {
            let before_toks = texspace_text::tokenize(before);
            let inside_toks = texspace_text::tokenize(inside);
            if !inside_toks.is_empty() && before_toks.len() + inside_toks.len() <= tokens.len() {
                let start = before_toks.len();
                if tokens[start..start + inside_toks.len()] == inside_toks[..] {
                    for idx in start..(start + inside_toks.len()) {
                        if idx < 64 {
                            mask |= 1u64 << idx;
                        }
                    }
                }
            }
        }
        search_start = close + 1;
    }
    mask
}

/// Enumerate subsequences from `tokens`, plus bridge subsequences skipping mid-query parenthetical
/// tokens (`paren_mask`) while preserving original token-position bitmasks so spanning matches cover
/// the parenthetical cleanly.
pub(crate) fn enumerate_subsequences_with_paren(
    tokens: &[String],
    max_span: usize,
    skip_mask: u64,
    paren_mask: u64,
) -> Vec<Subsequence> {
    let mut subseqs = enumerate_subsequences(tokens, max_span);
    if skip_mask != 0 {
        subseqs.retain(|s| (s.mask & skip_mask) == 0);
    }
    if paren_mask == 0 {
        return subseqs;
    }
    let mut kept_toks: Vec<String> = Vec::with_capacity(tokens.len());
    let mut orig_idx: Vec<usize> = Vec::with_capacity(tokens.len());
    for (i, t) in tokens.iter().enumerate() {
        if i >= 64 || ((skip_mask | paren_mask) & (1u64 << i)) == 0 {
            kept_toks.push(t.clone());
            orig_idx.push(i);
        }
    }
    if kept_toks.is_empty() {
        return subseqs;
    }
    let bridged = enumerate_subsequences(&kept_toks, max_span);
    for b in bridged {
        let first_orig = orig_idx[b.start];
        let last_orig = orig_idx[b.start + b.len - 1];
        // Only add spans that actually bridge across a masked parenthetical gap.
        if last_orig - first_orig + 1 == b.len {
            continue;
        }
        let mut mask = 0u64;
        for pos in first_orig..=last_orig {
            if pos < 64 && (skip_mask & (1u64 << pos)) == 0 {
                mask |= 1u64 << pos;
            }
        }
        if !subseqs.iter().any(|s| s.text == b.text && s.mask == mask) {
            subseqs.push(Subsequence {
                text: b.text,
                mask,
                start: first_orig,
                len: last_orig - first_orig + 1,
            });
        }
    }
    subseqs
}

/// Two-tier batched subsequence mapping, excluding any subsequence overlapping `skip_mask`
/// (e.g. extracted sub-premise tokens like `Apt 4B`, `Suite 300`, `#2B`, or `PO Box 1234`).
pub fn map_subsequences_with_skip(
    reader: &IndexReader,
    tokens: &[String],
    config: &SearchConfig,
    skip_mask: u64,
) -> Result<Vec<Amr>> {
    map_subsequences_with_masks(reader, tokens, config, skip_mask, 0)
}

pub fn map_subsequences_with_masks(
    reader: &IndexReader,
    tokens: &[String],
    config: &SearchConfig,
    skip_mask: u64,
    paren_mask: u64,
) -> Result<Vec<Amr>> {
    let subseqs =
        enumerate_subsequences_with_paren(tokens, config.max_subseq_tokens, skip_mask, paren_mask);
    if subseqs.is_empty() {
        return Ok(Vec::new());
    }

    // 1. Batched exact lookup (including query-time fuzzy street-suffix canonicalizations
    //    such as `"fell streat" -> "fell st"` AND compound-token split/merge candidates such as
    //    `"sanfrancisco" -> "san francisco"`, `"elcamino" -> "el camino"`, `"de la vina" -> "delavina"`).
    let suffix_fixed: Vec<Option<String>> = subseqs
        .iter()
        .map(|s| fuzzy_canonicalize_suffix_subseq(&s.text))
        .collect();
    let compound_variants: Vec<Vec<String>> = subseqs
        .iter()
        .map(generate_compound_variants)
        .collect();

    let mut unique_texts: Vec<String> = Vec::with_capacity(subseqs.len() * 3);
    for ((sub, fixed), cands) in subseqs
        .iter()
        .zip(suffix_fixed.iter())
        .zip(compound_variants.iter())
    {
        unique_texts.push(sub.text.clone());
        if let Some(f) = fixed {
            unique_texts.push(f.clone());
        }
        for c in cands {
            unique_texts.push(c.clone());
        }
    }
    unique_texts.sort();
    unique_texts.dedup();

    let exact_rows = reader.lookup_exact_attributes(&unique_texts)?;
    let exact_map: HashMap<String, AttributeRow> = exact_rows
        .into_iter()
        .map(|row| (row.norm.clone(), row))
        .collect();

    let mut amrs: Vec<Amr> = Vec::new();
    // Track token positions already explained by non-trivial exact matches so we skip
    // noisy cross-boundary fuzzy spans (like `"san francisco ca" -> "san francisco ct"` or
    // `"st los angeles ca" -> "s los angeles st"`) and short-circuit fuzzy scans on clean queries.
    let mut exact_covered_mask: u64 = 0;
    let mut exact_multi_spans: Vec<u64> = Vec::new();
    let mut exact_two_letter_mask: u64 = 0;
    let mut exact_place_token_mask: u64 = 0;

    // Pass 1a: collect exact, compound-split/merge, & fuzzy-suffix-exact AMRs first so coverage masks are complete.
    let mut fuzzy_candidates: Vec<(&Subsequence, String, f64)> = Vec::new();
    for ((sub, fixed), cands) in subseqs
        .iter()
        .zip(suffix_fixed.iter())
        .zip(compound_variants.iter())
    {
        // Skip generic-only facility/transit suffix phrases when preceded by a name/place token
        // (e.g. `"Chalk Farm Underground Station"` must never split into `"Chalk Farm"` + generic
        // `"underground station"` matching an unrelated station elsewhere in the city).
        if sub.start > 0 && is_generic_facility_phrase(&sub.text) {
            continue;
        }
        // Skip standalone house-number prefixes (`"no"` / `"nr"` in `"No. 397, Yanping Rd"` or
        // `"Nr. 12"`) and US highway prefix `"us"` before a route number (`"E US 290 Hwy"`) so
        // they never match Country Norway (`no`) or Country United States (`us`) inside a street span.
        if sub.len == 1
            && matches!(sub.text.as_str(), "no" | "nr" | "us")
            && tokens
                .get(sub.start + 1)
                .is_some_and(|t| {
                    !t.is_empty()
                        && t.len() <= 3
                        && t.chars().all(|c| c.is_ascii_digit())
                })
        {
            continue;
        }
        // Standalone 1–3 digit pure numbers are house numbers, never standalone geographic
        // attributes. Standalone 4-digit pure numbers are admitted ONLY when they match a real
        // `Layer::PostalCode` entity in this shard (Switzerland, Austria, Australia, Denmark,
        // Belgium, Norway, South Africa, New Zealand) and aren't a lone leading US house number.
        if sub.len == 1 && sub.text.chars().all(|c| c.is_ascii_digit()) {
            if sub.text.len() <= 3 {
                continue;
            }
            if sub.text.len() == 4 {
                let has_other_num = tokens.iter().enumerate().any(|(ti, t)| {
                    ti != sub.start && !t.is_empty() && t.chars().all(|c| c.is_ascii_digit())
                });
                let could_be_postal =
                    sub.start > 0 || tokens.len() <= 2 || has_other_num;
                let is_real_postal = could_be_postal
                    && exact_map
                        .get(&sub.text)
                        .is_some_and(|attr| reader.attr_has_postalcode(attr.attr_id).unwrap_or(false));
                if !is_real_postal {
                    continue;
                }
            }
        }
        if let Some(attr) = exact_map.get(&sub.text) {
            exact_covered_mask |= sub.mask;
            if sub.len >= 2 {
                exact_multi_spans.push(sub.mask);
            }
            if sub.len == 1 && sub.text.len() == 2 && sub.text.chars().all(|c| c.is_ascii_alphabetic())
            {
                exact_two_letter_mask |= sub.mask;
            }
            if sub.len == 1
                && sub.text.len() >= 4
                && sub.text.chars().all(|c| c.is_ascii_alphabetic())
                && !is_bare_street_affix(&sub.text)
            {
                exact_place_token_mask |= sub.mask;
            }
            amrs.push(Amr {
                subseq: sub.clone(),
                attr: attr.clone(),
                text_score: 1.0,
                exact: true,
            });
            // Also co-emit structural street aliases (directional prefix/suffix swaps like
            // `"w broadway"` <-> `"broadway w"`, Romance article drops like `"ave la gavia"`
            // -> `"ave gavia"`, and Germanic compound street forms like `"lahnstr"` -> `"lahnstrasse"`)
            // when they hit a distinct exact attribute in this shard, so an address-bearing street
            // entity is never shadowed by a 0-address road centerline or rare typo entity.
            for alias in street_coemit_aliases(&sub.text)
                .into_iter()
                .chain(decompound_street_variants(&sub.text))
            {
                if let Some(alt_attr) = exact_map.get(&alias) {
                    if alt_attr.attr_id != attr.attr_id
                        && !amrs
                            .iter()
                            .any(|a| a.subseq.mask == sub.mask && a.attr.attr_id == alt_attr.attr_id)
                    {
                        amrs.push(Amr {
                            subseq: sub.clone(),
                            attr: alt_attr.clone(),
                            text_score: 0.99,
                            exact: true,
                        });
                    }
                }
            }
        } else if let Some(first_attr) = cands.iter().find_map(|c| exact_map.get(c)) {
            exact_covered_mask |= sub.mask;
            amrs.push(Amr {
                subseq: sub.clone(),
                attr: first_attr.clone(),
                text_score: 0.96,
                exact: false,
            });
            // If this is a divided-roadway / frontage-road expansion (e.g. `n mopac sb expy` ->
            // `n mopac expy southbound` AND `n mopac expy service rd southbound`), also emit the
            // sibling roadway attribute when present so rooftop addresses on frontage roads resolve.
            if first_attr.norm.contains("bound") || first_attr.norm.contains("service rd") {
                for c in cands {
                    if let Some(alt_attr) = exact_map.get(c) {
                        if alt_attr.attr_id != first_attr.attr_id
                            && (alt_attr.norm.contains("service rd")
                                || alt_attr.norm.contains("bound"))
                        {
                            amrs.push(Amr {
                                subseq: sub.clone(),
                                attr: alt_attr.clone(),
                                text_score: 0.95,
                                exact: false,
                            });
                            break;
                        }
                    }
                }
            }
        } else if let Some(fixed_text) = fixed {
            if let Some(attr) = exact_map.get(fixed_text) {
                exact_covered_mask |= sub.mask;
                amrs.push(Amr {
                    subseq: sub.clone(),
                    attr: attr.clone(),
                    text_score: 0.94,
                    exact: false,
                });
            } else if is_eligible_for_fuzzy(fixed_text) && !mixes_long_number_and_words(fixed_text)
            {
                fuzzy_candidates.push((sub, fixed_text.clone(), 0.97));
            }
        } else if is_eligible_for_fuzzy(&sub.text) && !mixes_long_number_and_words(&sub.text) {
            fuzzy_candidates.push((sub, sub.text.clone(), 1.0));
        }
    }

    // Pass 1b: keep only fuzzy subsequences that cover at least one uncovered token and do not
    // cross obvious street-suffix/state/exact-phrase boundaries.
    let mut need_fuzzy: Vec<(&Subsequence, String, f64)> = fuzzy_candidates
        .into_iter()
        .filter(|(sub, lookup_text, _)| {
            // Exact-first short-circuit: skip when all tokens are already exact-covered,
            // except allow multi-token street-suffixed spans so coincidental unrelated single-token
            // matches cannot block fuzzy recovery of the full street name.
            let ends_with_street_suffix = sub.len >= 2
                && lookup_text
                    .split_whitespace()
                    .last()
                    .is_some_and(is_non_directional_street_suffix);
            if (sub.mask & !exact_covered_mask) == 0 && !ends_with_street_suffix {
                return false;
            }
            // Never start a fuzzy span with a bare street type (e.g. `"blvd san francisco"`, `"st los angeles"`),
            // and skip `"the ..."` spans from fuzzy expansion when the tail after `"the"` is already
            // exact-covered (keeps exact `"the lanes"`/`"the mall"` zero-noise for fuzzy).
            if sub.len >= 2 {
                if let Some(first_tok) = lookup_text.split_whitespace().next() {
                    if is_non_directional_street_suffix(first_tok) {
                        return false;
                    }
                    if first_tok == "the" {
                        let tail_mask = sub.mask & !(1u64 << sub.start);
                        if sub.len >= 3 || (tail_mask & !exact_covered_mask) == 0 {
                            return false;
                        }
                    }
                }
                let last_bit = 1u64 << (sub.start + sub.len - 1);
                // Never end a multi-token fuzzy span with an exact 2-letter region code.
                if (last_bit & exact_two_letter_mask) != 0 {
                    return false;
                }
                // For 3+ token spans, don't let fuzzy cannibalize a trailing exact city/place token
                // or slice through the middle of an already-exact multi-token street/city phrase
                // (prevents 15+ wasteful RoaringBitmap scans on long multi-neighborhood queries).
                if sub.len >= 3 && (last_bit & exact_place_token_mask) != 0 {
                    return false;
                }
                if sub.len >= 3
                    && !ends_with_street_suffix
                    && exact_multi_spans.iter().any(|&m| {
                        let ov = sub.mask & m;
                        ov != 0 && ov != m && ov != sub.mask
                    })
                {
                    return false;
                }
            }
            true
        })
        .collect();

    // Bound fuzzy trigram fanout on very long noisy queries (keep purely-uncovered & shorter spans first).
    if need_fuzzy.len() > 14 {
        need_fuzzy.sort_unstable_by(|a, b| {
            let a_overlap = (a.0.mask & exact_covered_mask).count_ones();
            let b_overlap = (b.0.mask & exact_covered_mask).count_ones();
            a_overlap
                .cmp(&b_overlap)
                .then_with(|| a.0.len.cmp(&b.0.len))
        });
        need_fuzzy.truncate(14);
    }

    if need_fuzzy.is_empty() || config.fuzzy_k == 0 {
        return Ok(amrs);
    }

    // 2. Collect all trigrams across subsequences needing fuzzy lookup -> 1 batched SQLite fetch.
    let sub_grams: Vec<Vec<u32>> = need_fuzzy
        .iter()
        .map(|(_, text, _)| extract_trigrams(text))
        .collect();

    let mut all_grams: Vec<u32> = sub_grams.iter().flatten().copied().collect();
    all_grams.sort_unstable();
    all_grams.dedup();

    let postings = reader.lookup_trigram_postings(&all_grams)?;

    // For each fuzzy subsequence, score candidate attr_ids by trigram hit counts + rarity weight.
    let mut cand_per_sub: Vec<Vec<u32>> = Vec::with_capacity(need_fuzzy.len());
    let mut all_cand_ids: HashSet<u32> = HashSet::new();

    for (i, (_sub, lookup_text, _mult)) in need_fuzzy.iter().enumerate() {
        let grams = &sub_grams[i];
        if grams.is_empty() {
            cand_per_sub.push(Vec::new());
            continue;
        }

        // Gather posting lists sorted from rarest to most common to keep accumulation fast.
        let mut lists: Vec<&roaring::RoaringBitmap> = grams
            .iter()
            .filter_map(|g| postings.get(g))
            .collect();
        if lists.is_empty() {
            cand_per_sub.push(Vec::new());
            continue;
        }
        lists.sort_unstable_by_key(|bm| bm.len());

        // Skip ultra-common trigrams (> 30k attrs) if we still have plenty of selective trigrams,
        // and limit accumulation to the 10 rarest trigrams to bound worst-case p95 latency.
        let mut filtered: Vec<&roaring::RoaringBitmap> = if lists.len() > 4 {
            let selective: Vec<_> = lists.iter().copied().filter(|bm| bm.len() <= 30_000).collect();
            if selective.len() >= 3 {
                selective
            } else {
                lists
            }
        } else {
            lists
        };
        if filtered.len() > 10 {
            filtered.truncate(10);
        }

        let mut hit_counts: HashMap<u32, (u16, f32)> = HashMap::new();
        let max_bm_len = if filtered.len() >= 4 { 45_000 } else { 80_000 };
        for bm in &filtered {
            // Cap scan per ultra-large bitmap to avoid pathological latency.
            if bm.len() > max_bm_len {
                continue;
            }
            let idf_w = 1.0f32 / ((bm.len() as f32) + 10.0).ln();
            for attr_id in bm.iter() {
                let entry = hit_counts.entry(attr_id).or_insert((0, 0.0));
                entry.0 += 1;
                entry.1 += idf_w;
            }
        }

        let min_hits = ((filtered.len() as f64) * 0.45).floor().max(2.0) as u16;
        let mut scored: Vec<(u32, u16, f32)> = hit_counts
            .into_iter()
            .filter(|&(_, (c, _))| c >= min_hits || (lookup_text.len() <= 5 && c >= 1))
            .map(|(id, (c, w))| (id, c, w))
            .collect();
        // Deterministic ordering: highest hit count -> highest IDF trigram weight -> smallest attr_id.
        // Because attributes are assigned attr_id in sorted lexicographic order, shorter exact
        // roots like "pasadena" naturally outrank longer extensions like "pasadena ave" on ties!
        scored.sort_unstable_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| b.2.total_cmp(&a.2))
                .then_with(|| a.0.cmp(&b.0))
        });
        scored.truncate(600);

        let ids: Vec<u32> = scored.into_iter().map(|(id, _, _)| id).collect();
        for &id in &ids {
            all_cand_ids.insert(id);
        }
        cand_per_sub.push(ids);
    }

    if all_cand_ids.is_empty() {
        return Ok(amrs);
    }

    // 3. Lightweight norm-only fetch for exact Damerau-Levenshtein verification.
    let cand_id_vec: Vec<u32> = all_cand_ids.into_iter().collect();
    let norm_rows = reader.fetch_attribute_norms(&cand_id_vec)?;
    let norm_map: HashMap<u32, String> = norm_rows.into_iter().collect();

    // Verify similarity and keep top-k per subsequence above min_fuzzy_score.
    let mut winners: Vec<(&Subsequence, u32, f64)> = Vec::new();
    let mut fetch_fp_ids: HashSet<u32> = HashSet::new();

    for (i, (sub, lookup_text, mult)) in need_fuzzy.iter().enumerate() {
        let mut verified: Vec<(u32, f64)> = cand_per_sub[i]
            .iter()
            .filter_map(|&aid| {
                let cand_norm = norm_map.get(&aid)?;
                let sim = score_fuzzy_similarity(lookup_text, cand_norm) * *mult;
                if sim >= config.min_fuzzy_score {
                    Some((aid, sim))
                } else {
                    None
                }
            })
            .collect();
        verified.sort_unstable_by(|a, b| b.1.total_cmp(&a.1));
        verified.truncate(config.fuzzy_k);

        for (aid, sim) in verified {
            fetch_fp_ids.insert(aid);
            winners.push((sub, aid, sim));
        }
    }

    if fetch_fp_ids.is_empty() {
        return Ok(amrs);
    }

    // 4. Fetch footprints for surviving fuzzy winners in a single batched SQLite query.
    let fp_ids: Vec<u32> = fetch_fp_ids.into_iter().collect();
    let attr_rows = reader.fetch_attributes_by_ids(&fp_ids)?;
    let attr_map: HashMap<u32, AttributeRow> = attr_rows
        .into_iter()
        .map(|row| (row.attr_id, row))
        .collect();

    for (sub, aid, sim) in winners {
        if let Some(attr) = attr_map.get(&aid) {
            amrs.push(Amr {
                subseq: sub.clone(),
                attr: attr.clone(),
                text_score: sim,
                exact: false,
            });
        }
    }

    Ok(amrs)
}

/// Street type suffixes (excluding directionals like `"n"`/`"w"`) that should never begin
/// a multi-token fuzzy span (prevents `"st los angeles ca"` -> `"s los angeles st"` and
/// `"blvd san francisco ca"` -> `"old san francisco rd"`).
fn is_non_directional_street_suffix(tok: &str) -> bool {
    matches!(
        tok,
        "st" | "ave"
            | "blvd"
            | "dr"
            | "rd"
            | "ln"
            | "ct"
            | "pl"
            | "cir"
            | "ter"
            | "pkwy"
            | "hwy"
            | "fwy"
            | "expy"
            | "trl"
            | "sq"
            | "way"
            | "aly"
            | "plz"
    )
}

/// Skip fuzzy trigram scans on multi-token subsequences that combine a 4-5 digit house number
/// or ZIP code with text words (e.g. `"4865 mission st"`, `"ca 94112"`), which cannot match
/// any geographic attribute and otherwise waste trigram lookup time.
fn mixes_long_number_and_words(norm: &str) -> bool {
    let mut has_long_num = false;
    let mut has_alpha = false;
    for tok in norm.split_whitespace() {
        if tok.len() >= 4 && tok.chars().all(|c| c.is_ascii_digit()) {
            has_long_num = true;
        } else if tok.chars().any(|c| c.is_ascii_alphabetic()) {
            has_alpha = true;
        }
    }
    has_long_num && has_alpha
}

fn is_generic_facility_phrase(norm: &str) -> bool {
    matches!(
        norm,
        "underground station"
            | "london underground station"
            | "subway station"
            | "metro station"
            | "tube station"
            | "train station"
            | "railway station"
            | "rail station"
            | "overground station"
            | "dlr station"
            | "bus station"
            | "tram station"
            | "police station"
            | "fire station"
            | "power station"
            | "international airport"
            | "station"
            | "underground"
            | "railway"
    )
}

fn is_dir_token(tok: &str) -> bool {
    matches!(tok, "n" | "s" | "e" | "w" | "ne" | "nw" | "se" | "sw")
}

/// Swap leading <-> trailing directional (`"w broadway"` <-> `"broadway w"`,
/// `"n main st"` <-> `"main st n"`).
fn directional_swap_variant(norm: &str) -> Option<String> {
    let toks: Vec<&str> = norm.split_whitespace().collect();
    if toks.len() < 2 {
        return None;
    }
    let first = toks[0];
    let last = toks[toks.len() - 1];
    if is_dir_token(first) && !is_dir_token(last) {
        let mut reordered = Vec::with_capacity(toks.len());
        reordered.extend_from_slice(&toks[1..]);
        reordered.push(first);
        return Some(reordered.join(" "));
    }
    if is_dir_token(last) && !is_dir_token(first) {
        let mut reordered = Vec::with_capacity(toks.len());
        reordered.push(last);
        reordered.extend_from_slice(&toks[..toks.len() - 1]);
        return Some(reordered.join(" "));
    }
    None
}

/// Strip leading Romance street articles (`"ave la gavia"` -> `"ave gavia"`,
/// `"calle de la paz"` -> `"calle paz"`, `"rue du commerce"` -> `"rue commerce"`).
fn romance_article_strip_variant(norm: &str) -> Option<String> {
    let toks: Vec<&str> = norm.split_whitespace().collect();
    if toks.len() < 3 {
        return None;
    }
    let is_romance_prefix = matches!(
        toks[0],
        "calle"
            | "ave"
            | "paseo"
            | "plz"
            | "rue"
            | "blvd"
            | "impasse"
            | "via"
            | "viale"
            | "corso"
            | "rua"
            | "travessa"
            | "allee"
            | "pl"
    );
    if !is_romance_prefix {
        return None;
    }
    let is_article = |t: &str| {
        matches!(
            t,
            "de" | "del"
                | "la"
                | "el"
                | "los"
                | "las"
                | "du"
                | "des"
                | "le"
                | "l"
                | "d"
                | "da"
                | "do"
                | "das"
                | "dos"
                | "della"
                | "delle"
                | "degli"
                | "di"
        )
    };
    let mut skip = 1usize;
    while skip < toks.len() && is_article(toks[skip]) {
        skip += 1;
    }
    if skip == 1 || skip >= toks.len() {
        return None;
    }
    let rest = toks[skip..].join(" ");
    if rest.len() < 4 {
        return None;
    }
    Some(format!("{} {rest}", toks[0]))
}

/// Structural street aliases co-emitted alongside exact verbatim matches so an address-bearing
/// street entity (`"Broadway W"`, `"Avenida Gavia"`, `"W State Hwy 71"`, `"E United States Hwy 290"`)
/// is never shadowed by a 0-address or distant road centerline.
fn street_coemit_aliases(norm: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(swapped) = directional_swap_variant(norm) {
        out.push(swapped);
    }
    if let Some(stripped) = romance_article_strip_variant(norm) {
        if !out.contains(&stripped) {
            out.push(stripped);
        }
    }
    expand_slavic_street_variants(norm, &mut out);
    expand_intl_abbrev_street_variants(norm, &mut out);
    expand_highway_and_roadway_variants(norm, &mut out);
    out
}

/// Expand query-time international street-type abbreviations that cannot be folded at tokenize
/// time (e.g. `"wy"` = Wyoming standalone vs `"<name> wy"` = Way; `"r "` = Portuguese Rua;
/// `"c "` = Spanish Calle; `"ctra "` = Carretera; `"chem "` = Chemin).
fn expand_intl_abbrev_street_variants(norm: &str, out: &mut Vec<String>) {
    let mut push_u = |v: String| {
        if v != norm && !out.contains(&v) {
            out.push(v);
        }
    };
    const PREFIX_ABBREVS: &[(&str, &str)] = &[
        ("r ", "rua "),
        ("c ", "calle "),
        ("ctra ", "carretera "),
        ("chem ", "chemin "),
        ("rte ", "route "),
        ("vle ", "viale "),
        ("cso ", "corso "),
    ];
    for &(pfx, full) in PREFIX_ABBREVS {
        if let Some(rest) = norm.strip_prefix(pfx) {
            if rest.len() >= 4 {
                push_u(format!("{full}{rest}"));
            }
        }
    }
    if let Some(stem) = norm.strip_suffix(" wy") {
        if stem.len() >= 3 {
            push_u(format!("{stem} way"));
        }
    }
}

/// Expand Cyrillic/Slavic street-type prefix<->suffix aliases (`"ul komsomol skaia"` <->
/// `"komsomol skaia ulitsa"`, `"sh varshavskoe"` <-> `"varshavskoe shosse"`, `"pr lenina"` <->
/// `"lenina prospekt"`, `"per sadovyi"` <-> `"sadovyi pereulok"`).
fn expand_slavic_street_variants(norm: &str, out: &mut Vec<String>) {
    let mut push_u = |v: String| {
        if v != norm && !out.contains(&v) {
            out.push(v);
        }
    };
    const PREFIX_MAP: &[(&str, &[&str])] = &[
        ("ul ", &[" ulitsa", " ul"]),
        ("ulitsa ", &[" ulitsa"]),
        ("sh ", &[" shosse"]),
        ("shosse ", &[" shosse"]),
        ("pr ", &[" prospekt"]),
        ("prospekt ", &[" prospekt"]),
        ("per ", &[" pereulok"]),
        ("pereulok ", &[" pereulok"]),
        ("nab ", &[" naberezhnaia"]),
    ];
    for &(pfx, sufs) in PREFIX_MAP {
        if let Some(rest) = norm.strip_prefix(pfx) {
            if rest.len() >= 4 {
                for &suf in sufs {
                    push_u(format!("{rest}{suf}"));
                }
                if pfx == "ul " {
                    push_u(format!("ulitsa {rest}"));
                } else if pfx == "sh " {
                    push_u(format!("shosse {rest}"));
                } else if pfx == "pr " {
                    push_u(format!("prospekt {rest}"));
                } else if pfx == "per " {
                    push_u(format!("pereulok {rest}"));
                }
            }
        }
    }
    const SUFFIX_MAP: &[(&str, &[&str])] = &[
        (" ulitsa", &["ul ", "ulitsa "]),
        (" shosse", &["sh ", "shosse "]),
        (" prospekt", &["prospekt ", "pr "]),
        (" pereulok", &["per ", "pereulok "]),
    ];
    for &(suf, pfxs) in SUFFIX_MAP {
        if let Some(stem) = norm.strip_suffix(suf) {
            if stem.len() >= 4 {
                for &pfx in pfxs {
                    push_u(format!("{pfx}{stem}"));
                }
            }
        }
    }
}

/// Expand North American highway prefixes (`FM`, `RM`, `SH`, `SR`, `CR`, `US`, `IH`) and
/// divided-roadway travel-direction / frontage-road qualifiers (`NB`, `SB`, `EB`, `WB`, `SVRD`).
fn expand_highway_and_roadway_variants(norm: &str, out: &mut Vec<String>) {
    let toks: Vec<&str> = norm.split_whitespace().collect();
    if toks.len() < 2 {
        return;
    }

    let mut push_u = |v: String| {
        if v != norm && !out.contains(&v) {
            out.push(v);
        }
    };

    // Detect travel-direction (`nb`/`sb`/`eb`/`wb`) and frontage/service-road (`svrd`) tokens.
    let mut travel_dir: Option<&'static str> = None;
    let mut has_svrd = false;
    let mut has_hwy_tok = false;
    let mut cleaned: Vec<&str> = Vec::with_capacity(toks.len());
    for &t in &toks {
        match t {
            "nb" | "northbound" => travel_dir = Some("northbound"),
            "sb" | "southbound" => travel_dir = Some("southbound"),
            "eb" | "eastbound" => travel_dir = Some("eastbound"),
            "wb" | "westbound" => travel_dir = Some("westbound"),
            "svrd" => has_svrd = true,
            _ => {
                if t == "hwy" {
                    has_hwy_tok = true;
                }
                cleaned.push(t);
            }
        }
    }

    // Expand highway route prefixes inside `cleaned` (e.g. `n fm 620` -> `n farm to market 620`,
    // `w sh 71` -> `w state hwy 71`, `e us 290 hwy` -> `e united states hwy 290`).
    let mut expanded_bases: Vec<String> = Vec::new();
    let expand_once = |src: &[&str], sr_target: &str| -> (String, bool) {
        let mut buf: Vec<&str> = Vec::with_capacity(src.len() + 3);
        let mut changed = false;
        let mut i = 0;
        while i < src.len() {
            let t = src[i];
            let next_is_num = src
                .get(i + 1)
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
            if next_is_num {
                match t {
                    "fm" => {
                        buf.extend_from_slice(&["farm", "to", "market"]);
                        changed = true;
                        i += 1;
                        continue;
                    }
                    "rm" => {
                        buf.extend_from_slice(&["ranch", "to", "market"]);
                        changed = true;
                        i += 1;
                        continue;
                    }
                    "sh" => {
                        buf.extend_from_slice(&["state", "hwy"]);
                        changed = true;
                        i += 1;
                        continue;
                    }
                    "sr" => {
                        buf.extend(sr_target.split_whitespace());
                        changed = true;
                        i += 1;
                        continue;
                    }
                    "cr" => {
                        buf.extend_from_slice(&["county", "rd"]);
                        changed = true;
                        i += 1;
                        continue;
                    }
                    "ih" => {
                        buf.push("i");
                        changed = true;
                        i += 1;
                        continue;
                    }
                    "us" => {
                        buf.extend_from_slice(&["united", "states", "hwy", src[i + 1]]);
                        changed = true;
                        // Absorb optional trailing `"hwy"` right after `"us 290 hwy"`.
                        if src.get(i + 2).copied() == Some("hwy") {
                            i += 3;
                        } else {
                            i += 2;
                        }
                        continue;
                    }
                    _ => {}
                }
            }
            buf.push(t);
            i += 1;
        }
        (buf.join(" "), changed)
    };

    let (exp1, ch1) = expand_once(&cleaned, "state rt");
    if ch1 {
        expanded_bases.push(exp1.clone());
        // Strip redundant trailing `rd` on expanded FM/RM/SH highways (`n farm to market 620 rd` -> `n farm to market 620`).
        if let Some(no_rd) = exp1.strip_suffix(" rd") {
            expanded_bases.push(no_rd.to_string());
        }
        if cleaned.contains(&"sr") {
            let (exp2, _) = expand_once(&cleaned, "state hwy");
            if exp2 != exp1 {
                expanded_bases.push(exp2);
            }
        }
    } else if travel_dir.is_some() || has_svrd {
        expanded_bases.push(cleaned.join(" "));
    }

    for base in &expanded_bases {
        if base.split_whitespace().count() < 2 {
            continue;
        }
        // Emit directional-expanded roadway variants BEFORE the bare centerline when the query
        // explicitly asked for `nb`/`sb`/`eb`/`wb`/`svrd` so rooftop-bearing frontage/bound
        // entities are tried first.
        if let Some(td) = travel_dir {
            if has_svrd {
                push_u(format!("{base} service rd {td}"));
                if has_hwy_tok {
                    push_u(format!("{base} hwy service rd {td}"));
                }
            }
            push_u(format!("{base} {td}"));
            push_u(format!("{base} service rd {td}"));
            if has_hwy_tok {
                push_u(format!("{base} hwy service rd {td}"));
            }
        } else if has_svrd {
            push_u(format!("{base} service rd"));
        }
        push_u(base.clone());
    }
}

/// Generate zero-cost batched exact lookup candidates for merged/split compound geographic names:
///   - Single merged token (`"sanfrancisco"` -> `"san francisco"`, `"elcamino"` -> `"el camino"`,
///     `"losangeles"` -> `"los angeles"`, `"lajolla"` -> `"la jolla"`).
///   - Multi-token split compound (`"de woody"` -> `"dewoody"`, `"de la vina"` -> `"delavina"`).
///   - Directional prefix/suffix swaps, transit station qualifiers, highway/frontage expansions,
///     and Romance street article drops.
pub(crate) fn generate_compound_variants(sub: &Subsequence) -> Vec<String> {
    let mut out = decompound_street_variants(&sub.text);
    if sub.len >= 2 {
        // Directional swaps (`w broadway` <-> `broadway w`) & Romance articles (`ave la gavia` -> `ave gavia`).
        for alias in street_coemit_aliases(&sub.text) {
            if !out.contains(&alias) {
                out.push(alias);
            }
        }
        // North American highway prefixes (`fm`/`rm`/`sh`/`sr`/`cr`/`us`/`ih`) & roadway direction (`nb`/`sb`/`eb`/`wb`/`svrd`).
        expand_highway_and_roadway_variants(&sub.text, &mut out);

        // Transit station qualifier aliases (`"<Name> Underground Station"` -> `"<Name> London Underground Station"`,
        // `"<Name> Tube Station"`, `"<Name> Station"`, `"<Name> Train Station"`, `"<Name> Railway Station"`).
        const TRANSIT_SUFFIXES: &[(&str, &[&str])] = &[
            (
                " underground station",
                &[
                    " london underground station",
                    " tube station",
                    " station",
                    " train station",
                    " railway station",
                ],
            ),
            (
                " subway station",
                &[" station", " metro station", " train station"],
            ),
            (
                " metro station",
                &[" station", " subway station", " train station"],
            ),
            (
                " tube station",
                &[
                    " underground station",
                    " london underground station",
                    " station",
                ],
            ),
            (
                " railway station",
                &[" station", " train station"],
            ),
            (
                " train station",
                &[" station", " railway station"],
            ),
            (
                " overground station",
                &[" station", " railway station", " train station"],
            ),
            (
                " dlr station",
                &[" station"],
            ),
        ];
        for &(from_suf, alts) in TRANSIT_SUFFIXES {
            if let Some(stem) = sub.text.strip_suffix(from_suf) {
                if stem.len() >= 3 {
                    // Handle double-station names like `"Battersea Power Station Underground Station"`.
                    if stem.ends_with(" station") && !out.contains(&stem.to_string()) {
                        out.push(stem.to_string());
                    }
                    for &alt in alts {
                        let v = format!("{stem}{alt}");
                        if !out.contains(&v) {
                            out.push(v);
                        }
                    }
                }
            }
        }

        // International street-type & administrative-division exact lookup aliases (e.g. Lithuanian
        // OSM/OpenAddresses abbreviates `gatvė` -> `g.`, `prospektas` -> `pr.`, and stores district
        // municipalities as `<name> rajono savivaldybė` while postal/contact addresses use `rajonas`).
        const INTL_SUFFIX_ALIASES: &[(&str, &str)] = &[
            (" gatve", " g"),
            (" g", " gatve"),
            (" prospektas", " pr"),
            (" skersgatvis", " skg"),
            (" plentas", " pl"),
            (" kelias", " kel"),
            (" rajonas", " rajono savivaldybe"),
        ];
        for &(from_suf, to_suf) in INTL_SUFFIX_ALIASES {
            if let Some(stem) = sub.text.strip_suffix(from_suf) {
                if stem.len() >= 3 {
                    let v = format!("{stem}{to_suf}");
                    if !out.contains(&v) {
                        out.push(v);
                    }
                }
            }
        }
    }
    if sub.len == 1
        && sub.text.len() >= 7
        && sub.text.len() <= 24
        && sub.text.bytes().all(|b| b.is_ascii_alphabetic())
    {
        for cut in 2..=(sub.text.len() - 3) {
            let v = format!("{} {}", &sub.text[..cut], &sub.text[cut..]);
            if !out.contains(&v) {
                out.push(v);
            }
        }
    } else if (sub.len == 2 || sub.len == 3)
        && sub.text.bytes().all(|b| b.is_ascii_alphabetic() || b == b' ')
    {
        let merged: String = sub.text.chars().filter(|&c| c != ' ').collect();
        if merged.len() >= 6 && merged.len() <= 24 && !out.contains(&merged) {
            out.push(merged);
        }
    }
    out
}
