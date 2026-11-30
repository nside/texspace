use std::collections::HashMap;
use std::io::Cursor;

use roaring::RoaringBitmap;
use strsim::normalized_damerau_levenshtein;

/// Extract sorted, deduplicated 3-byte ASCII trigrams packed into `u32` keys.
/// Pads with a single leading & trailing space so prefix/suffix typos still share boundary grams.
pub fn extract_trigrams(norm: &str) -> Vec<u32> {
    if norm.is_empty() {
        return Vec::new();
    }
    let bytes = norm.as_bytes();
    let mut padded = Vec::with_capacity(bytes.len() + 2);
    padded.push(b' ');
    padded.extend_from_slice(bytes);
    padded.push(b' ');

    if padded.len() < 3 {
        return Vec::new();
    }
    let mut grams = Vec::with_capacity(padded.len() - 2);
    for w in padded.windows(3) {
        let g = ((w[0] as u32) << 16) | ((w[1] as u32) << 8) | (w[2] as u32);
        grams.push(g);
    }
    grams.sort_unstable();
    grams.dedup();
    grams
}

/// Score textual similarity between a normalized query subsequence and a normalized attribute.
/// Returns a score in `[0.0, 1.0]` where `1.0` is an exact match.
pub fn score_fuzzy_similarity(query_norm: &str, cand_norm: &str) -> f64 {
    if query_norm == cand_norm {
        return 1.0;
    }
    let q_len = query_norm.len();
    let c_len = cand_norm.len();
    if q_len == 0 || c_len == 0 {
        return 0.0;
    }
    // Reject wildly mismatched lengths immediately.
    let min_l = q_len.min(c_len) as f64;
    let max_l = q_len.max(c_len) as f64;
    if min_l / max_l < 0.60 {
        return 0.0;
    }

    // Numeric digit lock: never fuzzy-match two strings with different numeric identifiers
    // (e.g. `"31st st"` must NEVER fuzzy-match `"41st st"`, `"hwy 101"` != `"hwy 108"`).
    let q_has_digit = query_norm.bytes().any(|b| b.is_ascii_digit());
    let c_has_digit = cand_norm.bytes().any(|b| b.is_ascii_digit());
    if q_has_digit || c_has_digit {
        let mut q_digits = query_norm.bytes().filter(|b| b.is_ascii_digit());
        let mut c_digits = cand_norm.bytes().filter(|b| b.is_ascii_digit());
        if !q_digits.by_ref().eq(c_digits.by_ref()) {
            return 0.0;
        }
    }

    // CJK ideograph lock: individual CJK characters carry full lexical meaning, so dropping
    // one character from a 2-character name alongside shared digits (e.g. `"台北 101"` vs `"北 101"`)
    // must never pass as a fuzzy match.
    if crate::contains_cjk(query_norm) || crate::contains_cjk(cand_norm) {
        let q_cjk: String = query_norm.chars().filter(|&c| crate::is_cjk_char(c)).collect();
        let c_cjk: String = cand_norm.chars().filter(|&c| crate::is_cjk_char(c)).collect();
        if q_cjk != c_cjk {
            let max_cjk = q_cjk.chars().count().max(c_cjk.chars().count());
            if max_cjk <= 2 || normalized_damerau_levenshtein(&q_cjk, &c_cjk) < 0.70 {
                return 0.0;
            }
        }
    }

    let dl = normalized_damerau_levenshtein(query_norm, cand_norm);

    // Also compare space-stripped forms so `"indira nagar"` vs `"indiranagar"` or
    // `"san francisco"` vs `"sanfrancisco"` score high.
    let q_nospace: String = query_norm.chars().filter(|&c| c != ' ').collect();
    let c_nospace: String = cand_norm.chars().filter(|&c| c != ' ').collect();
    let dl_nospace = if q_nospace == c_nospace {
        0.97
    } else {
        normalized_damerau_levenshtein(&q_nospace, &c_nospace) * 0.96
    };

    // Multi-word residual-token verification: when two multi-token phrases share common
    // suffixes or qualifiers (e.g. `"perivale underground station"` vs `"colindale underground station"`,
    // `"old st underground station"` vs `"bond st underground station"`, `"w broadway"` vs `"e broadway"`),
    // strip 1-to-1 exact token matches and verify that the differing residual tokens themselves
    // are genuinely similar (a real typo like `"fransisco"` vs `"francisco"` or `"brige"` vs `"bridge"`,
    // NEVER a completely different proper noun like `"perivale"` vs `"colindale"` or `"old"` vs `"bond"`).
    if q_nospace != c_nospace && query_norm.contains(' ') && cand_norm.contains(' ') {
        let q_toks: Vec<&str> = query_norm.split_whitespace().collect();
        let c_toks: Vec<&str> = cand_norm.split_whitespace().collect();
        let mut c_used = vec![false; c_toks.len()];
        let mut q_rem: Vec<&str> = Vec::new();
        for &qt in &q_toks {
            if let Some(pos) = c_toks
                .iter()
                .enumerate()
                .position(|(i, &ct)| !c_used[i] && ct == qt)
            {
                c_used[pos] = true;
            } else {
                q_rem.push(qt);
            }
        }
        let c_rem: Vec<&str> = c_toks
            .iter()
            .enumerate()
            .filter_map(|(i, &ct)| (!c_used[i]).then_some(ct))
            .collect();

        let shared_cnt = q_toks.len() - q_rem.len();
        if shared_cnt > 0 {
            if !q_rem.is_empty() && !c_rem.is_empty() {
                let qr = q_rem.join(" ");
                let cr = c_rem.join(" ");
                let qr_ns: String = qr.chars().filter(|&c| c != ' ').collect();
                let cr_ns: String = cr.chars().filter(|&c| c != ' ').collect();
                let rem_sim = normalized_damerau_levenshtein(&qr, &cr)
                    .max(normalized_damerau_levenshtein(&qr_ns, &cr_ns));
                let max_rem_chars = qr_ns.chars().count().max(cr_ns.chars().count());
                let min_req = if max_rem_chars <= 3 { 0.75 } else { 0.72 };
                if rem_sim < min_req {
                    return 0.0;
                }
            } else if !q_rem.is_empty() && c_rem.is_empty() {
                // Candidate is a strict subset that dropped a query token; allow dropping a single
                // short connector/affix or trailing word, but reject dropping the leading distinctive
                // proper noun (e.g. `"perivale underground station"` -> `"underground station"`).
                if q_rem[0] == q_toks[0] && q_rem[0].chars().count() >= 3 {
                    return 0.0;
                }
            }
        }
    }

    dl.max(dl_nospace)
}

