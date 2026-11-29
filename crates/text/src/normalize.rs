use deunicode::deunicode;
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

/// A contiguous token subsequence of a user query with a `u64` token-position bitmask.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subsequence {
    pub text: String,
    pub mask: u64,
    pub start: usize,
    pub len: usize,
}

/// Normalize any geographic text string into canonical lowercase ASCII tokens:
/// 1. NFKC Unicode normalization.
/// 2. Strip intra-word Hawaiian ʻokina (`ʻ`, `‘`, `’`, `'`, `ʼ`) so `Hawaiʻi` / `Kāneʻohe`
///    remain single tokens (`hawaii`, `kaneohe`) rather than splitting on punctuation.
/// 3. Fold diacritics (`āēīōū`, `éñü`, etc.) via `deunicode`.
/// 4. Split on non-alphanumeric delimiters and canonicalize common street/directional abbreviations.
pub fn normalize_attribute(input: &str) -> String {
    let tokens = tokenize(input);
    tokens.join(" ")
}

/// Tokenize and canonicalize a query or attribute string.
pub fn tokenize(input: &str) -> Vec<String> {
    // Step 1 & 2: NFKC + strip apostrophes/okina so Hawaiian words stay intact.
    let mut cleaned = String::with_capacity(input.len());
    for ch in input.nfkc() {
        match ch {
            '\'' | '\u{2018}' | '\u{2019}' | '\u{02BB}' | '\u{02BC}' | '`' => {}
            _ => cleaned.push(ch),
        }
    }

    // Step 3: ASCII folding (handles Hawaiian kahakō āēīōū, Spanish ñ/á, French accents, etc.)
    let ascii = deunicode(&cleaned);

    // Step 4: split on non-ASCII-alphanumeric, lowercase, canonicalize abbreviations.
    // Convert `#305` / `# 4B` unit markers into explicit `unit` tokens so sub-premise numbers
    // are ignored during house-number extraction rather than competing with the street number.
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = ascii.chars().collect();
    for (i, &ch) in chars.iter().enumerate() {
        if ch.is_ascii_alphanumeric() {
            cur.push(ch.to_ascii_lowercase());
        } else {
            if !cur.is_empty() {
                tokens.push(canonicalize_token(&cur).to_string());
                cur.clear();
            }
            if ch == '#' {
                let next_alnum = chars[i + 1..]
                    .iter()
                    .find(|c| !c.is_ascii_whitespace())
                    .is_some_and(|c| c.is_ascii_alphanumeric());
                if next_alnum
                    && !tokens
                        .last()
                        .is_some_and(|t| matches!(t.as_str(), "hwy" | "rt" | "route" | "sr" | "unit"))
                {
                    tokens.push("unit".to_string());
                }
            }
        }
    }
    if !cur.is_empty() {
        tokens.push(canonicalize_token(&cur).to_string());
    }
    tokens
}

