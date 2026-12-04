//! Pure-Rust bounded Damerau-Levenshtein fuzzy matcher for TXG sorted alphabetical blocks.
//!
//! Operates directly on already-fetched `ATTR` and `ADMIN` blocks in RAM (0 extra HTTP requests
//! for typos that preserve the first 2 characters, plus 1-swap transposition probes for
//! early-character typos like `"dwonning"` -> `"downing"` or `"lnodon"` -> `"london"`).

use strsim::jaro_winkler;
use texspace_text::{is_bare_street_affix, is_international_postal_token};

use crate::format::StrFence;

/// Bounded Optimal String Alignment (Damerau-Levenshtein) distance on UTF-8 chars.
/// Returns `Some(dist)` if `dist <= max_dist`, else `None`.
pub(crate) fn damerau_levenshtein_bounded(a: &str, b: &str, max_dist: usize) -> Option<usize> {
    if a == b {
        return Some(0);
    }
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let m = ac.len();
    let n = bc.len();
    if m.abs_diff(n) > max_dist {
        return None;
    }
    if m == 0 {
        return (n <= max_dist).then_some(n);
    }
    if n == 0 {
        return (m <= max_dist).then_some(m);
    }
    let inf = max_dist + 1;
    let mut prev2 = vec![inf; n + 1];
    let mut prev1: Vec<usize> = (0..=n).collect();
    let mut cur = vec![inf; n + 1];

    for i in 1..=m {
        cur[0] = i;
        let mut row_min = cur[0];
        let lo = i.saturating_sub(max_dist).max(1);
        let hi = (i + max_dist).min(n);
        for val in cur.iter_mut().take(lo).skip(1) {
            *val = inf;
        }
        for j in lo..=hi {
            let cost = usize::from(ac[i - 1] != bc[j - 1]);
            let mut d = (prev1[j] + 1)
                .min(cur[j - 1] + 1)
                .min(prev1[j - 1] + cost);
            if i > 1 && j > 1 && ac[i - 1] == bc[j - 2] && ac[i - 2] == bc[j - 1] {
                d = d.min(prev2[j - 2] + 1);
            }
            cur[j] = d;
            if d < row_min {
                row_min = d;
            }
        }
        for val in cur.iter_mut().skip(hi + 1) {
            *val = inf;
        }
        if row_min > max_dist {
            return None;
        }
        std::mem::swap(&mut prev2, &mut prev1);
        std::mem::swap(&mut prev1, &mut cur);
    }
    let ans = prev1[n];
    (ans <= max_dist).then_some(ans)
}

/// Whether `key` is safe and eligible for typo-tolerant fuzzy block scanning.
/// Never fuzzy-matches pure numbers, short tokens, or postal codes (e.g. `94112`, `h3b2y5`, `sw1a 2aa`).
pub(crate) fn is_fuzzy_eligible(key: &str) -> bool {
    let len = key.chars().count();
    if len < 5 {
        return false;
    }
    if key.bytes().any(|b| b.is_ascii_digit()) {
        return false;
    }
    if is_international_postal_token(key) {
        return false;
    }
    // Skip bare street affixes or stopword-only keys
    if is_bare_street_affix(key) {
        return false;
    }
    // Never fuzzy-mutate short 2–3 letter IATA airport codes paired with `"airport"`
    // (e.g. `"bio airport"` must NOT fuzzy-match `"biq airport"`, nor `"ovb airport"` -> `"ovd airport"`).
    if let Some(prefix) = key.strip_suffix(" airport") {
        if (2..=3).contains(&prefix.len()) && prefix.bytes().all(|b| b.is_ascii_alphabetic()) {
            return false;
        }
    }
    true
}

