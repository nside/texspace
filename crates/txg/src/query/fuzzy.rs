//! Pure-Rust bounded Damerau-Levenshtein fuzzy matcher for TXG sorted alphabetical blocks.
//!
//! Operates directly on already-fetched `ATTR` and `ADMIN` blocks in RAM (0 extra HTTP requests
//! for typos that preserve the first 2 characters, plus 1-swap transposition probes for
//! early-character typos like `"dwonning"` -> `"downing"` or `"lnodon"` -> `"london"`).

use std::collections::HashMap;
use std::sync::Arc;

use strsim::jaro_winkler;
use texspace_text::{is_bare_street_affix, is_international_postal_token};

use crate::codec::BlockRef;
use crate::format::{StrFence, find_str_fence};

/// Bounded Optimal String Alignment (Damerau-Levenshtein) DP over generic slices `a` and `b`.
/// Uses zero-allocation stack rows when `b.len() <= 64`, falling back to heap rows otherwise.
#[inline]
fn damerau_slice_bounded<T: PartialEq>(a: &[T], b: &[T], max_dist: usize) -> Option<usize> {
    let m = a.len();
    let n = b.len();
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
    #[inline]
    fn run_dp<'a, T: PartialEq>(
        a: &[T],
        b: &[T],
        max_dist: usize,
        mut prev2: &'a mut [usize],
        mut prev1: &'a mut [usize],
        mut cur: &'a mut [usize],
    ) -> Option<usize> {
        let m = a.len();
        let n = b.len();
        let inf = max_dist + 1;
        for (j, slot) in prev1.iter_mut().enumerate().take(n + 1) {
            *slot = j;
        }
        for i in 1..=m {
            cur[0] = i;
            let mut row_min = i;
            let lo = i.saturating_sub(max_dist).max(1);
            let hi = (i + max_dist).min(n);
            for slot in &mut cur[1..lo] {
                *slot = inf;
            }
            for j in lo..=hi {
                let cost = usize::from(a[i - 1] != b[j - 1]);
                let mut d = (prev1[j] + 1)
                    .min(cur[j - 1] + 1)
                    .min(prev1[j - 1] + cost);
                if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                    d = d.min(prev2[j - 2] + 1);
                }
                cur[j] = d;
                if d < row_min {
                    row_min = d;
                }
            }
            for slot in &mut cur[(hi + 1)..=n] {
                *slot = inf;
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
    if n <= 64 {
        let mut prev2 = [inf; 65];
        let mut prev1 = [inf; 65];
        let mut cur = [inf; 65];
        run_dp(a, b, max_dist, &mut prev2, &mut prev1, &mut cur)
    } else {
        let mut prev2 = vec![inf; n + 1];
        let mut prev1 = vec![inf; n + 1];
        let mut cur = vec![inf; n + 1];
        run_dp(a, b, max_dist, &mut prev2, &mut prev1, &mut cur)
    }
}

/// Bounded Optimal String Alignment (Damerau-Levenshtein) distance on UTF-8 chars.
/// Returns `Some(dist)` if `dist <= max_dist`, else `None`.
pub(crate) fn damerau_levenshtein_bounded(a: &str, b: &str, max_dist: usize) -> Option<usize> {
    if a == b {
        return Some(0);
    }
    if a.is_ascii() && b.is_ascii() {
        return damerau_slice_bounded(a.as_bytes(), b.as_bytes(), max_dist);
    }
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    damerau_slice_bounded(&ac, &bc, max_dist)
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
    // Check first word length so we don't transpose across spaces (`"san ..."` -> `"nsa ..."`),
    // and never transpose a valid leading street affix (`"rue beauchemin"` -> `"ure beauchemin"`).
    // Allow 3-4 char leading words in >= 8-char multi-word phrases (`"asn francisco"`, `"enw york"`,
    // `"ols angeles"`) because swaps (0,1) and (1,2) stay strictly inside the first word.
    let first_word_len = chars
        .iter()
        .position(|&c| c == ' ')
        .unwrap_or(chars.len());
    if first_word_len < 3 || (first_word_len < 5 && chars.len() < 8) {
        return Vec::new();
    }
    if first_word_len < chars.len() {
        let first_word: String = chars[..first_word_len].iter().collect();
        if is_bare_street_affix(&first_word) {
            return Vec::new();
        }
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

/// Return adjacent alphabetical neighbor fences (`±1` sharing the 1st char / leading prefix word,
/// `±2` sharing the 2-char distinctive prefix, `±3..4` sharing the 3-char distinctive prefix) —
/// catches typos that cross dense alphabetical block boundaries (e.g. `"mision st"` vs `"mission st"`
/// across 600+ `"mission *"` entries) without fanning out across unrelated `"rue a..z"` / `"st a..z"` blocks.
pub(super) fn find_neighbor_str_fences<'a>(fences: &'a [StrFence], key: &str) -> Vec<&'a StrFence> {
    if fences.is_empty() || key.is_empty() {
        return Vec::new();
    }
    let chars: Vec<char> = key.chars().take(8).collect();
    let Some(&first_ch) = chars.first() else {
        return Vec::new();
    };
    // When `key` begins with a bare street affix word (`"rue ..."`, `"st ..."`, `"via ..."`),
    // anchor `±2..4` prefix checks past the space into the distinctive second word so dense
    // prefix blocks never fan out across unrelated `"rue a..z"` / `"st a..z"` entries, while
    // keeping `±1` on `first_ch` so typos in short leading words still cross 1 block boundary.
    let short_sp = chars.iter().position(|&c| c == ' ').filter(|&sp| {
        if sp == 0 || sp > 4 {
            return false;
        }
        let first_word: String = chars[..sp].iter().collect();
        is_bare_street_affix(&first_word)
    });
    let (p2_len, p3_len) = match short_sp {
        Some(sp) => (sp + 2, sp + 3),
        None => (2, 3),
    };
    let prefix2: Option<String> = (chars.len() >= p2_len).then(|| chars[..p2_len].iter().collect());
    let prefix3: Option<String> = (chars.len() >= p3_len).then(|| chars[..p3_len].iter().collect());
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
        for step in [3usize, 4] {
            if cur >= step && fences[cur - step].first_key.starts_with(p3) {
                out.push(&fences[cur - step]);
            }
            if cur + step < fences.len() && fences[cur + step].first_key.starts_with(p3) {
                out.push(&fences[cur + step]);
            }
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
    let q_is_cjk = texspace_text::contains_cjk(q_head);
    let max_dist: usize = if q_is_cjk {
        1
    } else if q_head_len >= 8 {
        2
    } else {
        1
    };
    let q_first = q_head.chars().next()?;
    let is_cjk_semantic_mod = |c: char| {
        c.is_ascii_digit()
            || matches!(
                c,
                '一' | '二' | '三' | '四' | '五' | '六' | '七' | '八' | '九' | '十'
                    | '東' | '东' | '西' | '南' | '北' | '上' | '下' | '前' | '後' | '后'
                    | '左' | '右' | '內' | '内' | '外' | '新' | '舊' | '旧' | '大' | '小'
                    | '中' | '段' | '巷' | '弄' | '號' | '号' | '街' | '路' | '道'
            )
    };
    let q_cjk_mods: Vec<char> = if q_is_cjk {
        q_head.chars().filter(|&c| is_cjk_semantic_mod(c)).collect()
    } else {
        Vec::new()
    };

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
        if q_is_cjk {
            let c_mods: Vec<char> = c_head.chars().filter(|&c| is_cjk_semantic_mod(c)).collect();
            if c_mods != q_cjk_mods {
                continue;
            }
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

/// Shared weighted fuzzy scan across a key's primary sorted `ATTR` block and alphabetical neighbors.
pub(super) fn fuzzy_lookup_in_attr_blocks<T: Clone, K, W>(
    fences: &[StrFence],
    bmap: &HashMap<u64, Arc<Vec<T>>>,
    key: &str,
    get_key: K,
    get_weight: W,
) -> Option<(T, usize, f64, u64)>
where
    K: Fn(&T) -> &str,
    W: Fn(&T) -> u64,
{
    if !is_fuzzy_eligible(key) {
        return None;
    }
    let mut blocks_to_scan: Vec<BlockRef> = Vec::with_capacity(3);
    if let Some(f) = find_str_fence(fences, key) {
        blocks_to_scan.push(f.block);
    }
    for nf in find_neighbor_str_fences(fences, key) {
        if !blocks_to_scan.contains(&nf.block) {
            blocks_to_scan.push(nf.block);
        }
    }
    let mut best: Option<(T, usize, f64, u64)> = None;
    for bref in blocks_to_scan {
        let Some(rows) = bmap.get(&bref.offset) else {
            continue;
        };
        if let Some((idx, dist, score, w)) =
            fuzzy_find_in_sorted_rows_weighted(rows, key, &get_key, &get_weight)
        {
            let better = match &best {
                None => true,
                Some((_, bdist, bscore, bw)) => {
                    dist < *bdist || (dist == *bdist && (w > *bw || (w == *bw && score > *bscore)))
                }
            };
            if better {
                best = Some((rows[idx].clone(), dist, score, w));
            }
        }
    }
    best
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
        let v3 = early_transposition_variants("asn francisco");
        assert!(v3.contains(&"san francisco".to_string()));
        let v4 = early_transposition_variants("enw york");
        assert!(v4.contains(&"new york".to_string()));
        assert!(early_transposition_variants("oak st").is_empty());
    }

    #[test]
    fn damerau_ascii_fast_path_matches_unicode_and_boundary_lengths() {
        // Empty and trivial boundaries
        assert_eq!(damerau_levenshtein_bounded("", "", 0), Some(0));
        assert_eq!(damerau_levenshtein_bounded("", "a", 0), None);
        assert_eq!(damerau_levenshtein_bounded("", "ab", 2), Some(2));
        assert_eq!(damerau_levenshtein_bounded("ab", "", 1), None);

        // Exact 64-byte ASCII stack boundary vs 65-byte heap fallback
        let s64 = "a".repeat(64);
        let mut s64_swap = "a".repeat(62);
        s64_swap.push_str("bc");
        let mut s64_trans = "a".repeat(62);
        s64_trans.push_str("cb");
        assert_eq!(damerau_levenshtein_bounded(&s64, &s64, 0), Some(0));
        assert_eq!(damerau_levenshtein_bounded(&s64_swap, &s64_trans, 1), Some(1));
        assert_eq!(damerau_levenshtein_bounded(&s64_swap, &s64, 1), None);
        assert_eq!(damerau_levenshtein_bounded(&s64_swap, &s64, 2), Some(2));

        let s65_a = format!("{}xy", "z".repeat(63));
        let s65_b = format!("{}yx", "z".repeat(63));
        assert_eq!(damerau_levenshtein_bounded(&s65_a, &s65_b, 1), Some(1));
        assert_eq!(damerau_levenshtein_bounded(&s65_a, &s65_b, 0), None);

        // Non-ASCII / Unicode path (Cyrillic, CJK, accented)
        assert_eq!(damerau_levenshtein_bounded("münchen", "münhcen", 1), Some(1));
        assert_eq!(damerau_levenshtein_bounded("東京都", "東京府", 1), Some(1));
        assert_eq!(damerau_levenshtein_bounded("москва", "мсоква", 1), Some(1));
        assert_eq!(damerau_levenshtein_bounded("東京都", "大阪市", 2), None);
    }

    #[test]
    fn prefix_street_affixes_skip_transpositions_and_scope_neighbor_fences() {
        // Leading street affixes (`rue`, `via`, `calle`) must not emit nonsense first-word swaps.
        assert!(early_transposition_variants("rue beauchemin").is_empty());
        assert!(early_transposition_variants("via roma").is_empty());
        assert!(early_transposition_variants("calle mayor").is_empty());
        // Legitimate leading-word typo still generates transposition probes.
        assert!(early_transposition_variants("asn francisco").contains(&"san francisco".to_string()));

        // Multi-word short prefix (`"rue "`) must anchor ±2..4 fences past the space into the
        // distinctive second word instead of pulling unrelated `"rue a..z"` blocks.
        let mk = |k: &str, off: u64| StrFence {
            first_key: k.to_string(),
            block: BlockRef { offset: off, comp_len: 10, raw_len: 10 },
        };
        let fences = vec![
            mk("rue addison", 1),
            mk("rue alfreda", 2),
            mk("rue angu sud", 3),
            mk("rue arthur leblanc", 4),
            mk("rue balsa st", 5),
            mk("rue beaudry arthur", 6),
            mk("rue bellevue nord", 7),
            mk("rue bibiane nantel", 8),
            mk("rue boissonnault", 9),
        ];
        let neighbors: Vec<&str> = find_neighbor_str_fences(&fences, "rue beauchemin")
            .into_iter()
            .map(|f| f.first_key.as_str())
            .collect();
        assert!(!neighbors.contains(&"rue addison"));
        assert!(!neighbors.contains(&"rue alfreda"));
        assert!(!neighbors.contains(&"rue bibiane nantel"));
        assert!(!neighbors.contains(&"rue boissonnault"));
        assert!(neighbors.contains(&"rue beaudry arthur"));
    }
}