/// Normalize a house number (`"15400"`, `"12-B"` -> `"12b"`).
pub fn normalize_housenumber(input: &str) -> String {
    input
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Canonicalize common US/Pelias street types, directionals, and geographic abbreviations.
/// Using a compact canonical form ensures `"Market Street"` and `"Market St"` map to the
/// exact same attribute key (`"market st"`), avoiding duplicate footprints.
pub fn canonicalize_token(tok: &str) -> &str {
    match tok {
        // Street suffixes
        "street" | "str" | "saint" => "st",
        "avenue" | "av" => "ave",
        "boulevard" | "boul" | "boulv" => "blvd",
        "drive" | "drv" => "dr",
        "road" => "rd",
        "lane" => "ln",
        "place" => "pl",
        "court" => "ct",
        "circle" | "circ" => "cir",
        "terrace" | "terr" => "ter",
        "parkway" | "pky" | "pkway" => "pkwy",
        "highway" | "hwy" | "hiway" => "hwy",
        "freeway" | "fwy" => "fwy",
        "expressway" | "expwy" => "expy",
        "trail" => "trl",
        "square" => "sq",
        "way" => "way",
        "alley" | "aly" => "aly",
        "plaza" | "plz" => "plz",
        "mount" | "mountain" => "mt",
        "fort" => "ft",
        // Spelled-out ordinals -> numeric ordinals (matches OSM/Overture street naming:
        // "First St" -> "1st st", "Tenth St" -> "10th st", "Twelfth St" -> "12th st").
        "first" => "1st",
        "second" => "2nd",
        "third" => "3rd",
        "fourth" => "4th",
        "fifth" => "5th",
        "sixth" => "6th",
        "seventh" => "7th",
        "eighth" => "8th",
        "ninth" => "9th",
        "tenth" => "10th",
        "eleventh" => "11th",
        "twelfth" => "12th",
        "thirteenth" => "13th",
        "fourteenth" => "14th",
        "fifteenth" => "15th",
        "sixteenth" => "16th",
        "seventeenth" => "17th",
        "eighteenth" => "18th",
        "nineteenth" => "19th",
        "twentieth" => "20th",
        // Directionals
        "north" => "n",
        "south" => "s",
        "east" => "e",
        "west" => "w",
        "northeast" => "ne",
        "northwest" => "nw",
        "southeast" => "se",
        "southwest" => "sw",
        // Highway prefixes
        "interstate" => "i",
        "route" => "rt",
        // State aliases
        "calif" => "ca",
        _ => tok,
    }
}

/// Bare street suffixes or directionals that should not be searched as standalone 1-token AMRs
/// (they still participate inside multi-token subsequences like `"market st"` or `"n highland ave"`).
pub fn is_bare_street_affix(tok: &str) -> bool {
    matches!(
        tok,
        "st" | "ave"
            | "blvd"
            | "dr"
            | "rd"
            | "ln"
            | "pl"
            | "ct"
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
            | "n"
            | "s"
            | "e"
            | "w"
            | "ne"
            | "nw"
            | "se"
            | "sw"
    )
}

/// If a normalized street name has a leading or trailing directional (`"n highland ave"`,
/// `"se 30th pl"`, `"market st n"`), return the directional-stripped alias (`"highland ave"`,
/// `"30th pl"`, `"market st"`) so users who omit directionals still match cleanly.
pub fn strip_directional_affix(norm: &str) -> Option<String> {
    let toks: Vec<&str> = norm.split_whitespace().collect();
    if toks.len() < 3 {
        return None;
    }
    let is_dir = |t: &str| matches!(t, "n" | "s" | "e" | "w" | "ne" | "nw" | "se" | "sw");
    let start = if is_dir(toks[0]) { 1 } else { 0 };
    let end = if is_dir(toks[toks.len() - 1]) {
        toks.len() - 1
    } else {
        toks.len()
    };
    if start == 0 && end == toks.len() {
        return None;
    }
    if end - start < 2 {
        return None;
    }
    Some(toks[start..end].join(" "))
}

/// Query-time fuzzy street-suffix canonicalizer: when a multi-token subsequence ends in a
/// misspelled street type (e.g. `"fell streat"`, `"palm drivve"`, `"koa avanue"`, `"hana higheay"`,
/// `"cisco cirsle"`), map the trailing token to its canonical USPS suffix (`"st"`, `"dr"`, `"ave"`,
/// `"hwy"`, `"cir"`, ...) so exact & fuzzy matching still hit the canonicalized index attribute.
pub fn fuzzy_canonicalize_suffix_subseq(subseq: &str) -> Option<String> {
    let (prefix, last) = subseq.rsplit_once(' ')?;
    // 1. Recover misspelled spelled-out ordinals before an already-canonical street suffix
    //    (e.g. `"seconnd st"` -> `"2nd st"`, `"twelth ave"` -> `"12th ave"`).
    if is_bare_street_affix(last) {
        let mut ptoks: Vec<String> = prefix.split_whitespace().map(|s| s.to_string()).collect();
        let mut changed = false;
        for t in &mut ptoks {
            if let Some(ord) = fuzzy_canonicalize_ordinal(t) {
                *t = ord.to_string();
                changed = true;
            }
        }
        if changed {
            return Some(format!("{} {last}", ptoks.join(" ")));
        }
        return None;
    }
    if last.len() < 5 || !last.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    // Guard against real English words that happen to be edit-distance 1 from a street suffix.
    if matches!(
        last,
        "driver"
            | "drivers"
            | "drove"
            | "drivel"
            | "streets"
            | "palace"
            | "places"
            | "count"
            | "counts"
            | "courts"
            | "circles"
            | "drives"
            | "avenues"
            | "highways"
            | "terraces"
    ) {
        return None;
    }
    const SUFFIX_FULLS: &[(&str, &str)] = &[
        ("street", "st"),
        ("avenue", "ave"),
        ("boulevard", "blvd"),
        ("highway", "hwy"),
        ("parkway", "pkwy"),
        ("freeway", "fwy"),
        ("expressway", "expy"),
        ("circle", "cir"),
        ("terrace", "ter"),
        ("drive", "dr"),
        ("court", "ct"),
        ("place", "pl"),
    ];
    for &(full, canon) in SUFFIX_FULLS {
        if last == full {
            return None; // already canonicalized at tokenize time
        }
        let max_dist = if full.len() >= 8 { 2 } else { 1 };
        if strsim::damerau_levenshtein(last, full) <= max_dist {
            return Some(format!("{prefix} {canon}"));
        }
    }
    None
}

/// Strip a trailing street-type suffix (`"w saginaw way"` -> `"w saginaw"`, `"dewoody st"` -> `"dewoody"`).
/// Used only inside focus-scoped local rescue when paired with a house number so global attributes stay clean.
pub fn strip_street_suffix(norm: &str) -> Option<String> {
    let (prefix, last) = norm.rsplit_once(' ')?;
    if matches!(
        last,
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
    ) && prefix.len() >= 3
    {
        Some(prefix.to_string())
    } else {
        None
    }
}

/// Recover single-edit typos on spelled-out English ordinals (`"seconnd"` -> `"2nd"`, `"twelth"` -> `"12th"`).
/// Restricts to >= 6-letter canonical ordinals so common 5-letter English nouns (`"tents"`, `"north"`,
/// `"forth"`, `"fists"`, `"shirt"`) are never corrupted into numeric ordinals.
pub fn fuzzy_canonicalize_ordinal(tok: &str) -> Option<&'static str> {
    if tok.len() < 5 || !tok.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    const ORDINALS: &[(&str, &str)] = &[
        ("second", "2nd"),
        ("fourth", "4th"),
        ("seventh", "7th"),
        ("eighth", "8th"),
        ("eleventh", "11th"),
        ("twelfth", "12th"),
        ("thirteenth", "13th"),
        ("fourteenth", "14th"),
        ("fifteenth", "15th"),
        ("sixteenth", "16th"),
        ("seventeenth", "17th"),
        ("eighteenth", "18th"),
        ("nineteenth", "19th"),
        ("twentieth", "20th"),
    ];
    for &(word, ord) in ORDINALS {
        if tok == word {
            return None;
        }
        if strsim::damerau_levenshtein(tok, word) == 1 {
            if matches!(tok, "forth" | "north" | "firth" | "secon") {
                return None;
            }
            return Some(ord);
        }
    }
    None
}

