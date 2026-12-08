//! House number, secondary unit, and international postcode extraction & concordance.

use crate::{
    is_bare_street_affix, is_international_postal_token, is_numeric_like, is_stopword,
    normalize_housenumber,
};

use super::is_directional;

/// If `norm` is a spaced 2-token Canadian (`"h3b 2y5"`) or Dutch (`"1012 js"`) unit postcode,
/// return its compact glued form (`"h3b2y5"`, `"1012js"`). Excludes US/English street suffixes.
pub fn spaced_fine_postcode_glued(norm: &str) -> Option<String> {
    let (a, b) = norm.split_once(' ')?;
    if b.contains(' ') {
        return None;
    }
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    // Canadian: A1A 1A1
    if ab.len() == 3
        && bb.len() == 3
        && ab[0].is_ascii_alphabetic()
        && ab[1].is_ascii_digit()
        && ab[2].is_ascii_alphabetic()
        && bb[0].is_ascii_digit()
        && bb[1].is_ascii_alphabetic()
        && bb[2].is_ascii_digit()
    {
        return Some(format!("{a}{b}"));
    }
    // Dutch: 1234 AB (guard against 4-digit house number + 2-letter street suffix/directional)
    if ab.len() == 4
        && bb.len() == 2
        && ab.iter().all(|c| c.is_ascii_digit())
        && bb.iter().all(|c| c.is_ascii_alphabetic())
        && !matches!(
            b,
            "st" | "rd" | "dr" | "ln" | "ct" | "pl" | "av" | "ne" | "nw" | "se" | "sw"
        )
    {
        return Some(format!("{a}{b}"));
    }
    None
}

pub fn is_unit_designator(tok: &str) -> bool {
    matches!(
        tok,
        "suite" | "ste" | "apt" | "apartment" | "unit" | "fl" | "floor" | "level" | "lvl"
            | "shop" | "flat" | "room" | "rm" | "bldg" | "building" | "lok" | "lokal" | "ofis"
            | "kv" | "kvartira" | "pom" | "korp" | "korpus" | "stroenie" | "etazh" | "kab"
            | "kom" | "lit"
    )
}

pub fn is_house_number_prefix(tokens: &[String], idx: usize) -> bool {
    if matches!(tokens[idx].as_str(), "號" | "号")
        && idx > 0
        && is_numeric_like(&tokens[idx - 1])
    {
        return true;
    }
    matches!(tokens[idx].as_str(), "no" | "nr" | "num" | "numero" | "d" | "dom")
        && tokens.get(idx + 1).is_some_and(|t| is_numeric_like(t))
}

pub(super) fn is_en_street_suffix_tok(t: &str) -> bool {
    matches!(
        t,
        "st" | "street"
            | "ave"
            | "avenue"
            | "blvd"
            | "boulevard"
            | "dr"
            | "drive"
            | "rd"
            | "road"
            | "ln"
            | "lane"
            | "ct"
            | "court"
            | "cir"
            | "circle"
            | "ter"
            | "terrace"
            | "pkwy"
            | "parkway"
            | "hwy"
            | "highway"
            | "fwy"
            | "freeway"
            | "expy"
            | "expressway"
            | "trl"
            | "trail"
            | "way"
            | "pl"
            | "place"
            | "plz"
            | "plaza"
            | "sq"
            | "square"
            | "pike"
            | "loop"
    )
}

pub fn is_likely_zip_token(tokens: &[String], idx: usize, tok: &str) -> bool {
    if !(5..=6).contains(&tok.len()) || !tok.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    if idx > 0
        && (is_unit_designator(&tokens[idx - 1])
            || matches!(
                tokens[idx - 1].as_str(),
                "rd" | "hwy" | "rt" | "sr" | "cr" | "us" | "county" | "state" | "fm" | "rm"
            ))
    {
        return false;
    }
    // Protect 5-digit house numbers even when preceded by a business name.
    if tok.len() == 5 && idx + 2 < tokens.len() {
        let prev_is_state = idx > 0
            && tokens[idx - 1].len() == 2
            && tokens[idx - 1].bytes().all(|b| b.is_ascii_alphabetic());
        if !prev_is_state {
            let saw_suffix = tokens
                .iter()
                .skip(idx + 1)
                .take(4)
                .take_while(|t| !(t.len() >= 4 && t.bytes().all(|b| b.is_ascii_digit())))
                .any(|t| is_en_street_suffix_tok(t.as_str()));
            if saw_suffix {
                return false;
            }
        }
    }
    if idx + 1 == tokens.len() && idx >= 2 {
        return true;
    }
    if idx > 0
        && tokens[idx - 1].len() == 2
        && tokens[idx - 1].chars().all(|c| c.is_ascii_alphabetic())
    {
        return true;
    }
    idx >= 2
}