/// Generate up to 2 early-character transposition probes for typos in the first 3 chars
/// (e.g. `"lnodon"` -> `"london"`, `"dwonning st"` -> `"downing st"`, `"cailfornia"` -> `"california"`).
pub(super) fn early_transposition_variants(key: &str) -> Vec<String> {
    if !is_fuzzy_eligible(key) {
        return Vec::new();
    }
    let chars: Vec<char> = key.chars().collect();
    if chars.len() < 5 {
        return Vec::new();
    }
    // Check first word length so we don't transpose across spaces (`"san ..."` -> `"nsa ..."`).
    let first_word_len = chars
        .iter()
        .position(|&c| c == ' ')
        .unwrap_or(chars.len());
    if first_word_len < 5 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(2);
    // Swap chars (0, 1) — handles `"lnodon"` -> `"london"`
    if chars[0] != chars[1] {
        let mut v = chars.clone();
        v.swap(0, 1);
        out.push(v.into_iter().collect());
    }
    // Swap chars (1, 2) — handles `"dwonning st"` -> `"downing st"`
    if chars[1] != chars[2] {
        let mut v = chars.clone();
        v.swap(1, 2);
        out.push(v.into_iter().collect());
    }
    out
}

fn split_trailing_street_suffix(s: &str) -> (&str, Option<&str>) {
    if let Some((head, tail)) = s.rsplit_once(' ') {
        if is_bare_street_affix(tail) {
            return (head, Some(tail));
        }
    }
    (s, None)
}

/// Return adjacent alphabetical neighbor fences (`±1` sharing the 1st char, `±2` sharing the
/// 2-char prefix, `±3` sharing the 3-char prefix) — catches typos that cross dense alphabetical
/// block boundaries (e.g. `"mision st"` vs `"mission st"` across 600+ `"mission *"` entries).
pub(super) fn find_neighbor_str_fences<'a>(fences: &'a [StrFence], key: &str) -> Vec<&'a StrFence> {
    if fences.is_empty() || key.is_empty() {
        return Vec::new();
    }
    let chars: Vec<char> = key.chars().take(3).collect();
    let Some(&first_ch) = chars.first() else {
        return Vec::new();
    };
    let prefix2: Option<String> = (chars.len() >= 2).then(|| chars[..2].iter().collect());
    let prefix3: Option<String> = (chars.len() >= 3).then(|| chars[..3].iter().collect());
    let pos = fences.partition_point(|f| f.first_key.as_str() <= key);
    let cur = pos.saturating_sub(1);
    let mut out = Vec::with_capacity(6);
    if cur > 0 && fences[cur - 1].first_key.starts_with(first_ch) {
        out.push(&fences[cur - 1]);
    }
    if cur + 1 < fences.len() && fences[cur + 1].first_key.starts_with(first_ch) {
        out.push(&fences[cur + 1]);
    }
    if let Some(p2) = prefix2.as_deref() {
        if cur >= 2 && fences[cur - 2].first_key.starts_with(p2) {
            out.push(&fences[cur - 2]);
        }
        if cur + 2 < fences.len() && fences[cur + 2].first_key.starts_with(p2) {
            out.push(&fences[cur + 2]);
        }
    }
    if let Some(p3) = prefix3.as_deref() {
        if cur >= 3 && fences[cur - 3].first_key.starts_with(p3) {
            out.push(&fences[cur - 3]);
        }
        if cur + 3 < fences.len() && fences[cur + 3].first_key.starts_with(p3) {
            out.push(&fences[cur + 3]);
        }
    }
    out
}