/// Extraneous / relational words that should not be searched as standalone 1-token AMRs
/// (though they may still appear inside multi-token names like `"Isle of Man"`).
pub fn is_stopword(tok: &str) -> bool {
    matches!(
        tok,
        "near"
            | "in"
            | "at"
            | "of"
            | "on"
            | "the"
            | "and"
            | "or"
            | "by"
            | "to"
            | "from"
            | "places"
            | "place"
            | "around"
            | "close"
            | "off"
            | "suite"
            | "ste"
            | "apt"
            | "unit"
            | "fl"
            | "floor"
            | "bldg"
            | "building"
            | "room"
            | "rm"
    )
}

/// Returns true if token looks purely numeric or house-number-like (`"4865"`, `"12b"`).
pub fn is_numeric_like(tok: &str) -> bool {
    !tok.is_empty() && tok.chars().all(|c| c.is_ascii_digit())
}

/// Whether a normalized query subsequence should undergo trigram fuzzy expansion.
/// Short tokens (<= 2 chars like `"ca"`, `"hi"`, `"sf"`) and pure numbers (ZIP codes like
/// `"94112"` or house numbers) must match **exact only** to avoid noisy false-positive AMRs.
pub fn is_eligible_for_fuzzy(norm: &str) -> bool {
    if norm.len() < 4 {
        return false;
    }
    if norm.chars().all(|c| c.is_ascii_digit() || c == ' ') {
        return false;
    }
    true
}