/// Offline builder for the trigram -> RoaringBitmap posting table stored in SQLite.
#[derive(Default)]
pub struct TrigramIndexBuilder {
    postings: HashMap<u32, RoaringBitmap>,
}

impl TrigramIndexBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, attr_id: u32, norm: &str) {
        if !crate::is_eligible_for_fuzzy(norm) {
            return;
        }
        for gram in extract_trigrams(norm) {
            self.postings.entry(gram).or_default().insert(attr_id);
        }
    }

    pub fn into_sorted_entries(self) -> Vec<(u32, RoaringBitmap)> {
        let mut entries: Vec<(u32, RoaringBitmap)> = self.postings.into_iter().collect();
        entries.sort_unstable_by_key(|(g, _)| *g);
        entries
    }
}

pub fn encode_roaring(bm: &RoaringBitmap) -> Vec<u8> {
    let mut buf = Vec::with_capacity(bm.serialized_size());
    bm.serialize_into(&mut buf).expect("roaring serialize into Vec cannot fail");
    buf
}

pub fn decode_roaring(bytes: &[u8]) -> Result<RoaringBitmap, std::io::Error> {
    RoaringBitmap::deserialize_from(Cursor::new(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::normalize_attribute;

    #[test]
    fn trigram_roaring_roundtrip() {
        let mut builder = TrigramIndexBuilder::new();
        builder.insert(1, "san francisco");
        builder.insert(2, "san jose");
        builder.insert(3, "honolulu");
        let entries = builder.into_sorted_entries();
        assert!(!entries.is_empty());

        for (_, bm) in &entries {
            let bytes = encode_roaring(bm);
            let decoded = decode_roaring(&bytes).unwrap();
            assert_eq!(*bm, decoded);
        }
    }

    #[test]
    fn fuzzy_similarity_catches_real_typos_and_merges() {
        assert!(score_fuzzy_similarity("san fransisco", "san francisco") > 0.85);
        assert!(score_fuzzy_similarity("markett st", "market st") > 0.85);
        assert!(score_fuzzy_similarity("perl harbor", "pearl harbor") > 0.85);
        assert!(score_fuzzy_similarity("honolul", "honolulu") > 0.85);
        assert!(score_fuzzy_similarity("golden gate brige", "golden gate bridge") > 0.90);
        assert!(score_fuzzy_similarity("sanfrancisco", "san francisco") > 0.95);
        assert_eq!(score_fuzzy_similarity(&normalize_attribute("Kāneʻohe"), "kaneohe"), 1.0);
        assert!(score_fuzzy_similarity("honolulu", "sacramento") < 0.5);
        // CJK ideograph lock prevents short CJK names + digits from dropping characters.
        assert_eq!(score_fuzzy_similarity("台北 101", "北 101"), 0.0);
        assert_eq!(score_fuzzy_similarity("東京", "京都"), 0.0);
    }

    #[test]
    fn residual_token_guard_prevents_generic_suffix_hijacking() {
        // Distinct leading proper nouns sharing a long generic suffix must NOT match fuzzily.
        assert_eq!(
            score_fuzzy_similarity("perivale underground station", "colindale underground station"),
            0.0
        );
        assert_eq!(
            score_fuzzy_similarity("old st underground station", "bond st underground station"),
            0.0
        );
        assert_eq!(score_fuzzy_similarity("w broadway", "e broadway"), 0.0);
        assert_eq!(score_fuzzy_similarity("w 14th st", "e 14th st"), 0.0);
        // Dropping the leading distinctive proper noun to match a generic suffix must be rejected.
        assert_eq!(
            score_fuzzy_similarity("chalk farm underground station", "underground station"),
            0.0
        );
        // Real multi-word typos in the residual token still pass cleanly.
        assert!(
            score_fuzzy_similarity("perivale undergound station", "perivale underground station")
                > 0.85
        );
        assert!(
            score_fuzzy_similarity("colindal underground station", "colindale underground station")
                > 0.85
        );
    }
}