pub fn is_zip_plus4_extension(tokens: &[String], idx: usize) -> bool {
    if idx < 2 {
        return false;
    }
    let tok = &tokens[idx];
    tok.len() == 4
        && tok.bytes().all(|b| b.is_ascii_digit())
        && is_likely_zip_token(tokens, idx - 1, &tokens[idx - 1])
}

pub fn count_meaningful_tokens(tokens: &[String], unit_mask: u64) -> usize {
    let mut count = 0usize;
    let mut skip_next = false;
    for (idx, tok) in tokens.iter().enumerate() {
        if idx < 64 && (unit_mask & (1u64 << idx)) != 0 {
            skip_next = false;
            continue;
        }
        if skip_next {
            skip_next = false;
            continue;
        }
        if is_unit_designator(tok) {
            skip_next = true;
            continue;
        }
        if is_house_number_prefix(tokens, idx) || is_zip_plus4_extension(tokens, idx) {
            continue;
        }
        if !is_stopword(tok) {
            count += 1;
        }
    }
    count
}

pub fn is_fine_unit_postcode(attr_norm: &str) -> bool {
    let compact: String = attr_norm.chars().filter(|c| !c.is_whitespace()).collect();
    let b = compact.as_bytes();
    let n = b.len();
    if !(5..=7).contains(&n) || !b.iter().all(|c| c.is_ascii_alphanumeric()) {
        return false;
    }
    let uk_outward_ok = b[0].is_ascii_alphabetic()
        && (b[1].is_ascii_digit() || (b[1].is_ascii_alphabetic() && b[2].is_ascii_digit()));
    let is_uk_full = uk_outward_ok
        && b[n - 3].is_ascii_digit()
        && b[n - 2].is_ascii_alphabetic()
        && b[n - 1].is_ascii_alphabetic();
    let is_ca_full = n == 6
        && b[0].is_ascii_alphabetic()
        && (b'1'..=b'9').contains(&b[1])
        && b[2].is_ascii_alphabetic()
        && b[3].is_ascii_digit()
        && b[4].is_ascii_alphabetic()
        && b[5].is_ascii_digit();
    let is_nl_full = n == 6
        && b[0..4].iter().all(|c| c.is_ascii_digit())
        && b[4].is_ascii_alphabetic()
        && b[5].is_ascii_alphabetic();
    is_uk_full || is_ca_full || is_nl_full
}