/// Filter out low-signal / junk OSM or GIS names that pollute TEXSPACE's global attribute space.
pub fn is_junk_attribute(norm: &str) -> bool {
    if norm.is_empty() || norm.len() > 80 {
        return true;
    }
    // Single characters are never useful standalone attributes.
    if norm.len() == 1 {
        return true;
    }
    matches!(
        norm,
        "unnamed"
            | "unknown"
            | "none"
            | "null"
            | "n a"
            | "private"
            | "private rd"
            | "private dr"
            | "private way"
            | "driveway"
            | "parking"
            | "parking lot"
            | "parking garage"
            | "service rd"
            | "alley"
            | "aly"
            | "access rd"
            | "fire rd"
            | "walkway"
            | "footpath"
            | "sidewalk"
            | "bike path"
            | "trail"
            | "trl"
            | "building"
            | "house"
            | "apartments"
            | "office"
            | "warehouse"
            | "shed"
            | "garage"
            | "pool"
            | "swimming pool"
            | "tennis court"
            | "basketball court"
            | "playground"
            | "restroom"
            | "restrooms"
            | "toilets"
            | "picnic area"
            | "bench"
            | "gate"
            | "entrance"
            | "exit"
            | "stairs"
            | "elevator"
            | "bridge"
            | "tunnel"
            | "pond"
            | "creek"
            | "stream"
            | "ditch"
            | "canal"
    )
}