/// Scan an already-loaded alphabetically sorted slice of rows (`ATTR` / `ADMIN` block in RAM)
/// for the best typo match to `query_key` (0 extra HTTP requests!).
/// Ties at the same edit distance prefer higher `get_weight(row)` (entity count / shard count / popularity)
/// so `"california"` beats obscure `"californian"` and `"philadelphia"` beats `"philidalphia"`.
/// Returns `Some((index, edit_dist, text_score, weight))`.
pub(crate) fn fuzzy_find_in_sorted_rows_weighted<T, FK, FW>(
    rows: &[T],
    query_key: &str,
    get_key: FK,
    get_weight: FW,
) -> Option<(usize, usize, f64, u64)>
where
    FK: Fn(&T) -> &str,
    FW: Fn(&T) -> u64,
{
    if rows.is_empty() || !is_fuzzy_eligible(query_key) {
        return None;
    }
    let (q_head, q_sfx) = split_trailing_street_suffix(query_key);
    let q_head_len = q_head.chars().count();
    if q_head_len < 4 {
        return None;
    }
    let max_dist: usize = if q_head_len >= 8 { 2 } else { 1 };
    let q_first = q_head.chars().next()?;

    let mut best: Option<(usize, usize, f64, u64)> = None; // (idx, edit_dist, jw, weight)

    for (idx, row) in rows.iter().enumerate() {
        let cand = get_key(row);
        if cand.len() < 4 || cand.bytes().any(|b| b.is_ascii_digit()) {
            continue;
        }
        let (c_head, c_sfx) = split_trailing_street_suffix(cand);
        // If query specified a street suffix (`"mision st"`), require exact suffix match (`"mission st"`).
        if q_sfx != c_sfx {
            continue;
        }
        let Some(c_first) = c_head.chars().next() else {
            continue;
        };
        if c_first != q_first {
            continue;
        }
        let c_head_len = c_head.chars().count();
        if c_head_len.abs_diff(q_head_len) > max_dist {
            continue;
        }
        let Some(dist) = damerau_levenshtein_bounded(q_head, c_head, max_dist) else {
            continue;
        };
        if dist == 0 {
            continue;
        }
        let jw = jaro_winkler(q_head, c_head);
        let min_jw = if dist == 1 { 0.87 } else { 0.90 };
        if jw < min_jw {
            continue;
        }
        let w = get_weight(row);
        let better = match best {
            None => true,
            Some((_, bdist, bjw, bw)) => {
                dist < bdist
                    || (dist == bdist && (w > bw || (w == bw && jw > bjw)))
            }
        };
        if better {
            best = Some((idx, dist, jw, w));
        }
    }

    best.map(|(idx, dist, jw, w)| {
        let score = if dist == 1 {
            (0.88 + (jw - 0.87).max(0.0) * 0.25).min(0.91)
        } else {
            (0.84 + (jw - 0.90).max(0.0) * 0.25).min(0.87)
        };
        (idx, dist, score, w)
    })
}

/// Convenience wrapper with uniform weights (for unit tests).
#[cfg(test)]
pub(super) fn fuzzy_find_in_sorted_rows<T, F>(
    rows: &[T],
    query_key: &str,
    get_key: F,
) -> Option<(usize, f64)>
where
    F: Fn(&T) -> &str,
{
    fuzzy_find_in_sorted_rows_weighted(rows, query_key, get_key, |_| 1).map(|(i, _, s, _)| (i, s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn damerau_handles_insert_delete_substitute_transpose() {
        assert_eq!(damerau_levenshtein_bounded("mision", "mission", 1), Some(1));
        assert_eq!(damerau_levenshtein_bounded("califronia", "california", 1), Some(1));
        assert_eq!(damerau_levenshtein_bounded("san fransisco", "san francisco", 1), Some(1));
        assert_eq!(damerau_levenshtein_bounded("philidelphia", "philadelphia", 1), Some(1));
        assert_eq!(damerau_levenshtein_bounded("dwonning", "downing", 2), Some(2));
        assert_eq!(damerau_levenshtein_bounded("california", "new york", 2), None);
    }

    #[test]
    fn fuzzy_block_scan_matches_typos_and_preserves_suffix() {
        let rows = [
            "misery rd",
            "mission ave",
            "mission st",
            "mississippi st",
            "missouri st",
        ];
        let hit = fuzzy_find_in_sorted_rows(&rows, "mision st", |s| s);
        assert_eq!(hit.map(|(i, _)| rows[i]), Some("mission st"));

        // Never fuzzy-matches postcodes or numbers
        assert!(!is_fuzzy_eligible("94112"));
        assert!(!is_fuzzy_eligible("h3b2y5"));
        assert!(!is_fuzzy_eligible("sw1a 2aa"));
    }

    #[test]
    fn early_transposition_recovers_leading_char_swaps() {
        let v = early_transposition_variants("lnodon");
        assert!(v.contains(&"london".to_string()));
        let v2 = early_transposition_variants("dwoning st");
        assert!(v2.contains(&"downing st".to_string()));
    }
}