pub fn extract_unmapped_house_numbers(tokens: &[String], covered_mask: u64) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    for (idx, tok) in tokens.iter().enumerate() {
        if idx >= 64 || (covered_mask & (1u64 << idx)) != 0 {
            continue;
        }
        if (idx > 0 && is_unit_designator(&tokens[idx - 1])) || is_zip_plus4_extension(tokens, idx)
        {
            continue;
        }
        if idx >= 2
            && !out.is_empty()
            && matches!(
                tokens[idx - 1].as_str(),
                "hwy" | "highway" | "route" | "rt" | "rte" | "sr" | "cr" | "fm" | "rm" | "ih"
                    | "us" | "interstate" | "km"
            )
        {
            continue;
        }
        if idx == 0
            && tok == "one"
            && tokens.iter().skip(1).take(4).any(|t| is_bare_street_affix(t))
        {
            out.push((idx, "1".to_string()));
            continue;
        }
        let norm = normalize_housenumber(tok);
        let b = norm.as_bytes();
        // Glued house-number prefix + digits (`"no12"`, `"nr45"`, `"nro8"`, `"num22"`, `"n14"`).
        for pfx in ["nro", "num", "no", "nr", "n"] {
            if let Some(rest) = norm.strip_prefix(pfx) {
                let rb = rest.as_bytes();
                let lead = rb.iter().take_while(|c| c.is_ascii_digit()).count();
                if (1..=4).contains(&lead)
                    && rb.len() <= lead + 1
                    && rb[lead..].iter().all(|c| c.is_ascii_alphabetic())
                    && rest[..lead].parse::<u32>().is_ok_and(|v| v > 0)
                {
                    let is_uk_outward = pfx == "n"
                        && tokens.get(idx + 1).is_some_and(|nxt| {
                            nxt.len() == 3
                                && nxt.as_bytes()[0].is_ascii_digit()
                                && nxt.as_bytes()[1].is_ascii_alphabetic()
                                && nxt.as_bytes()[2].is_ascii_alphabetic()
                        });
                    if !is_uk_outward {
                        out.push((idx, rest.to_string()));
                        break;
                    }
                }
            }
        }
        if out.last().is_some_and(|&(i, _)| i == idx) {
            continue;
        }
        let is_midwest_grid_hn = idx == 0
            && ((3..=6).contains(&b.len())
                && matches!(b[0], b'n' | b's' | b'e' | b'w')
                && b[1..].iter().all(|c| c.is_ascii_digit())
                || (5..=12).contains(&b.len())
                    && matches!(b[0], b'n' | b's' | b'e' | b'w')
                    && b.iter()
                        .skip(1)
                        .filter(|c| matches!(c, b'n' | b's' | b'e' | b'w'))
                        .count()
                        == 1
                    && b.iter()
                        .all(|c| c.is_ascii_digit() || matches!(c, b'n' | b's' | b'e' | b'w')));
        if is_midwest_grid_hn {
            out.push((idx, norm));
            continue;
        }
        let leading_digits_len = norm.bytes().take_while(|c| c.is_ascii_digit()).count();
        let leading_val: i64 = norm[..leading_digits_len].parse().unwrap_or(0);
        if leading_val <= 0 {
            continue;
        }
        let tail = &norm[leading_digits_len..];
        let is_euro_modifier = (1..=4).contains(&leading_digits_len)
            && matches!(tail, "bis" | "ter" | "quater" | "quinquies");
        let is_short_alpha_suffix = (1..=4).contains(&leading_digits_len)
            && tail.len() == 2
            && tail.bytes().all(|c| c.is_ascii_alphabetic())
            && !matches!(
                tail,
                "st" | "nd" | "rd" | "th" | "km" | "mm" | "cm" | "mi" | "ft" | "lb" | "oz" | "kg"
                    | "am" | "pm" | "hr"
            )
            && !is_international_postal_token(&norm);
        let alpha_cnt = norm.chars().filter(|c| c.is_ascii_alphabetic()).count();
        let mostly_digits = is_numeric_like(&norm)
            || (norm.len() <= 6 && alpha_cnt <= 1)
            || is_euro_modifier
            || is_short_alpha_suffix
            || (norm.len() <= 8
                && alpha_cnt <= 2
                && b.last().is_some_and(|c| c.is_ascii_digit())
                && !is_international_postal_token(&norm));
        if mostly_digits {
            out.push((idx, norm));
        }
    }
    out
}

pub fn parse_adjacent_house_range(
    tokens: &[String],
    tok_idx: usize,
    street_start: usize,
    max_span: u32,
) -> Option<(String, String, usize)> {
    parse_adjacent_house_range_span(tokens, tok_idx, street_start, 0, max_span, 0, 0)
}

/// Bidirectional building-number range parser supporting BOTH leading (`"12-14 High St"`) and
/// trailing (`"Calle Mayor 12-14"`, `"Via Roma 12/14"`, `"Hauptstraße 10-12"`) building ranges.
pub fn parse_adjacent_house_range_span(
    tokens: &[String],
    tok_idx: usize,
    street_start: usize,
    street_len: usize,
    max_span: u32,
    clause_break_mask: u64,
    covered_mask: u64,
) -> Option<(String, String, usize)> {
    let is_leading = tok_idx + 2 == street_start;
    let is_trailing = street_len > 0
        && (tok_idx == street_start + street_len
            || (tok_idx == street_start + street_len + 1
                && tokens.get(street_start + street_len).is_some_and(|t| {
                    matches!(
                        t.as_str(),
                        "no" | "nr" | "num" | "numero" | "nro" | "n" | "km" | "br" | "d"
                    ) || is_directional(t.as_str())
                })));
    if !is_leading && !is_trailing {
        return None;
    }
    if tok_idx < 64 && (clause_break_mask & (1u64 << tok_idx)) != 0 {
        return None;
    }
    let next_idx = tok_idx + 1;
    if next_idx < 64 && (covered_mask & (1u64 << next_idx)) != 0 {
        return None;
    }
    let a = tokens.get(tok_idx)?;
    let b = tokens.get(next_idx)?;
    if !is_numeric_like(a) || !is_numeric_like(b) {
        return None;
    }
    let n1: u32 = a.parse().ok()?;
    let n2: u32 = b.parse().ok()?;
    let eff_span = if is_trailing && b.len() >= 4 {
        max_span.min(50)
    } else {
        max_span
    };
    if n1 > 0 && n2 > n1 && (n2 - n1) <= eff_span {
        Some((format!("{n1}-{n2}"), b.clone(), next_idx))
    } else {
        None
    }
}

