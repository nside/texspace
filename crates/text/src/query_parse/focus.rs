//! Language-agnostic focus-scoped entity & local street rescue token matcher.

use crate::{is_bare_street_affix, is_stopword};

use super::poi::is_civic_abbrev_pair;
use super::{are_opposite_directionals, extract_street_directional, is_directional};

/// Structural affixes and short grammatical connectors (never distinctive proper nouns).
#[inline]
fn is_focus_struct_tok(t: &str) -> bool {
    is_bare_street_affix(t)
        || is_directional(t)
        || is_stopword(t)
        || matches!(
            t,
            "de" | "du" | "des" | "la" | "le" | "les" | "au" | "aux" | "et" | "en" | "da" | "do"
                | "dos" | "das" | "di" | "del" | "della" | "dello" | "degli" | "delle" | "dell"
                | "el" | "los" | "las" | "al" | "am" | "im" | "an" | "zum" | "zur" | "van" | "von"
                | "der" | "den" | "het" | "ter" | "ten" | "und" | "and" | "of" | "the" | "y" | "e"
                | "d" | "na" | "pod" | "nad" | "za"
        )
}

#[inline]
fn is_cjk_semantic_mod(c: char) -> bool {
    c.is_ascii_digit()
        || matches!(
            c,
            '一' | '二' | '三' | '四' | '五' | '六' | '七' | '八' | '九' | '十' | '東' | '东'
                | '西' | '南' | '北' | '上' | '下' | '前' | '後' | '后' | '左' | '右' | '內' | '内'
                | '外' | '新' | '舊' | '旧' | '大' | '小' | '中' | '甲' | '乙' | '丙' | '段' | '巷'
                | '弄' | '號' | '号' | '街' | '路' | '道'
        )
}

/// Bounded Damerau-Levenshtein guard paired with Jaro-Winkler using Unicode character counts.
fn fuzzy_tok_sim(qt: &str, ct: &str) -> Option<f64> {
    if qt.bytes().any(|b| b.is_ascii_digit()) || ct.bytes().any(|b| b.is_ascii_digit()) {
        return None;
    }
    let qt_cjk = crate::contains_cjk(qt);
    let ct_cjk = crate::contains_cjk(ct);
    let qt_chars = qt.chars().count();
    let ct_chars = ct.chars().count();
    if qt_cjk || ct_cjk {
        if !qt_cjk
            || !ct_cjk
            || qt_chars < 4
            || ct_chars < 4
            || qt_chars.abs_diff(ct_chars) > 1
            || strsim::damerau_levenshtein(qt, ct) > 1
        {
            return None;
        }
        let q_mods: Vec<char> = qt.chars().filter(|&c| is_cjk_semantic_mod(c)).collect();
        let c_mods: Vec<char> = ct.chars().filter(|&c| is_cjk_semantic_mod(c)).collect();
        if q_mods != c_mods {
            return None;
        }
        let s = strsim::jaro_winkler(qt, ct);
        return (s >= 0.90).then_some(s);
    }
    if qt_chars < 4 || ct_chars < 4 {
        return None;
    }
    let min_len = qt_chars.min(ct_chars);
    let len_diff = qt_chars.abs_diff(ct_chars);
    let s = strsim::jaro_winkler(qt, ct);
    // Exact compound stem truncation (`"hauptstr"` -> `"hauptstrasse"`).
    if min_len >= 6
        && len_diff <= 5
        && s >= 0.90
        && (ct.starts_with(qt) || qt.starts_with(ct))
    {
        return Some(s);
    }
    let max_edits = if min_len <= 5 {
        1
    } else if min_len <= 10 {
        2
    } else {
        3
    };
    if len_diff > max_edits || strsim::damerau_levenshtein(qt, ct) > max_edits {
        return None;
    }
    if s >= 0.86 {
        Some(s)
    } else if s >= 0.82 && crate::phonetic_match(qt, ct) {
        Some(0.86)
    } else {
        None
    }
}