/// Enumerate all contiguous query subsequences up to `max_span` tokens (capped at 64 tokens).
/// Skips standalone stopwords and deduplicates identical `(text, mask)` entries.
pub fn enumerate_subsequences(tokens: &[String], max_span: usize) -> Vec<Subsequence> {
    let n = tokens.len().min(64);
    let max_span = max_span.max(1);
    let mut out = Vec::new();

    for start in 0..n {
        let end_max = (start + max_span).min(n);
        for end in (start + 1)..=end_max {
            let slice = &tokens[start..end];
            // Skip single stopwords or bare street suffixes/directionals (e.g. standalone "ave" or "st").
            if slice.iter().all(|t| is_stopword(t))
                || (slice.len() == 1 && is_bare_street_affix(&slice[0]))
            {
                continue;
            }
            // Trim leading/trailing stopwords from multi-token subsequences to avoid redundant spans
            // like `"near market st"` when `"market st"` already exists.
            if slice.len() > 1 && (is_stopword(&slice[0]) || is_stopword(&slice[slice.len() - 1])) {
                continue;
            }
            let text = slice.join(" ");
            if text.len() < 2 {
                continue;
            }
            let mut mask = 0u64;
            for pos in start..end {
                mask |= 1u64 << pos;
            }
            out.push(Subsequence {
                text,
                mask,
                start,
                len: end - start,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hawaiian_okina_and_kahako_normalize_cleanly() {
        assert_eq!(normalize_attribute("Hawaiʻi"), "hawaii");
        assert_eq!(normalize_attribute("Hawai‘i"), "hawaii");
        assert_eq!(normalize_attribute("Kāneʻohe, Hawaiʻi"), "kaneohe hawaii");
        assert_eq!(normalize_attribute("Oʻahu"), "oahu");
        assert_eq!(normalize_attribute("Haleakalā"), "haleakala");
        assert_eq!(normalize_attribute("Lānaʻi"), "lanai");
    }

    #[test]
    fn street_and_directional_abbreviations_match() {
        assert_eq!(normalize_attribute("Market Street"), normalize_attribute("Market St."));
        assert_eq!(normalize_attribute("SE 30th Place"), normalize_attribute("Southeast 30th Pl"));
        assert_eq!(normalize_attribute("Interstate 280"), normalize_attribute("I-280"));
        assert_eq!(normalize_attribute("Kamehameha Highway"), normalize_attribute("Kamehameha Hwy"));
        assert_eq!(normalize_attribute("University Avenue"), "university ave");
        assert_eq!(
            strip_directional_affix("n highland ave").as_deref(),
            Some("highland ave")
        );
        assert_eq!(strip_directional_affix("market st"), None);
    }

    #[test]
    fn subsequence_enumeration_skips_stopwords_and_builds_bitmasks() {
        let toks = tokenize("places near Market St and Castro St San Francisco");
        let subs = enumerate_subsequences(&toks, 4);
        assert!(subs.iter().any(|s| s.text == "market st"));
        assert!(subs.iter().any(|s| s.text == "castro st"));
        assert!(subs.iter().any(|s| s.text == "san francisco"));
        assert!(!subs.iter().any(|s| s.text == "places"));
        assert!(!subs.iter().any(|s| s.text == "st"));
        assert!(!subs.iter().any(|s| s.text == "near market st"));

        let m = subs.iter().find(|s| s.text == "market st").unwrap();
        let c = subs.iter().find(|s| s.text == "castro st").unwrap();
        assert_eq!(m.mask & c.mask, 0);
    }

    #[test]
    fn fuzzy_eligibility_guards_short_and_numeric_tokens() {
        assert!(!is_eligible_for_fuzzy("ca"));
        assert!(!is_eligible_for_fuzzy("hi"));
        assert!(!is_eligible_for_fuzzy("94112"));
        assert!(!is_eligible_for_fuzzy("4865"));
        assert!(is_eligible_for_fuzzy("markett st"));
        assert!(is_eligible_for_fuzzy("san fransisco"));
    }

    #[test]
    fn fuzzy_street_suffix_recovers_typos_without_corrupting_words() {
        assert_eq!(
            fuzzy_canonicalize_suffix_subseq("fell streat").as_deref(),
            Some("fell st")
        );
        assert_eq!(
            fuzzy_canonicalize_suffix_subseq("palm drivve").as_deref(),
            Some("palm dr")
        );
        assert_eq!(
            fuzzy_canonicalize_suffix_subseq("koa avanue").as_deref(),
            Some("koa ave")
        );
        assert_eq!(
            fuzzy_canonicalize_suffix_subseq("hana higheay").as_deref(),
            Some("hana hwy")
        );
        assert_eq!(
            fuzzy_canonicalize_suffix_subseq("cisco cirsle").as_deref(),
            Some("cisco cir")
        );
        // Must NOT corrupt real English words
        assert_eq!(fuzzy_canonicalize_suffix_subseq("iolani palace"), None);
        assert_eq!(fuzzy_canonicalize_suffix_subseq("taxi driver"), None);
        assert_eq!(fuzzy_canonicalize_suffix_subseq("two streets"), None);
    }

    #[test]
    fn strip_suffix_and_fuzzy_ordinal_recovery() {
        assert_eq!(strip_street_suffix("w saginaw way").as_deref(), Some("w saginaw"));
        assert_eq!(strip_street_suffix("dewoody st").as_deref(), Some("dewoody"));
        assert_eq!(strip_street_suffix("san francisco"), None);

        assert_eq!(fuzzy_canonicalize_ordinal("seconnd"), Some("2nd"));
        assert_eq!(fuzzy_canonicalize_ordinal("twelth"), Some("12th"));
        assert_eq!(fuzzy_canonicalize_ordinal("north"), None);
        assert_eq!(fuzzy_canonicalize_ordinal("forth"), None);
        assert_eq!(
            fuzzy_canonicalize_suffix_subseq("seconnd st").as_deref(),
            Some("2nd st")
        );
        assert_eq!(
            fuzzy_canonicalize_suffix_subseq("e tenth st"),
            None
        );
    }
}