pub fn is_housenumber_modifier(tok: &str) -> bool {
    matches!(tok, "bis" | "ter" | "quater")
}

pub fn is_single_unit_letter(tok: &str) -> bool {
    tok.len() == 1 && tok.as_bytes()[0].is_ascii_alphabetic() && !is_directional(tok)
}

pub fn is_house_number_adjacent(
    tokens: &[String],
    tok_idx: usize,
    street_start: usize,
    street_len: usize,
) -> bool {
    is_house_number_adjacent_masked(tokens, tok_idx, street_start, street_len, 0)
}

/// Adjacency check between a candidate house number `tok_idx` and a street span, transparently
/// bridging tokens masked as secondary units or descriptive parenthetical notes in `unit_mask`.
pub fn is_house_number_adjacent_masked(
    tokens: &[String],
    tok_idx: usize,
    street_start: usize,
    street_len: usize,
    unit_mask: u64,
) -> bool {
    let end = street_start + street_len;
    if tok_idx + 1 == street_start || tok_idx == end {
        return true;
    }
    if unit_mask != 0 {
        if tok_idx < street_start {
            if ((tok_idx + 1)..street_start)
                .all(|i| i < 64 && (unit_mask & (1u64 << i)) != 0)
            {
                return true;
            }
        } else if tok_idx > end
            && !crate::contains_cjk(&tokens[street_start])
            && !crate::contains_cjk(&tokens[tok_idx])
            && (end..tok_idx).all(|i| i < 64 && (unit_mask & (1u64 << i)) != 0)
        {
            return true;
        }
    }
    if tok_idx == end + 1
        && tokens.get(end).is_some_and(|t| {
            matches!(
                t.as_str(),
                "no" | "nr" | "num" | "numero" | "nro" | "n" | "km" | "br" | "d"
            ) || is_directional(t.as_str())
                || (is_numeric_like(t)
                    && tokens.get(tok_idx).is_some_and(|t2| {
                        is_numeric_like(t2)
                            && t.parse::<u32>()
                                .ok()
                                .zip(t2.parse::<u32>().ok())
                                .is_some_and(|(n1, n2)| n1 > 0 && n2 > n1 && (n2 - n1) <= 200)
                    }))
        })
    {
        return true;
    }
    if tok_idx + 2 == street_start
        && tokens.get(tok_idx + 1).is_some_and(|t| {
            is_directional(t.as_str())
                || is_single_unit_letter(t.as_str())
                || is_housenumber_modifier(t.as_str())
                || (matches!(
                    t.as_str(),
                    "us" | "state" | "county" | "co" | "old" | "business" | "bus" | "alt" | "historic"
                ) && tokens
                    .get(street_start)
                    .is_some_and(|s| matches!(s.as_str(), "hwy" | "rt" | "rd" | "sr" | "cr")))
        })
    {
        return true;
    }
    parse_adjacent_house_range(tokens, tok_idx, street_start, 200).is_some()
}

pub fn effective_housenumber_for_street(
    tokens: &[String],
    tok_idx: usize,
    hn: &str,
    street_start: usize,
) -> (String, usize) {
    effective_housenumber_for_street_span(tokens, tok_idx, hn, street_start, 0, 0)
}