/// Anchored civic/prefix-abbreviation match score between two non-CJK, non-numeric tokens.
#[inline]
fn anchored_abbrev_score(qt: &str, ct: &str) -> Option<f64> {
    if is_civic_abbrev_pair(qt, ct) {
        Some(0.92)
    } else if qt.len() <= 4 && ct.len() >= qt.len() + 2 && ct.starts_with(qt) {
        Some(0.90)
    } else if ct.len() <= 4 && qt.len() >= ct.len() + 2 && qt.starts_with(ct) {
        Some(0.88)
    } else {
        None
    }
}

struct FocusFallbackCtx<'a> {
    query_toks: &'a [String],
    cand_toks: &'a [&'a str],
    q_joined: &'a str,
    cand_norm: &'a str,
    jw_full: f64,
    dir_bonus: f64,
    allow_street_relax: bool,
    has_q_street_affix: bool,
    conflicting_street_affix: bool,
    dist_ok: bool,
    dist_total: usize,
    num_unmatched: usize,
}

/// Fallback when strict token coverage fails: middle-initial omission, given-name omission on
/// streets, or whole-string compound-spacing / 1-edit match.
fn try_focus_fallback_match(f: &FocusFallbackCtx<'_>) -> f64 {
    let FocusFallbackCtx {
        query_toks,
        cand_toks,
        q_joined,
        cand_norm,
        jw_full,
        dir_bonus,
        allow_street_relax,
        has_q_street_affix,
        conflicting_street_affix,
        dist_ok,
        dist_total,
        num_unmatched,
    } = *f;
    if dist_ok && dist_total > 0 && num_unmatched == 0 && !conflicting_street_affix && jw_full >= 0.91
    {
        return jw_full;
    }
    if allow_street_relax && dist_total >= 2 && !conflicting_street_affix && has_q_street_affix {
        let cand_dist: Vec<&str> = cand_toks
            .iter()
            .copied()
            .filter(|t| !is_focus_struct_tok(t) && (t.len() >= 4 || crate::contains_cjk(t)))
            .collect();
        let has_long_cand_dist = cand_dist
            .iter()
            .any(|t| t.len() >= 5 || crate::contains_cjk(t));
        if !cand_dist.is_empty()
            && has_long_cand_dist
            && cand_dist.len() < dist_total
            && cand_dist
                .iter()
                .all(|ct| query_toks.iter().any(|qt| qt.as_str() == *ct))
        {
            return (0.87_f64 + dir_bonus).min(0.91);
        }
    }
    let q_compact: String = q_joined.chars().filter(|c| !c.is_whitespace()).collect();
    let c_compact: String = cand_norm.chars().filter(|c| !c.is_whitespace()).collect();
    let q_chars = q_compact.chars().count();
    let c_chars = c_compact.chars().count();
    let has_cjk_compact = crate::contains_cjk(&q_compact) || crate::contains_cjk(&c_compact);
    let digits_match = q_compact
        .bytes()
        .filter(|b| b.is_ascii_digit())
        .eq(c_compact.bytes().filter(|b| b.is_ascii_digit()));
    let compound_match = digits_match
        && if has_cjk_compact {
            q_chars >= 3 && q_compact == c_compact
        } else {
            q_chars >= 7
                && q_chars.abs_diff(c_chars) <= 1
                && strsim::damerau_levenshtein(&q_compact, &c_compact) <= 1
        };
    if !conflicting_street_affix && compound_match {
        jw_full.max(0.93)
    } else {
        0.0
    }
}

