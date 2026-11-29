/// Pure-Rust Double Metaphone phonetic encoder (zero external dependencies) tuned for
/// US/English, Spanish (`ll` -> `l`/`j`, `j` -> `j`/`h`), German (`sch`/`w`/`v`), and
/// Hawaiian place/street names (e.g. `Filmore` <-> `Fillmore`, `Shwartz` <-> `Schwartz`,
/// `La Joya` <-> `La Jolla`, `Catherine` <-> `Katherine`, `Stephen` <-> `Steven`).
pub fn double_metaphone(input: &str) -> (String, String) {
    let chars: Vec<char> = input
        .chars()
        .filter(|c| c.is_ascii_alphabetic())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if chars.is_empty() {
        return (String::new(), String::new());
    }

    let len = chars.len();
    let at = |idx: usize| -> char { chars.get(idx).copied().unwrap_or('\0') };
    let is_vowel = |c: char| matches!(c, 'A' | 'E' | 'I' | 'O' | 'U' | 'Y');
    let starts_with_any = |pos: usize, pats: &[&str]| -> bool {
        pats.iter().any(|p| {
            let pb = p.as_bytes();
            pos + pb.len() <= len
                && pb
                    .iter()
                    .enumerate()
                    .all(|(k, &b)| chars[pos + k] == b as char)
        })
    };

    let mut pri = String::with_capacity(8);
    let mut alt = String::with_capacity(8);
    let push_both = |p: &mut String, a: &mut String, s: &str| {
        p.push_str(s);
        a.push_str(s);
    };
    let push_diff = |p: &mut String, a: &mut String, ps: &str, as_: &str| {
        p.push_str(ps);
        a.push_str(as_);
    };

    let mut i = 0usize;
    // Skip silent initial prefixes (`KN`, `GN`, `PN`, `WR`, `PS`, `AE`).
    if starts_with_any(0, &["GN", "KN", "PN", "WR", "PS"]) {
        i = 1;
    }
    // Initial `X` sounds like `S` (`Xavier`, `Xenia`).
    if at(0) == 'X' {
        push_both(&mut pri, &mut alt, "S");
        i = 1;
    }

    while i < len && (pri.len() < 6 || alt.len() < 6) {
        let ch = at(i);
        match ch {
            'A' | 'E' | 'I' | 'O' | 'U' => {
                if i == 0 {
                    push_both(&mut pri, &mut alt, "A");
                }
                i += 1;
            }
            'Y' => {
                if i == 0 {
                    push_diff(&mut pri, &mut alt, "A", "J");
                } else if is_vowel(at(i + 1)) {
                    // Medial `Y` before vowel (`La Joya` <-> `La Jolla`, `Playa`, `Maya`)
                    push_both(&mut pri, &mut alt, "J");
                }
                i += 1;
            }
            'B' => {
                push_both(&mut pri, &mut alt, "P");
                i += if at(i + 1) == 'B' { 2 } else { 1 };
            }
            'C' => {
                if starts_with_any(i, &["CH"]) {
                    push_diff(&mut pri, &mut alt, "X", "K");
                    i += 2;
                } else if starts_with_any(i, &["CK", "CG", "CQ"]) {
                    push_both(&mut pri, &mut alt, "K");
                    i += 2;
                } else if starts_with_any(i, &["CI", "CE", "CY"]) {
                    push_diff(&mut pri, &mut alt, "S", "X");
                    i += 2;
                } else {
                    push_both(&mut pri, &mut alt, "K");
                    i += if at(i + 1) == 'C' { 2 } else { 1 };
                }
            }
            'D' => {
                if starts_with_any(i, &["DG"]) && matches!(at(i + 2), 'E' | 'I' | 'Y') {
                    push_both(&mut pri, &mut alt, "J");
                    i += 3;
                } else {
                    push_both(&mut pri, &mut alt, "T");
                    i += if matches!(at(i + 1), 'D' | 'T') { 2 } else { 1 };
                }
            }
            'F' => {
                push_both(&mut pri, &mut alt, "F");
                i += if at(i + 1) == 'F' { 2 } else { 1 };
            }
            'G' => {
                if at(i + 1) == 'H' {
                    if i > 0 && !is_vowel(at(i - 1)) {
                        push_both(&mut pri, &mut alt, "K");
                    } else if i == 0 {
                        push_both(&mut pri, &mut alt, if at(i + 2) == 'I' { "J" } else { "K" });
                    }
                    // Otherwise silent `GH` (`high`, `bright`, `wright`)
                    i += 2;
                } else if at(i + 1) == 'N' {
                    if i == 1 && is_vowel(at(0)) {
                        push_diff(&mut pri, &mut alt, "KN", "N");
                    } else {
                        push_diff(&mut pri, &mut alt, "N", "KN");
                    }
                    i += 2;
                } else if matches!(at(i + 1), 'E' | 'I' | 'Y') {
                    push_diff(&mut pri, &mut alt, "J", "K");
                    i += 1;
                } else {
                    push_both(&mut pri, &mut alt, "K");
                    i += if at(i + 1) == 'G' { 2 } else { 1 };
                }
            }
            'H' => {
                // Keep H only if initial or between vowels (`hilo`, `kahului`, `lahaina`).
                if (i == 0 || is_vowel(at(i - 1))) && is_vowel(at(i + 1)) {
                    push_both(&mut pri, &mut alt, "H");
                    i += 2;
                } else {
                    i += 1;
                }
            }
            'J' => {
                // Handle both English `J` and Spanish `J` (`La Jolla`, `San Jose`, `San Joaquin`).
                push_diff(&mut pri, &mut alt, "J", "H");
                i += if at(i + 1) == 'J' { 2 } else { 1 };
            }
            'K' => {
                push_both(&mut pri, &mut alt, "K");
                i += if at(i + 1) == 'K' { 2 } else { 1 };
            }
            'L' => {
                if at(i + 1) == 'L' {
                    // Spanish `LL` (`La Jolla` <-> `La Joya`, `Vallejo` <-> `Vayejo`)
                    push_diff(&mut pri, &mut alt, "L", "J");
                    i += 2;
                } else {
                    push_both(&mut pri, &mut alt, "L");
                    i += 1;
                }
            }
            'M' => {
                push_both(&mut pri, &mut alt, "M");
                i += if at(i + 1) == 'M' { 2 } else { 1 };
            }
            'N' => {
                push_both(&mut pri, &mut alt, "N");
                i += if at(i + 1) == 'N' { 2 } else { 1 };
            }
            'P' => {
                if at(i + 1) == 'H' {
                    push_both(&mut pri, &mut alt, "F");
                    i += 2;
                } else {
                    push_both(&mut pri, &mut alt, "P");
                    i += if matches!(at(i + 1), 'P' | 'B') { 2 } else { 1 };
                }
            }
            'Q' => {
                push_both(&mut pri, &mut alt, "K");
                i += if at(i + 1) == 'Q' { 2 } else { 1 };
            }
            'R' => {
                push_both(&mut pri, &mut alt, "R");
                i += if at(i + 1) == 'R' { 2 } else { 1 };
            }
            'S' => {
                if starts_with_any(i, &["SCH"]) {
                    // German/English `SCH` (`Schwartz` <-> `Shwartz` <-> `Swartz`)
                    push_diff(&mut pri, &mut alt, "X", "S");
                    i += 3;
                } else if starts_with_any(i, &["SH"]) {
                    push_diff(&mut pri, &mut alt, "X", "S");
                    i += 2;
                } else if starts_with_any(i, &["SIO", "SIA"]) {
                    push_diff(&mut pri, &mut alt, "S", "X");
                    i += 3;
                } else if starts_with_any(i, &["SC"]) {
                    if matches!(at(i + 2), 'E' | 'I' | 'Y') {
                        push_both(&mut pri, &mut alt, "S");
                    } else {
                        push_both(&mut pri, &mut alt, "SK");
                    }
                    i += 3;
                } else {
                    push_both(&mut pri, &mut alt, "S");
                    i += if matches!(at(i + 1), 'S' | 'Z') { 2 } else { 1 };
                }
            }
            'T' => {
                if starts_with_any(i, &["TION", "TIA", "TCH"]) {
                    push_both(&mut pri, &mut alt, "X");
                    i += 3;
                } else if starts_with_any(i, &["TH"]) {
                    push_diff(&mut pri, &mut alt, "0", "T");
                    i += 2;
                } else if at(i + 1) == 'Z' {
                    // German `TZ` (`Schwartz` <-> `Shwarz`)
                    push_both(&mut pri, &mut alt, "S");
                    i += 2;
                } else {
                    push_both(&mut pri, &mut alt, "T");
                    i += if matches!(at(i + 1), 'T' | 'D') { 2 } else { 1 };
                }
            }
            'V' => {
                push_both(&mut pri, &mut alt, "F");
                i += if at(i + 1) == 'V' { 2 } else { 1 };
            }
            'W' => {
                if at(i + 1) == 'H' {
                    push_both(&mut pri, &mut alt, "W");
                    i += 2;
                } else if i == 0 && is_vowel(at(i + 1)) {
                    push_diff(&mut pri, &mut alt, "W", "F");
                    i += 1;
                } else if is_vowel(at(i + 1)) {
                    // Medial `W` before vowel (`Schwartz`, `Hawaii`)
                    push_diff(&mut pri, &mut alt, "W", "F");
                    i += 1;
                } else {
                    i += 1;
                }
            }
            'X' => {
                push_both(&mut pri, &mut alt, "KS");
                i += if at(i + 1) == 'X' { 2 } else { 1 };
            }
            'Z' => {
                push_both(&mut pri, &mut alt, "S");
                i += if at(i + 1) == 'Z' { 2 } else { 1 };
            }
            _ => {
                i += 1;
            }
        }
    }

    pri.truncate(6);
    alt.truncate(6);
    (pri, alt)
}