pub fn effective_housenumber_for_street_span(
    tokens: &[String],
    tok_idx: usize,
    hn: &str,
    street_start: usize,
    street_len: usize,
    clause_break_mask: u64,
) -> (String, usize) {
    let hn_pure_digits = !hn.is_empty() && hn.bytes().all(|b| b.is_ascii_digit());
    if tok_idx + 2 == street_start {
        if let Some(mid) = tokens.get(tok_idx + 1) {
            if (hn_pure_digits && is_single_unit_letter(mid.as_str()))
                || is_housenumber_modifier(mid.as_str())
            {
                return (format!("{hn}{mid}"), 1);
            }
        }
    } else if street_len > 0
        && tok_idx >= street_start + street_len
        && (tok_idx >= 64 || (clause_break_mask & (1u64 << tok_idx)) == 0)
    {
        if let Some(next) = tokens.get(tok_idx + 1) {
            if is_housenumber_modifier(next.as_str()) {
                return (format!("{hn}{next}"), 1);
            }
            if hn_pure_digits && is_single_unit_letter(next.as_str()) {
                let next_idx = tok_idx + 1;
                let next_at_boundary = next_idx + 1 == tokens.len()
                    || (next_idx < 64 && (clause_break_mask & (1u64 << next_idx)) != 0)
                    || tokens
                        .get(next_idx + 1)
                        .is_some_and(|t| t.bytes().all(|b| b.is_ascii_digit()));
                if next_at_boundary {
                    return (format!("{hn}{next}"), 1);
                }
            }
        }
    }
    (hn.to_string(), 0)
}

pub fn try_hyphenated_zone_prefix(
    tokens: &[String],
    tok_idx: usize,
    effective_hn: &str,
    covered_mask: u64,
) -> Option<(String, usize)> {
    if tok_idx == 0 {
        return None;
    }
    let prev_idx = tok_idx - 1;
    if prev_idx < 64 && (covered_mask & (1u64 << prev_idx)) != 0 {
        return None;
    }
    if prev_idx > 0 && is_unit_designator(&tokens[prev_idx - 1]) {
        return None;
    }
    let prev = &tokens[prev_idx];
    let prev_is_zone = (1..=3).contains(&prev.len()) && prev.chars().all(|c| c.is_ascii_digit());
    let hn_digits = effective_hn
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .count();
    if !prev_is_zone || !(2..=4).contains(&hn_digits) {
        return None;
    }
    if prev.len() == 1 && hn_digits <= 2 && !effective_hn.starts_with('0') {
        if let (Ok(n1), Ok(n2)) = (prev.parse::<u32>(), effective_hn[..hn_digits].parse::<u32>()) {
            if n2 > n1 && (n1 % 2 == n2 % 2) {
                return None;
            }
        }
    }
    Some((format!("{prev}{effective_hn}"), prev_idx))
}