/// Candidate-precision penalty for extra unmatched words or lane/branch numbers on `cand_toks`.
/// Returns `None` when the candidate has too many excess content tokens (`> query_toks.len() + 3`).
fn compute_extra_cand_penalty(
    query_toks: &[String],
    cand_toks: &[&str],
    allow_street_relax: bool,
) -> Option<f64> {
    let cand_content: Vec<&str> = cand_toks
        .iter()
        .copied()
        .filter(|t| !is_focus_struct_tok(t) && (t.chars().count() >= 2 || crate::contains_cjk(t)))
        .collect();
    if cand_content.len() > query_toks.len() + 3 {
        return None;
    }
    let mut extra_cand_num = 0usize;
    let mut extra_cand_word = 0usize;
    for &ct in &cand_content {
        let matched = query_toks.iter().any(|qt| {
            qt.as_str() == ct
                || (!crate::contains_cjk(qt)
                    && !crate::contains_cjk(ct)
                    && anchored_abbrev_score(qt, ct).is_some())
                || fuzzy_tok_sim(qt, ct).is_some()
        });
        if !matched {
            let is_num_or_lane = ct.bytes().any(|b| b.is_ascii_digit())
                || ct.chars().any(|c| matches!(c, '巷' | '弄' | '段'));
            if is_num_or_lane {
                extra_cand_num += 1;
            } else {
                extra_cand_word += 1;
            }
        }
    }
    let pen = if allow_street_relax {
        (extra_cand_num.min(3) as f64) * 0.08 + (extra_cand_word.min(4) as f64) * 0.012
    } else {
        (extra_cand_num.min(3) as f64) * 0.03 + (extra_cand_word.min(4) as f64) * 0.004
    };
    Some(pen)
}

/// Pure, language-agnostic TEXSPACE Section 5.5 focus-scoped entity matcher.
pub fn score_focus_entity_match(
    query_toks: &[String],
    cand_norm: &str,
    q_dir: Option<&str>,
) -> f64 {
    score_focus_entity_match_impl(query_toks, cand_norm, q_dir, false)
}

/// Token-aware fuzzy + initial-expansion + subset-containment scorer for local street rescue.
pub fn score_local_street_rescue(
    query_toks: &[String],
    cand_norm: &str,
    q_dir: Option<&str>,
) -> f64 {
    score_focus_entity_match_impl(query_toks, cand_norm, q_dir, true)
}