/// Returns true if two single words share a non-trivial Double Metaphone key (len >= 2).
pub fn phonetic_match(a: &str, b: &str) -> bool {
    let (pa, aa) = double_metaphone(a);
    let (pb, ab) = double_metaphone(b);
    if pa.len() < 2 || pb.len() < 2 {
        return false;
    }
    pa == pb || pa == ab || aa == pb || aa == ab
}

/// Returns true if two multi-token place/street stems match token-for-token phonetically.
pub fn phrase_phonetic_match(a: &str, b: &str) -> bool {
    let ta: Vec<&str> = a
        .split_whitespace()
        .filter(|t| t.bytes().any(|c| c.is_ascii_alphabetic()))
        .collect();
    let tb: Vec<&str> = b
        .split_whitespace()
        .filter(|t| t.bytes().any(|c| c.is_ascii_alphabetic()))
        .collect();
    if ta.is_empty() || ta.len() != tb.len() {
        return false;
    }
    // Require exact match on very short tokens (<= 2 chars like `"la"`, `"el"`, `"de"`) and
    // phonetic equality on every longer content token.
    ta.iter().zip(tb.iter()).all(|(&x, &y)| {
        if x == y {
            true
        } else if x.len() >= 3 && y.len() >= 3 {
            phonetic_match(x, y)
        } else {
            false
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn double_metaphone_matches_common_english_spanish_german_phonetics() {
        assert!(phonetic_match("filmore", "fillmore"));
        assert!(phonetic_match("philmore", "fillmore"));
        assert!(phonetic_match("shwartz", "schwartz"));
        assert!(phonetic_match("shwarz", "schwartz"));
        assert!(phonetic_match("catherine", "katherine"));
        assert!(phonetic_match("stephen", "steven"));
        assert!(phrase_phonetic_match("la joya", "la jolla"));
        assert!(phrase_phonetic_match("san hose", "san jose"));
        // Must NOT false-positive on unrelated or gibberish tokens
        assert!(!phonetic_match("zylophonix", "mission"));
        assert!(!phonetic_match("market", "castro"));
        assert!(!phrase_phonetic_match("fake", "lake"));
    }
}