pub fn extract_query_postcodes(tokens: &[String], unit_mask: u64) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push_unique = |s: String| {
        if s.len() >= 4 && !out.contains(&s) {
            out.push(s);
        }
    };

    let numeric_tok_count = tokens
        .iter()
        .enumerate()
        .filter(|&(i, t)| {
            (i >= 64 || (unit_mask & (1u64 << i)) == 0)
                && !t.is_empty()
                && t.chars().all(|c| c.is_ascii_digit())
        })
        .count();

    for (idx, tok) in tokens.iter().enumerate() {
        if idx < 64 && (unit_mask & (1u64 << idx)) != 0 {
            continue;
        }
        let len = tok.len();
        let all_digits = len > 0 && tok.bytes().all(|b| b.is_ascii_digit());
        let has_alpha = tok.bytes().any(|b| b.is_ascii_alphabetic());
        let has_digit = tok.bytes().any(|b| b.is_ascii_digit());

        if all_digits {
            if (5..=8).contains(&len) && (idx > 0 || tokens.len() <= 2) {
                push_unique(tok.clone());
                if len == 8 {
                    push_unique(format!("{}-{}", &tok[..5], &tok[5..]));
                }
            } else if len == 4 && !is_zip_plus4_extension(tokens, idx) {
                let is_trailing = idx + 1 == tokens.len();
                let next_is_nl_letters = tokens
                    .get(idx + 1)
                    .is_some_and(|n| n.len() == 2 && n.bytes().all(|b| b.is_ascii_alphabetic()));
                let followed_by_en_suffix = tokens
                    .iter()
                    .skip(idx + 1)
                    .take(4)
                    .any(|t| is_en_street_suffix_tok(t.as_str()));
                if tokens.len() <= 2
                    || (idx > 0
                        && (is_trailing
                            || numeric_tok_count >= 2
                            || next_is_nl_letters
                            || !followed_by_en_suffix))
                {
                    push_unique(tok.clone());
                }
            }
        } else if (5..=8).contains(&len)
            && has_alpha
            && has_digit
            && tok.bytes().all(|b| b.is_ascii_alphanumeric())
            && (idx > 0 || tokens.len() <= 2)
        {
            push_unique(tok.to_ascii_lowercase());
        }

        if let Some(next) = tokens.get(idx + 1) {
            let nlen = next.len();
            let next_all_digits = nlen > 0 && next.bytes().all(|b| b.is_ascii_digit());
            let next_all_alpha = nlen > 0 && next.bytes().all(|b| b.is_ascii_alphabetic());
            let next_alnum = nlen > 0 && next.bytes().all(|b| b.is_ascii_alphanumeric());

            if all_digits
                && len == 4
                && next_all_alpha
                && nlen == 2
                && !matches!(
                    next.as_str(),
                    "st" | "rd" | "dr" | "ln" | "ct" | "pl" | "av" | "ne" | "nw" | "se" | "sw"
                )
            {
                push_unique(format!("{}{}", tok, next.to_ascii_lowercase()));
            }
            if all_digits
                && next_all_digits
                && (idx > 0 || tokens.len() <= 3)
                && matches!(
                    (len, nlen),
                    (2, 3) | (3, 2) | (3, 4) | (4, 3) | (5, 3) | (5, 4)
                )
            {
                push_unique(format!("{tok}{next}"));
            }
            if (2..=4).contains(&len)
                && has_alpha
                && has_digit
                && tok.as_bytes()[0].is_ascii_alphabetic()
                && tok.bytes().all(|b| b.is_ascii_alphanumeric())
                && (3..=4).contains(&nlen)
                && next_alnum
                && next.bytes().any(|b| b.is_ascii_digit())
            {
                push_unique(format!(
                    "{}{}",
                    tok.to_ascii_lowercase(),
                    next.to_ascii_lowercase()
                ));
            }
        }
    }
    out
}

/// Compact lowercase alphanumeric form of a postcode (`"2012 ST"` == `"2012st"`, `"05641-000"` == `"05641000"`).
pub fn compact_postcode(raw: &str) -> String {
    let stripped = raw
        .split_once('-')
        .and_then(|(pfx, rest)| {
            if (1..=2).contains(&pfx.len())
                && pfx.bytes().all(|b| b.is_ascii_alphabetic())
                && rest.len() >= 4
                && rest.bytes().all(|b| b.is_ascii_digit())
            {
                Some(rest)
            } else {
                None
            }
        })
        .unwrap_or(raw);
    stripped
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PostcodeConcordance {
    Exact,
    SamePrefix,
    Conflict,
    Unknown,
}

pub fn postcode_concordance(addr_pc: &str, query_pcs: &[String]) -> PostcodeConcordance {
    if query_pcs.is_empty() {
        return PostcodeConcordance::Unknown;
    }
    let ac = compact_postcode(addr_pc);
    if ac.len() < 3 {
        return PostcodeConcordance::Unknown;
    }
    for qp in query_pcs {
        if qp == &ac
            || (qp.len() >= 5
                && ac.len() >= 5
                && (qp.starts_with(&ac[..5]) || ac.starts_with(&qp[..5])))
            || (ac.len() == 3 && qp.len() >= 6 && qp.starts_with(&ac))
            || (qp.len() == 3 && ac.len() >= 5 && ac.starts_with(qp.as_str()))
        {
            return PostcodeConcordance::Exact;
        }
    }
    for qp in query_pcs {
        let pfx_len = if ac.bytes().all(|b| b.is_ascii_digit())
            && qp.bytes().all(|b| b.is_ascii_digit())
            && ac.len() == 5
            && qp.len() == 5
        {
            2
        } else {
            3
        };
        if ac.len() >= pfx_len && qp.len() >= pfx_len && ac[..pfx_len] == qp[..pfx_len] {
            return PostcodeConcordance::SamePrefix;
        }
    }
    PostcodeConcordance::Conflict
}