fn score_focus_entity_match_impl(
    query_toks: &[String],
    cand_norm: &str,
    q_dir: Option<&str>,
    allow_street_relax: bool,
) -> f64 {
    if query_toks.is_empty() || cand_norm.is_empty() {
        return 0.0;
    }
    let s_dir = extract_street_directional(cand_norm);
    if let (Some(qd), Some(sd)) = (q_dir, s_dir) {
        if are_opposite_directionals(qd, sd) {
            return 0.0;
        }
    }
    let cand_toks: Vec<&str> = cand_norm.split_whitespace().collect();
    if cand_toks.is_empty() {
        return 0.0;
    }
    let q_joined = query_toks.join(" ");
    let jw_full = strsim::jaro_winkler(&q_joined, cand_norm);
    let dir_bonus = if q_dir.is_some() && q_dir == s_dir { 0.04 } else { 0.0 };

    let q_street_affixes: Vec<&str> = query_toks
        .iter()
        .map(String::as_str)
        .filter(|t| is_bare_street_affix(t))
        .collect();
    let c_street_affixes: Vec<&str> = cand_toks
        .iter()
        .copied()
        .filter(|t| is_bare_street_affix(t))
        .collect();
    let conflicting_street_affix = !q_street_affixes.is_empty()
        && !c_street_affixes.is_empty()
        && !q_street_affixes.iter().any(|qa| c_street_affixes.contains(qa));

    // Pass 1: check whether at least one distinctive content token anchors the query.
    let has_distinctive_anchor = query_toks.iter().any(|qt| {
        if qt.is_empty() || is_focus_struct_tok(qt) || (!crate::contains_cjk(qt) && qt.len() < 4) {
            return false;
        }
        cand_toks
            .iter()
            .any(|&ct| qt == ct || fuzzy_tok_sim(qt, ct).is_some())
    });

    // Pass 2: score each query token against its best candidate token (order-independent).
    let (mut dist_matched, mut dist_total) = (0usize, 0usize);
    let (mut abbrev_matched, mut abbrev_total) = (0usize, 0usize);
    let mut num_unmatched = 0usize;
    let (mut tok_score_sum, mut weight_sum) = (0.0f64, 0.0f64);

    for qt in query_toks {
        if qt.is_empty() {
            continue;
        }
        let struct_tok = is_focus_struct_tok(qt);
        let is_cjk = crate::contains_cjk(qt);
        let is_num = qt.bytes().any(|b| b.is_ascii_digit());
        let is_dist = !struct_tok && (qt.len() >= 4 || is_cjk);
        let is_abbrev = !struct_tok && !is_cjk && (1..=3).contains(&qt.len());

        let w = if struct_tok {
            0.30
        } else if is_abbrev {
            0.55
        } else {
            1.25
        };
        weight_sum += w;
        if is_dist {
            dist_total += 1;
        } else if is_abbrev {
            abbrev_total += 1;
        }

        let mut best_t = 0.0f64;
        for &ct in &cand_toks {
            if qt == ct {
                best_t = 1.0;
                break;
            }
            if !struct_tok
                && has_distinctive_anchor
                && !is_cjk
                && !is_num
                && !crate::contains_cjk(ct)
                && !ct.bytes().any(|b| b.is_ascii_digit())
            {
                if let Some(s) = anchored_abbrev_score(qt, ct) {
                    best_t = best_t.max(s);
                    continue;
                }
                if qt.len() == 3
                    && (3..=5).contains(&ct.len())
                    && strsim::damerau_levenshtein(qt, ct) == 1
                {
                    best_t = best_t.max(0.89);
                    continue;
                }
            }
            if !struct_tok {
                if let Some(s) = fuzzy_tok_sim(qt, ct) {
                    best_t = best_t.max(s);
                }
            }
        }
        if is_dist && best_t >= 0.85 {
            dist_matched += 1;
        } else if is_abbrev && best_t >= 0.88 {
            abbrev_matched += 1;
        }
        if is_num && best_t < 1.0 {
            num_unmatched += 1;
        }
        tok_score_sum += best_t * w;
    }

    let dist_ok = if dist_total == 0 {
        jw_full >= 0.90
    } else if dist_total <= 2 {
        dist_matched == dist_total
    } else {
        dist_matched * 4 >= dist_total * 3
    };
    let abbrev_ok = abbrev_total == 0 || abbrev_matched == abbrev_total;
    if !dist_ok || !abbrev_ok || num_unmatched > 0 {
        return try_focus_fallback_match(&FocusFallbackCtx {
            query_toks,
            cand_toks: &cand_toks,
            q_joined: &q_joined,
            cand_norm,
            jw_full,
            dir_bonus,
            allow_street_relax,
            has_q_street_affix: !q_street_affixes.is_empty(),
            conflicting_street_affix,
            dist_ok,
            dist_total,
            num_unmatched,
        });
    }

    let Some(extra_pen) = compute_extra_cand_penalty(query_toks, &cand_toks, allow_street_relax)
    else {
        return 0.0;
    };

    let tok_avg = if weight_sum > 0.0 {
        tok_score_sum / weight_sum
    } else {
        0.0
    };
    let base = if dist_total > 0 && dist_matched == dist_total && !conflicting_street_affix {
        tok_avg.max(jw_full)
    } else if allow_street_relax
        && dist_total > 0
        && dist_matched == dist_total
        && conflicting_street_affix
    {
        let all_dist_strong = query_toks.iter().all(|qt| {
            if is_focus_struct_tok(qt) || (!crate::contains_cjk(qt) && qt.len() < 4) {
                return true;
            }
            cand_toks
                .iter()
                .any(|&ct| qt == ct || fuzzy_tok_sim(qt, ct).is_some_and(|s| s >= 0.92))
        });
        if all_dist_strong { tok_avg.max(0.86) } else { tok_avg }
    } else {
        tok_avg
    };
    ((base + dir_bonus).min(0.99) - extra_pen).max(0.0)
}
