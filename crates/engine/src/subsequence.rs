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

/// Two-tier batched subsequence mapping, excluding any subsequence overlapping `skip_mask`
/// (e.g. extracted sub-premise tokens like `Apt 4B`, `Suite 300`, `#2B`, or `PO Box 1234`).
pub fn map_subsequences_with_skip(
    reader: &IndexReader,
    tokens: &[String],
    config: &SearchConfig,
    skip_mask: u64,
) -> Result<Vec<Amr>> {
    let mut subseqs = enumerate_subsequences(tokens, config.max_subseq_tokens);
    if skip_mask != 0 {
        subseqs.retain(|s| (s.mask & skip_mask) == 0);
    }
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
    let mut exact_two_letter_mask: u64 = 0;
    let mut exact_place_token_mask: u64 = 0;

    // Pass 1a: collect exact, compound-split/merge, & fuzzy-suffix-exact AMRs first so coverage masks are complete.
    let mut fuzzy_candidates: Vec<(&Subsequence, String, f64)> = Vec::new();
    for ((sub, fixed), cands) in subseqs
        .iter()
        .zip(suffix_fixed.iter())
        .zip(compound_variants.iter())
    {
        // Skip standalone house-number prefixes (`"no"` / `"nr"` in `"No. 397, Yanping Rd"` or
        // `"Nr. 12"`) when immediately followed by a numeric token so they never match Norway (`no`)
        // or spurious short entities.
        if sub.len == 1
            && matches!(sub.text.as_str(), "no" | "nr")
            && tokens
                .get(sub.start + 1)
                .is_some_and(|t| !t.is_empty() && t.chars().all(|c| c.is_ascii_digit()))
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
        } else if let Some(attr) = cands.iter().find_map(|c| exact_map.get(c)) {
            exact_covered_mask |= sub.mask;
            amrs.push(Amr {
                subseq: sub.clone(),
                attr: attr.clone(),
                text_score: 0.96,
                exact: false,
            });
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
    // cross obvious street-suffix/state boundaries.
    let need_fuzzy: Vec<(&Subsequence, String, f64)> = fuzzy_candidates
        .into_iter()
        .filter(|(sub, lookup_text, _)| {
            // Exact-first short-circuit: skip when all tokens are already exact-covered,
            // EXCEPT allow multi-token street-suffixed spans (e.g. `"tents ferry ct"`) so two
            // coincidental unrelated exact pieces (`"tents"` + `"ferry ct"`) cannot block fuzzy
            // recovery of the full street name (`"trents ferry ct"`).
            let ends_with_street_suffix = sub.len >= 2
                && lookup_text
                    .split_whitespace()
                    .last()
                    .is_some_and(is_non_directional_street_suffix);
            if (sub.mask & !exact_covered_mask) == 0 && !ends_with_street_suffix {
                return false;
            }
            // Never start a fuzzy span with a bare street type (e.g. `"blvd san francisco"`, `"st los angeles"`).
            if sub.len >= 2 {
                if let Some(first_tok) = lookup_text.split_whitespace().next() {
                    if is_non_directional_street_suffix(first_tok) {
                        return false;
                    }
                }
                let last_bit = 1u64 << (sub.start + sub.len - 1);
                // Never end a multi-token fuzzy span with an exact 2-letter state/city code (`"pinedale ca"` -> `"pinedale ct"`).
                if (last_bit & exact_two_letter_mask) != 0 {
                    return false;
                }
                // For 3+ token spans, don't let fuzzy cannibalize a trailing exact city/place token
                // (e.g. `"parkview elementary chico"` -> `"parkview elementary school"`).
                if sub.len >= 3 && (last_bit & exact_place_token_mask) != 0 {
                    return false;
                }
            }
            true
        })
        .collect();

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

        // Skip ultra-common trigrams (> 40k attrs) if we still have plenty of selective trigrams.
        let filtered: Vec<&roaring::RoaringBitmap> = if lists.len() > 4 {
            let selective: Vec<_> = lists.iter().copied().filter(|bm| bm.len() <= 40_000).collect();
            if selective.len() >= 3 {
                selective
            } else {
                lists
            }
        } else {
            lists
        };

        let mut hit_counts: HashMap<u32, (u16, f32)> = HashMap::new();
        for bm in &filtered {
            // Cap scan per ultra-large bitmap to avoid pathological latency.
            if bm.len() > 80_000 {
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

/// Generate zero-cost batched exact lookup candidates for merged/split compound geographic names:
///   - Single merged token (`"sanfrancisco"` -> `"san francisco"`, `"elcamino"` -> `"el camino"`,
///     `"losangeles"` -> `"los angeles"`, `"lajolla"` -> `"la jolla"`).
///   - Multi-token split compound (`"de woody"` -> `"dewoody"`, `"de la vina"` -> `"delavina"`).
pub(crate) fn generate_compound_variants(sub: &Subsequence) -> Vec<String> {
    let mut out = decompound_street_variants(&sub.text);
    // International street-type & administrative-division exact lookup aliases (e.g. Lithuanian
    // OSM/OpenAddresses abbreviates `gatvė` -> `g.`, `prospektas` -> `pr.`, and stores district
    // municipalities as `<name> rajono savivaldybė` while postal/contact addresses use `rajonas`).
    if sub.len >= 2 {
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
