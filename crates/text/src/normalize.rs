use crate::translit::to_ascii;
use serde::{Deserialize, Serialize};
#[cfg(not(target_arch = "wasm32"))]
use unicode_normalization::UnicodeNormalization;

#[cfg(not(target_arch = "wasm32"))]
fn nfkc_chars(input: &str) -> Vec<char> {
    if input.is_ascii() {
        return input.chars().collect();
    }
    input.nfkc().collect()
}

/// Compact pure-Rust NFKC compatibility fold for `wasm32` targets (saves ~210 KiB of static
/// Unicode tables in browser/edge WASM while preserving 100% parity on fullwidth ASCII,
/// Latin ligatures, superscripts, spaces, and decomposed combining diacritics).
#[cfg(target_arch = "wasm32")]
fn nfkc_chars(input: &str) -> Vec<char> {
    let mut out = Vec::with_capacity(input.len());
    for ch in input.chars() {
        let u = ch as u32;
        if (0xFF01..=0xFF5E).contains(&u) {
            if let Some(c) = char::from_u32(u - 0xFEE0) {
                out.push(c);
            }
        } else if u == 0x3000 || u == 0x00A0 || (0x2000..=0x200A).contains(&u) || u == 0x202F || u == 0x205F {
            out.push(' ');
        } else if matches!(
            u,
            0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F
        ) {
            // Combining diacritical marks fold away identically to NFKC + `to_ascii`.
        } else {
            match ch {
                '\u{FB00}' => out.extend(['f', 'f']),
                '\u{FB01}' => out.extend(['f', 'i']),
                '\u{FB02}' => out.extend(['f', 'l']),
                '\u{FB03}' => out.extend(['f', 'f', 'i']),
                '\u{FB04}' => out.extend(['f', 'f', 'l']),
                '\u{00B9}' => out.push('1'),
                '\u{00B2}' => out.push('2'),
                '\u{00B3}' => out.push('3'),
                '\u{00AA}' => out.push('a'),
                '\u{00BA}' => out.push('o'),
                _ => out.push(ch),
            }
        }
    }
    out
}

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

/// Returns true if `ch` is a CJK Unified Ideograph, Hiragana, Katakana, or Hangul syllable.
#[inline]
pub fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3040..=0x309F // Hiragana
            | 0x30A0..=0x30FF // Katakana
            | 0x3400..=0x4DBF // CJK Ext A
            | 0x4E00..=0x9FFF // CJK Unified
            | 0xAC00..=0xD7AF // Hangul Syllables
            | 0xF900..=0xFAFF // CJK Compatibility
    )
}

/// Returns true if `input` contains any CJK / Japanese Kana / Korean Hangul character.
pub fn contains_cjk(input: &str) -> bool {
    input.chars().any(is_cjk_char)
}

/// Decode common HTML character entities (`&amp;`, `&ntilde;`, `&aacute;`, etc.) that
/// occasionally survive web-scraped or government CSV address fields. Fast-paths zero-allocation
/// when `&` is absent.
fn decode_html_entities(input: &str) -> std::borrow::Cow<'_, str> {
    if !input.contains('&') {
        return std::borrow::Cow::Borrowed(input);
    }
    let mut s = input.to_string();
    // Unescape double-encoded `&amp;` first (e.g. `SE&amp;Ntilde;ORA` -> `SE&Ntilde;ORA`).
    if s.contains("&amp;") || s.contains("&AMP;") {
        s = s.replace("&amp;", "&").replace("&AMP;", "&");
    }
    const ENTITIES: &[(&str, &str)] = &[
        ("&ntilde;", "n"),
        ("&Ntilde;", "N"),
        ("&aacute;", "a"),
        ("&Aacute;", "A"),
        ("&eacute;", "e"),
        ("&Eacute;", "E"),
        ("&iacute;", "i"),
        ("&Iacute;", "I"),
        ("&oacute;", "o"),
        ("&Oacute;", "O"),
        ("&uacute;", "u"),
        ("&Uacute;", "U"),
        ("&uuml;", "u"),
        ("&Uuml;", "U"),
        ("&ouml;", "o"),
        ("&Ouml;", "O"),
        ("&auml;", "a"),
        ("&Auml;", "A"),
        ("&ccedil;", "c"),
        ("&Ccedil;", "C"),
        ("&szlig;", "ss"),
        ("&egrave;", "e"),
        ("&Egrave;", "E"),
        ("&agrave;", "a"),
        ("&Agrave;", "A"),
        ("&ecirc;", "e"),
        ("&Ecirc;", "E"),
        ("&ocirc;", "o"),
        ("&Ocirc;", "O"),
        ("&nbsp;", " "),
    ];
    for &(ent, rep) in ENTITIES {
        if s.contains(ent) {
            s = s.replace(ent, rep);
        }
    }
    std::borrow::Cow::Owned(s)
}

/// Tokenize and canonicalize a query or attribute string across Latin, Hawaiian, European,
/// and non-space-delimited CJK/Japanese/Chinese/Korean scripts.
pub fn tokenize(input: &str) -> Vec<String> {
    let decoded = decode_html_entities(input);
    let input = decoded.as_ref();
    if contains_cjk(input) {
        return tokenize_multilingual_cjk(input);
    }

    // Pre-NFKC cleanup for international house-number markers (`n°415`, `nº 12`, `№15`) and
    // Spanish `"Pº"` / `"P.º"` (`Paseo`) before NFKC/deunicode turns `°` into `"deg"` or glues `º`.
    let pre_nfkc: std::borrow::Cow<'_, str> =
        if input.contains('°') || input.contains('º') || input.contains('№') {
            let mut s = String::with_capacity(input.len() + 12);
            let mut chars = input.chars().peekable();
            let mut prev_alnum = false;
            while let Some(c) = chars.next() {
                if !prev_alnum && matches!(c, 'n' | 'N') && matches!(chars.peek(), Some('°' | 'º' | '.')) {
                    let mut clone = chars.clone();
                    let is_dot_ord = matches!(clone.next(), Some('.'))
                        && matches!(clone.peek(), Some('°' | 'º'));
                    if is_dot_ord {
                        chars.next();
                        chars.next();
                        s.push_str(" no ");
                        prev_alnum = false;
                    } else if matches!(chars.peek(), Some('°' | 'º')) {
                        chars.next();
                        s.push_str(" no ");
                        prev_alnum = false;
                    } else {
                        prev_alnum = c.is_alphanumeric();
                        s.push(c);
                    }
                } else if !prev_alnum
                    && matches!(c, 'p' | 'P')
                    && matches!(chars.peek(), Some('°' | 'º' | '.'))
                {
                    let mut clone = chars.clone();
                    let is_dot_ord = matches!(clone.next(), Some('.'))
                        && matches!(clone.peek(), Some('°' | 'º'));
                    if is_dot_ord {
                        chars.next();
                        chars.next();
                        s.push_str(" paseo ");
                        prev_alnum = false;
                    } else if matches!(chars.peek(), Some('°' | 'º')) {
                        chars.next();
                        s.push_str(" paseo ");
                        prev_alnum = false;
                    } else {
                        prev_alnum = c.is_alphanumeric();
                        s.push(c);
                    }
                } else if c == '№' {
                    s.push_str(" no ");
                    prev_alnum = false;
                } else if matches!(c, '°' | 'º') {
                    s.push(' ');
                    prev_alnum = false;
                } else {
                    prev_alnum = c.is_alphanumeric();
                    s.push(c);
                }
            }
            std::borrow::Cow::Owned(s)
        } else {
            std::borrow::Cow::Borrowed(input)
        };

    // Step 1 & 2: NFKC + strip apostrophes/okina so Hawaiian words stay intact.
    // Normalize all whitespace, control chars (`\n`, `\r`, `\t`), and zero-width separators to
    // ASCII space BEFORE calling `deunicode`, which otherwise drops ASCII control characters once
    // it leaves its leading-ASCII fast path (gluing multiline international addresses together).
    let mut cleaned = String::with_capacity(pre_nfkc.len());
    for ch in nfkc_chars(&pre_nfkc) {
        match ch {
            '\'' | '\u{2018}' | '\u{2019}' | '\u{02BB}' | '\u{02BC}' | '`' => {}
            '\u{200B}' | '\u{FEFF}' => cleaned.push(' '),
            c if c.is_whitespace() || c.is_control() => cleaned.push(' '),
            _ => cleaned.push(ch),
        }
    }

    // Step 3: ASCII folding (handles Hawaiian kahakō āēīōū, Spanish ñ/á, German ß->ss/ü->u,
    // French accents, Cyrillic/Greek/Arabic romanization via deunicode).
    let ascii = preprocess_web_shorthand(&to_ascii(&cleaned));

    // Step 4: split on non-ASCII-alphanumeric (plus glued web CamelCase / digit+Word boundaries
    // like `"9Cours"` -> `["9", "cours"]` or `"RoadGulfport"` -> `["rd", "gulfport"]`), lowercase,
    // and canonicalize abbreviations. Convert `#305` / `# 4B` unit markers into explicit `unit`
    // tokens so sub-premise numbers are ignored during house-number extraction rather than
    // competing with the street number.
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = ascii.chars().collect();
    for (i, &ch) in chars.iter().enumerate() {
        if ch.is_ascii_alphanumeric() {
            cur.push(ch);
        } else {
            if !cur.is_empty() {
                let followed_by_punct_or_end = !ch.is_ascii_whitespace();
                push_split_alnum_token(&cur, followed_by_punct_or_end, &mut tokens);
                cur.clear();
            }
            if ch == '#' {
                let next_alnum = chars[i + 1..]
                    .iter()
                    .find(|c| !c.is_ascii_whitespace())
                    .is_some_and(|c| c.is_ascii_alphanumeric());
                // Only convert `#<val>` into an explicit `unit` marker when a preceding house
                // number (digit token) already appeared — preserving Latin American / Spanish /
                // Indian primary house numbers like `"Av. Reforma #250"` or `"#42 MG Road"`.
                let has_prior_digit = tokens
                    .iter()
                    .any(|t| t.bytes().any(|b| b.is_ascii_digit()));
                if next_alnum
                    && has_prior_digit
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
        push_split_alnum_token(&cur, true, &mut tokens);
    }
    canonicalize_bare_street_ordinals(&mut tokens);
    canonicalize_web_address_tokens(&mut tokens);
    tokens
}

/// Pre-tokenization shorthand cleanup for web-scraped international addresses:
/// - Strips Spanish/Portuguese `"s/n"` / `"S/N"` ("sin número", no house number) so `/` doesn't
///   split it into `["s", "n"]` (false South + North directionals).
/// - Expands Spanish/Catalan `"c/"` (`"c/Homer 47"` -> `"calle Homer 47"`).
/// - Rewrites European `"n. 20"` / `"n.20"` house-number markers (`"Via Garibaldi n. 20"`) to
///   `"no 20"` when preceded by a street name and NOT followed by an ordinal (`20th`) or English
///   street suffix (`N. 20th St`, `123 N. 20 Ave`), preventing `"n."` from acting as North directional.
fn preprocess_web_shorthand(ascii: &str) -> String {
    if !ascii.contains('/') && !ascii.contains('.') && !ascii.contains('-') {
        return ascii.to_string();
    }
    let bytes = ascii.as_bytes();
    let n = bytes.len();
    let mut out = String::with_capacity(n + 12);
    let mut i = 0usize;
    while i < n {
        let at_word_start = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if at_word_start && i + 2 < n && bytes[i + 1] == b'/' {
            let b0 = bytes[i].to_ascii_lowercase();
            let b2 = bytes[i + 2].to_ascii_lowercase();
            // Standalone `s/n` ("sin número")
            let at_sn_end = i + 3 == n || !bytes[i + 3].is_ascii_alphanumeric();
            if b0 == b's' && b2 == b'n' && at_sn_end {
                out.push(' ');
                i += 3;
                continue;
            }
            // Spanish/Catalan `c/Homer` or `c/ Mayor`
            if b0 == b'c' && (b2.is_ascii_alphabetic() || b2 == b' ') {
                out.push_str("calle ");
                i += 2;
                continue;
            }
        }
        // European `"n. 20"` / `"n.20"` after a street word (never `"123 N. 20th St"` or `"N. 5 Ave"`).
        if at_word_start
            && i + 2 < n
            && bytes[i].eq_ignore_ascii_case(&b'n')
            && bytes[i + 1] == b'.'
        {
            // Require a preceding alphabetic word and NOT a preceding digit token (`"123 N."`).
            let prev_trim = ascii[..i].trim_end();
            let prev_ok = prev_trim
                .as_bytes()
                .last()
                .is_some_and(|b| b.is_ascii_alphabetic());
            let mut j = i + 2;
            while j < n && bytes[j] == b' ' {
                j += 1;
            }
            let d_start = j;
            while j < n && bytes[j].is_ascii_digit() {
                j += 1;
            }
            let d_len = j - d_start;
            let not_ordinal = !(j + 1 < n
                && matches!(
                    (
                        bytes[j].to_ascii_lowercase(),
                        bytes[j + 1].to_ascii_lowercase()
                    ),
                    (b's', b't') | (b'n', b'd') | (b'r', b'd') | (b't', b'h')
                ));
            let next_word: String = ascii[j..]
                .trim_start()
                .chars()
                .take_while(|c| c.is_ascii_alphabetic())
                .map(|c| c.to_ascii_lowercase())
                .collect();
            let followed_by_us_suffix = matches!(
                next_word.as_str(),
                "st" | "street" | "ave" | "avenue" | "rd" | "road" | "blvd" | "dr" | "drive"
                    | "ln" | "lane" | "pl" | "place" | "ct" | "way" | "pkwy"
            );
            if prev_ok && (1..=5).contains(&d_len) && not_ordinal && !followed_by_us_suffix {
                out.push_str("no ");
                i += 2;
                continue;
            }
        }
        // European UPU/ISO country-prefixed postcodes (`D-10115`, `CH-8001`, `DE-10115`,
        // `A-1010`, `AT-1010`, `F-75001`, `FR-75001`, `B-1000`, `BE-1000`, `I-00100`, `IT-00100`,
        // `E-28001`, `ES-28001`, `L-1234`, `NL-1012`, `SE-111 22`, `NO-0150`, `DK-1000`,
        // `FI-00100`, `PL-00-001`, `CZ-11000`, `SK-81101`, `HU-1051`, `PT-1100-148`, ...) ->
        // bare postcode without stray letter token (which would otherwise look like directional
        // `"se"`/`"s"`/`"n"`, house-number prefix `"no"`, or `"place"` `"pl"`!).
        if at_word_start {
            let mut strip_pfx_len = 0usize;
            if i + 6 <= n
                && matches!(
                    bytes[i].to_ascii_lowercase(),
                    b'd' | b'a' | b'f' | b'b' | b'i' | b'e' | b'l' | b'h' | b's' | b'n' | b'p'
                )
                && bytes[i + 1] == b'-'
            {
                strip_pfx_len = 2;
            } else if i + 7 <= n
                && bytes[i].is_ascii_alphabetic()
                && bytes[i + 1].is_ascii_alphabetic()
                && bytes[i + 2] == b'-'
            {
                let pfx = [
                    bytes[i].to_ascii_lowercase(),
                    bytes[i + 1].to_ascii_lowercase(),
                ];
                if matches!(
                    &pfx,
                    b"ch" | b"de" | b"at" | b"fr" | b"it" | b"es" | b"be" | b"nl" | b"lu"
                        | b"dk" | b"se" | b"no" | b"fi" | b"pl" | b"cz" | b"sk" | b"hu" | b"ro"
                        | b"bg" | b"hr" | b"si" | b"lt" | b"lv" | b"ee" | b"pt" | b"gr" | b"cy"
                        | b"rs" | b"ua" | b"li"
                ) {
                    strip_pfx_len = 3;
                }
            }
            if strip_pfx_len > 0 {
                let p0 = i + strip_pfx_len;
                let mut j = p0;
                while j < n && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                let d1 = j - p0;
                let mut valid_pc = (4..=6).contains(&d1)
                    && (j == n || !bytes[j].is_ascii_alphanumeric());
                // Also allow split postal formats: `PL-00-001` (2+3), `PT-1100-148` (4+3),
                // `SE-111 22` / `CZ-110 00` / `SK-811 01` (3+2).
                if !valid_pc
                    && j + 1 < n
                    && (bytes[j] == b'-' || bytes[j] == b' ')
                    && matches!(d1, 2..=4)
                {
                    let p1 = j + 1;
                    let mut k = p1;
                    while k < n && bytes[k].is_ascii_digit() {
                        k += 1;
                    }
                    let d2 = k - p1;
                    let at_end2 = k == n || !bytes[k].is_ascii_alphanumeric();
                    if at_end2 && matches!((d1, d2), (2, 3) | (3, 2) | (4, 3)) {
                        valid_pc = true;
                    }
                }
                if valid_pc {
                    i += strip_pfx_len;
                    continue;
                }
            }
        }
        // Transliterated Russian/Slavic hyphenated street prefixes (`pr-t`/`pr-kt` -> `prospekt`,
        // `b-r` -> `bulvar`).
        if at_word_start && i + 3 <= n {
            let rest_lo: String = ascii[i..n.min(i + 6)]
                .chars()
                .map(|c| c.to_ascii_lowercase())
                .collect();
            if rest_lo.starts_with("pr-kt")
                && (i + 5 == n || !bytes[i + 5].is_ascii_alphanumeric())
            {
                out.push_str("prospekt");
                i += 5;
                continue;
            }
            if rest_lo.starts_with("pr-t")
                && (i + 4 == n || !bytes[i + 4].is_ascii_alphanumeric())
            {
                out.push_str("prospekt");
                i += 4;
                continue;
            }
            if rest_lo.starts_with("b-r")
                && (i + 3 == n || !bytes[i + 3].is_ascii_alphanumeric())
            {
                out.push_str("bulvar");
                i += 3;
                continue;
            }
            // Italian dotted street-prefix shorthands (`p.za`/`p.zza` -> `plz`, `v.le` -> `viale`,
            // `c.so` -> `corso`, `l.go` -> `largo`) mapped onto existing indexed canonical tokens.
            let it_rep: Option<(&str, usize)> = if rest_lo.starts_with("p.zza")
                && (i + 5 == n || !bytes[i + 5].is_ascii_alphanumeric())
            {
                Some(("plz", 5))
            } else if rest_lo.starts_with("p.za")
                && (i + 4 == n || !bytes[i + 4].is_ascii_alphanumeric())
            {
                Some(("plz", 4))
            } else if rest_lo.starts_with("v.le")
                && (i + 4 == n || !bytes[i + 4].is_ascii_alphanumeric())
            {
                Some(("viale", 4))
            } else if rest_lo.starts_with("c.so")
                && (i + 4 == n || !bytes[i + 4].is_ascii_alphanumeric())
            {
                Some(("corso", 4))
            } else if rest_lo.starts_with("l.go")
                && (i + 4 == n || !bytes[i + 4].is_ascii_alphanumeric())
            {
                Some(("largo", 4))
            } else {
                None
            };
            if let Some((rep, adv)) = it_rep {
                out.push_str(rep);
                i += adv;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

/// Post-tokenization cleanup for multi-word foreign country names, Schema.org `"(País)"`
/// wrappers, Portuguese `"R. da ..."` street prefixes, Irish `"Co. Dublin"` county markers,
/// and Excel-stripped 4-digit US East-Coast ZIP codes (`2110` -> `02110`, `7030` -> `07030`).
fn canonicalize_web_address_tokens(tokens: &mut Vec<String>) {
    if tokens.is_empty() {
        return;
    }
    // 1. Leading `"r"` before Portuguese connectors (`"R. da Prata"` -> `"rua da prata"`).
    if tokens.len() >= 3
        && tokens[0] == "r"
        && matches!(
            tokens[1].as_str(),
            "da" | "de" | "do" | "das" | "dos"
        )
    {
        tokens[0] = "rua".to_string();
    }
    // 2. Foreign-language multi-word/single-word country names & trailing `"(País)"` artifacts.
    let mut out: Vec<String> = Vec::with_capacity(tokens.len() + 1);
    let mut i = 0usize;
    while i < tokens.len() {
        let cur = tokens[i].as_str();
        let next = tokens.get(i + 1).map(String::as_str);
        // Italian period-split street prefixes (`P.zza`/`P.za` -> `plz`, `V.le` -> `viale`,
        // `C.so` -> `corso`, `L.go` -> `largo`) and unambiguous ES/CA/FR street abbreviations.
        if matches!(
            (cur, next),
            ("p", Some("zza" | "za"))
                | ("v", Some("le"))
                | ("c", Some("so"))
                | ("l", Some("go"))
        ) {
            let rep = match cur {
                "p" => "plz",
                "v" => "viale",
                "c" => "corso",
                _ => "largo",
            };
            out.push(rep.to_string());
            i += 2;
            continue;
        }
        if let Some(exp) = match cur {
            "ctra" => Some("carretera"),
            "avgda" => Some("avinguda"),
            "rbla" => Some("rambla"),
            "fbg" => Some("faubourg"),
            "pso" => Some("paseo"),
            "leof" => Some("leoforos"),
            "vul" => Some("vulytsya"),
            "imp" if next.is_some_and(|n| n.bytes().any(|b| b.is_ascii_alphabetic())) => {
                Some("impasse")
            }
            "crs" if next.is_some_and(|n| n.bytes().any(|b| b.is_ascii_alphabetic())) => {
                Some("cours")
            }
            "ch" if matches!(
                next,
                Some("de" | "du" | "des" | "d" | "la" | "l" | "saint" | "st")
            ) =>
            {
                Some("chemin")
            }
            "all" if matches!(next, Some("de" | "du" | "des" | "d" | "la" | "l")) => {
                Some("allee")
            }
            _ => None,
        } {
            out.push(exp.to_string());
            i += 1;
            continue;
        }
        // Strip Greek postal-code prefix `"tk"` (`Τ.Κ. 115 26` / `ΤΚ 54624`) immediately before digits.
        if cur == "tk"
            && next.is_some_and(|n| {
                (n.len() == 5 || n.len() == 3) && n.bytes().all(|b| b.is_ascii_digit())
            })
        {
            i += 1;
            continue;
        }
        if matches!(
            (cur, next),
            ("estados", Some("unidos"))
                | ("vereinigte", Some("staaten"))
                | ("etats", Some("unis"))
                | ("stati", Some("uniti"))
                | ("verenigde", Some("staten"))
        ) {
            out.push("united".to_string());
            out.push("states".to_string());
            i += 2;
            continue;
        }
        if matches!(
            (cur, next),
            ("reino", Some("unido"))
                | ("royaume", Some("uni"))
                | ("regno", Some("unito"))
        ) {
            out.push("united".to_string());
            out.push("kingdom".to_string());
            i += 2;
            continue;
        }
        if cur == "grossbritannien" {
            out.push("united".to_string());
            out.push("kingdom".to_string());
            i += 1;
            continue;
        }
        if cur == "pais"
            && out.last().is_some_and(|p| {
                matches!(
                    p.as_str(),
                    "brasil"
                        | "brazil"
                        | "espana"
                        | "spain"
                        | "mexico"
                        | "portugal"
                        | "argentina"
                        | "colombia"
                        | "chile"
                        | "peru"
                )
            })
        {
            i += 1;
            continue;
        }
        out.push(std::mem::take(&mut tokens[i]));
        i += 1;
    }
    *tokens = out;

    // 3. Irish `"Co. Dublin"` -> `"county dublin"` when `"ireland"`/`"ie"` is in the query,
    //    preventing `"co"` from matching Colorado (`CO`).
    let has_ireland = tokens.iter().any(|t| matches!(t.as_str(), "ireland" | "ie"));
    if has_ireland {
        for idx in 0..tokens.len().saturating_sub(1) {
            if tokens[idx] == "co"
                && matches!(
                    tokens[idx + 1].as_str(),
                    "dublin"
                        | "cork"
                        | "galway"
                        | "limerick"
                        | "kerry"
                        | "mayo"
                        | "meath"
                        | "kildare"
                        | "wicklow"
                        | "clare"
                        | "tipperary"
                        | "waterford"
                        | "wexford"
                        | "louth"
                        | "donegal"
                        | "sligo"
                        | "kilkenny"
                        | "antrim"
                        | "down"
                )
            {
                tokens[idx] = "county".to_string();
            }
        }
    }

    // 4. Restore stripped leading zero on 4-digit US East-Coast ZIP codes (`2110` -> `02110`,
    //    `7030` -> `07030`) when unambiguously positioned before `united states`/`usa`/`us` or
    //    after an East-Coast US state code (`ma`, `nj`, `ct`, `nh`, `me`, `vt`, `ri`, `pr`).
    let n = tokens.len();
    for idx in 1..n {
        if tokens[idx].len() == 4
            && tokens[idx].bytes().all(|b| b.is_ascii_digit())
            && !tokens[idx].starts_with('0')
        {
            // Never corrupt a US ZIP+4 extension (`"23451-4544"` -> `["23451", "4544"]`) into `"04544"`.
            let prev_is_5digit_zip = tokens[idx - 1].len() == 5
                && tokens[idx - 1].bytes().all(|b| b.is_ascii_digit());
            if prev_is_5digit_zip {
                continue;
            }
            let before_us = tokens
                .get(idx + 1)
                .is_some_and(|nx| matches!(nx.as_str(), "usa" | "us"))
                || (tokens.get(idx + 1).map(String::as_str) == Some("united")
                    && tokens.get(idx + 2).map(String::as_str) == Some("states"));
            let after_east_state = matches!(
                tokens[idx - 1].as_str(),
                "ma" | "nj" | "ct" | "nh" | "me" | "vt" | "ri" | "pr"
            );
            if before_us || after_east_state {
                tokens[idx] = format!("0{}", tokens[idx]);
            }
        }
    }
}

/// Split glued web-scraped alphanumeric runs at unambiguous CamelCase or digit+TitleCase
/// boundaries (`"9Cours"` -> `"9"`, `"cours"`; `"RoadGulfport"` -> `"rd"`, `"gulfport"`;
/// `"TriquervilleHippodrome"` -> `"triquerville"`, `"hippodrome"`) while preserving legitimate
/// mixed-case proper names (`McDonald`, `DeKalb`, `LaSalle`, `MacArthur`, `VanBuren`) and
/// alphanumeric house numbers / postcodes (`12B`, `35b`, `CB24`, `2012ST`, `15k1`, `1st`).
fn push_split_alnum_token(raw: &str, followed_by_punct_or_end: bool, tokens: &mut Vec<String>) {
    let b = raw.as_bytes();
    let n = b.len();
    // Protect Dutch 6-char postcodes (`"3551 BD, Netherlands"`, `"1012 AV Utrecht"`,
    // `"2511 CL Den Haag"`) from unconditional 2-letter street-suffix expansion
    // (`bd -> blvd`, `av -> ave`, `cl -> calle`, `tv -> travessa`) when immediately
    // following a 4-digit Dutch postcode prefix (`1000..=9999`).
    if n == 2 && b[0].is_ascii_alphabetic() && b[1].is_ascii_alphabetic() {
        let prev_is_nl_4digit = tokens.last().is_some_and(|prev| {
            prev.len() == 4
                && prev.bytes().all(|c| c.is_ascii_digit())
                && !prev.starts_with('0')
        });
        if prev_is_nl_4digit {
            let lower = raw.to_ascii_lowercase();
            let is_two_letter_suffix_clash =
                matches!(lower.as_str(), "bd" | "av" | "cl" | "tv");
            let is_upper_pair = b[0].is_ascii_uppercase() && b[1].is_ascii_uppercase();
            if is_two_letter_suffix_clash
                && (is_upper_pair || followed_by_punct_or_end || tokens.len() >= 2)
            {
                tokens.push(lower);
                return;
            }
        }
    }
    let mut start = 0usize;
    let mut j = 1usize;
    while j < n {
        let starts_title_word = b[j].is_ascii_uppercase()
            && j + 2 < n
            && b[j + 1].is_ascii_lowercase()
            && b[j + 2].is_ascii_lowercase();
        let digit_to_word = starts_title_word && b[j - 1].is_ascii_digit();
        let camel_word_glue = starts_title_word
            && j >= start + 3
            && b[j - 3..j].iter().all(|c| c.is_ascii_lowercase());
        // Split web-glued trailing `"PO"` (`"StreetPO Box 189"` -> `"street"`, `"po"`).
        let trailing_po_glue = j + 2 == n
            && b[j] == b'P'
            && b[j + 1] == b'O'
            && j >= start + 3
            && b[j - 3..j].iter().all(|c| c.is_ascii_lowercase());
        if digit_to_word || camel_word_glue || trailing_po_glue {
            let lower = raw[start..j].to_ascii_lowercase();
            tokens.push(canonicalize_token(&lower).to_string());
            start = j;
        }
        j += 1;
    }
    let lower = raw[start..].to_ascii_lowercase();
    tokens.push(canonicalize_token(&lower).to_string());
}

/// Canonicalize NYC/US bare cardinal street ordinals (`"5 ave"` -> `"5th ave"`,
/// `"50 st"` -> `"50th st"`, `"e 42 st"` -> `"e 42nd st"`) without ever touching
/// highway routes (`"rt 5"`) or house numbers before Saint-named streets (`"5 st charles ave"`).
fn canonicalize_bare_street_ordinals(tokens: &mut [String]) {
    // Strip zero-padding on municipal GIS ordinals (`"03rd"` -> `"3rd"`, `"05th"` -> `"5th"`,
    // `"07th"` -> `"7th"`) before bare cardinal-to-ordinal normalization.
    for tok in tokens.iter_mut() {
        let len = tok.len();
        if tok.starts_with('0') && (4..=5).contains(&len) {
            let (digits, suf) = tok.split_at(len - 2);
            if matches!(suf, "st" | "nd" | "rd" | "th")
                && digits.bytes().all(|b| b.is_ascii_digit())
            {
                if let Ok(num) = digits.parse::<u16>() {
                    if (1..=999).contains(&num) {
                        *tok = format!("{num}{suf}");
                    }
                }
            }
        }
    }
    let n = tokens.len();
    if n < 2 {
        return;
    }
    for i in 0..(n - 1) {
        let tok = tokens[i].as_str();
        if tok.is_empty() || tok.len() > 3 || !tok.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(num) = tok.parse::<u16>() else {
            continue;
        };
        if num == 0 || num > 250 {
            continue;
        }
        let next = tokens[i + 1].as_str();
        let is_street_type = matches!(
            next,
            "st" | "ave" | "blvd" | "pl" | "rd" | "dr" | "ln" | "ct" | "ter" | "way" | "pkwy"
        );
        if !is_street_type {
            continue;
        }
        // Protect Polish `XX-YYY PL` postal-code + country-code tails (`"33-100 PL"` -> `["33", "100", "pl"]`,
        // NEVER `"100th Place"`!).
        if next == "pl"
            && tok.len() == 3
            && (i + 2 == n
                || (i > 0
                    && tokens[i - 1].len() == 2
                    && tokens[i - 1].bytes().all(|b| b.is_ascii_digit())))
        {
            continue;
        }
        if i > 0
            && matches!(
                tokens[i - 1].as_str(),
                "hwy" | "rt" | "sr" | "cr" | "us" | "i" | "state" | "county" | "fm" | "rm" | "unit"
            )
        {
            continue;
        }
        // Only convert bare cardinal numbers into ordinals (`"5 ave"` -> `"5th ave"`,
        // `"e 42 st"` -> `"e 42nd st"`) when disambiguated from a leading house number!
        // Protects global prefix-type addresses (`"98 Avenue Aristide Briand"`, `"15 Road 4029"`,
        // `"5 St Charles Ave"`, `"12 Boulevard Haussmann"`).
        if i == 0 {
            let allow_leading = n == 2
                || (n >= 3 && matches!(tokens[2].as_str(), "and" | "at" | "corner"));
            if !allow_leading {
                continue;
            }
        } else {
            let prev = tokens[i - 1].as_str();
            let prev_is_hn = prev.bytes().any(|b| b.is_ascii_digit());
            let prev_is_dir_or_conn = matches!(
                prev,
                "n" | "s" | "e" | "w" | "ne" | "nw" | "se" | "sw" | "and" | "at" | "corner"
            );
            if !prev_is_hn && !prev_is_dir_or_conn {
                continue;
            }
        }
        let suffix = match num % 100 {
            11..=13 => "th",
            _ => match num % 10 {
                1 => "st",
                2 => "nd",
                3 => "rd",
                _ => "th",
            },
        };
        tokens[i] = format!("{num}{suffix}");
    }
}

/// Native CJK/Japanese/Chinese/Korean hierarchy-aware tokenizer:
/// preserves native Unicode tokens while splitting continuous CJK runs at administrative
/// and address boundaries (`東京都渋谷区道玄坂1-2-3` -> `["東京都", "渋谷区", "道玄坂", "1", "2", "3"]`).
fn tokenize_multilingual_cjk(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    // Fold Traditional `臺` -> `台` (unifies `臺北101`/`台北101`, `臺北市`/`台北市`, `臺灣`/`台灣`
    // with zero impact on Japanese Kanji `東京`/`渋谷区`/`京都府`).
    let chars: Vec<char> = nfkc_chars(input)
        .into_iter()
        .map(|c| if c == '臺' { '台' } else { c })
        .collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if is_cjk_char(ch) {
            let start = i;
            while i < chars.len() && is_cjk_char(chars[i]) {
                i += 1;
            }
            segment_cjk_run(&chars[start..i], &mut tokens);
        } else if ch.is_ascii_alphanumeric() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_alphanumeric() {
                i += 1;
            }
            let word: String = chars[start..i]
                .iter()
                .map(|c| c.to_ascii_lowercase())
                .collect();
            tokens.push(canonicalize_token(&word).to_string());
        } else if ch.is_alphabetic() {
            let start = i;
            while i < chars.len() && chars[i].is_alphabetic() && !is_cjk_char(chars[i]) {
                i += 1;
            }
            let chunk: String = chars[start..i].iter().collect();
            let folded = to_ascii(&chunk).to_ascii_lowercase();
            for part in folded.split(|c: char| !c.is_ascii_alphanumeric()) {
                if !part.is_empty() {
                    tokens.push(canonicalize_token(part).to_string());
                }
            }
        } else {
            i += 1;
        }
    }
    normalize_cjk_section_tokens(&mut tokens);
    tokens
}

/// Normalize Arabic section numerals before Taiwan/Chinese `段` (`["內湖路", "1", "段"]` ->
/// `["內湖路", "一段"]`, `["舊宗路", "2", "段"]` -> `["舊宗路", "二段"]`) so government/user
/// queries match OSM/Overture's standard Chinese section numerals (`一段`..`十段`).
fn normalize_cjk_section_tokens(tokens: &mut Vec<String>) {
    if tokens.len() < 2 {
        return;
    }
    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        if i + 1 < tokens.len() && tokens[i + 1] == "段" {
            let kanji = match tokens[i].as_str() {
                "1" => Some("一段"),
                "2" => Some("二段"),
                "3" => Some("三段"),
                "4" => Some("四段"),
                "5" => Some("五段"),
                "6" => Some("六段"),
                "7" => Some("七段"),
                "8" => Some("八段"),
                "9" => Some("九段"),
                "10" => Some("十段"),
                _ => None,
            };
            if let Some(sec) = kanji {
                out.push(sec.to_string());
                i += 2;
                continue;
            }
        }
        out.push(std::mem::take(&mut tokens[i]));
        i += 1;
    }
    *tokens = out;
}

fn segment_cjk_run(run: &[char], out: &mut Vec<String>) {
    if run.len() <= 3 {
        out.push(run.iter().collect());
        return;
    }
    let mut start = 0usize;
    let mut idx = 0usize;
    while idx < run.len() {
        // Two-character Japanese/Chinese address unit markers (`丁目`, `番地`, `通り`).
        // Also normalize a Kanji numeral right before `丁目` (`道玄坂二丁目` -> `["道玄坂", "2"]`)
        // so Overture's Kanji chome names match numeric user queries (`道玄坂2丁目`, `道玄坂2-21-1`).
        if idx + 1 < run.len() {
            let pair = (run[idx], run[idx + 1]);
            if matches!(pair, ('丁', '目') | ('番', '地') | ('通', 'り')) {
                if idx > start {
                    if pair == ('丁', '目') && idx > start + 1 {
                        if let Some(d) = kanji_digit_to_ascii(run[idx - 1]) {
                            out.push(run[start..(idx - 1)].iter().collect());
                            out.push(d.to_string());
                        } else {
                            out.push(run[start..idx].iter().collect());
                        }
                    } else {
                        out.push(run[start..idx].iter().collect());
                    }
                }
                start = idx + 2;
                idx += 2;
                continue;
            }
        }
        let ch = run[idx];
        let seg_len = idx - start + 1;
        // Split after Japanese/Chinese administrative hierarchy suffixes when segment >= 2 chars
        // and more CJK text follows (e.g. `東京都|渋谷区|道玄坂`, `大阪府|大阪市|北区`).
        let is_admin_boundary = matches!(
            ch,
            '都' | '道' | '府' | '県' | '省' | '市' | '区' | '區' | '郡' | '町' | '村' | '街' | '路' | '通'
        );
        let is_station_or_poi_end = matches!(ch, '駅' | '港' | '園');
        if (is_admin_boundary || is_station_or_poi_end) && seg_len >= 2 && idx + 1 < run.len() {
            // Avoid splitting `京都` inside `京都府` (`京` + `都` followed by `府`).
            let next_is_higher_admin = matches!(run[idx + 1], '府' | '県' | '市' | '区' | '町' | '村');
            if !next_is_higher_admin {
                out.push(run[start..=idx].iter().collect());
                start = idx + 1;
            }
        }
        idx += 1;
    }
    if start < run.len() {
        let tail: String = run[start..].iter().collect();
        if !matches!(tail.as_str(), "番" | "号") {
            out.push(tail);
        }
    }
}

#[inline]
fn kanji_digit_to_ascii(ch: char) -> Option<&'static str> {
    match ch {
        '一' => Some("1"),
        '二' => Some("2"),
        '三' => Some("3"),
        '四' => Some("4"),
        '五' => Some("5"),
        '六' => Some("6"),
        '七' => Some("7"),
        '八' => Some("8"),
        '九' => Some("9"),
        _ => None,
    }
}

/// Generate Germanic / Nordic / Dutch compound street split & merge variants
/// (e.g. `"friedrichstrasse"` -> `["friedrich str", "friedrich strasse"]`,
/// `"alexanderplatz"` -> `["alexander pl", "alexander platz"]`,
/// `"kalverstraat"` -> `["kalver straat"]`, `"kungsgatan"` -> `["kungs gatan"]`).
pub fn decompound_street_variants(norm: &str) -> Vec<String> {
    const COMPOUND_SUFFIXES: &[(&str, &str)] = &[
        ("strasse", "str"),
        ("strase", "str"),
        ("platz", "pl"),
        ("allee", "allee"),
        ("gasse", "gasse"),
        ("chaussee", "chaussee"),
        ("straat", "straat"),
        ("gracht", "gracht"),
        ("plein", "plein"),
        ("laan", "laan"),
        ("gatan", "gatan"),
        ("vagen", "vagen"),
        ("veien", "veien"),
        ("gata", "gata"),
        ("gade", "gade"),
        ("vej", "vej"),
        ("damm", "damm"),
        ("ring", "ring"),
        ("weg", "weg"),
        ("ufer", "ufer"),
        ("gatan", "gatan"),
        ("vagen", "vagen"),
        ("straat", "straat"),
        ("laan", "laan"),
        ("plein", "plein"),
    ];
    let mut out = Vec::new();
    let toks: Vec<&str> = norm.split_whitespace().collect();
    if toks.len() == 1 {
        let w = toks[0];
        for &(full_suf, canon_suf) in COMPOUND_SUFFIXES {
            if let Some(stem) = w.strip_suffix(full_suf) {
                if stem.len() >= 3 {
                    let split_canon = format!("{stem} {canon_suf}");
                    if !out.contains(&split_canon) {
                        out.push(split_canon);
                    }
                    if canon_suf != full_suf {
                        let split_full = format!("{stem} {full_suf}");
                        if !out.contains(&split_full) {
                            out.push(split_full);
                        }
                    }
                }
            }
        }
        // Abbreviated German/Austrian/Swiss compound street names (`"hauptstr"` -> `"hauptstrasse"`,
        // `"haupt str"`, `"lahnstr"` -> `"lahnstrasse"`, `"lahn str"`).
        if let Some(stem) = w.strip_suffix("str") {
            if stem.len() >= 3 && stem.bytes().all(|b| b.is_ascii_alphabetic()) {
                for v in [format!("{stem}strasse"), format!("{stem} str")] {
                    if !out.contains(&v) {
                        out.push(v);
                    }
                }
            }
        }
    } else if toks.len() == 2 {
        let (a, b) = (toks[0], toks[1]);
        if a.len() >= 3 {
            if b == "str" || b == "strasse" {
                out.push(format!("{a}strasse"));
            } else if b == "pl" || b == "platz" {
                out.push(format!("{a}platz"));
            } else if COMPOUND_SUFFIXES.iter().any(|&(s, _)| s == b) {
                out.push(format!("{a}{b}"));
            }
        }
    }
    out
}

/// Recognize common international postal-code token patterns:
/// US/DE/FR/IT/ES 5-digit (`94112`, `10115`, `75001`), UK outward/full (`sw1a`, `ec1a`, `sw1a1aa`),
/// Canada (`m5v`, `m5v3l9`), Japan (`1500002`), AU/CH/AT/BE 4-digit (handled contextually).
pub fn is_international_postal_token(tok: &str) -> bool {
    let b = tok.as_bytes();
    let n = b.len();
    // 5-8 digit numeric postcodes (US/EU/MX/TR 5-digit, IN/RU/CN/SG/RO 6-digit, JP/PT/IL 7-digit, BR 8-digit).
    if (5..=8).contains(&n) && b.iter().all(|c| c.is_ascii_digit()) {
        return true;
    }
    // UK outward codes: A9, A99, A9A, AA9, AA99, AA9A (e.g. "sw1a", "ec1a", "w1a", "e1", "m1")
    if (3..=4).contains(&n)
        && b[0].is_ascii_alphabetic()
        && b.iter().any(|c| c.is_ascii_digit())
        && b.iter().all(|c| c.is_ascii_alphanumeric())
    {
        // Canadian FSA (`A9A`, e.g. `m5v`, `h3b`)
        if n == 3
            && b[0].is_ascii_alphabetic()
            && b[1].is_ascii_digit()
            && b[2].is_ascii_alphabetic()
        {
            return true;
        }
        // UK outward (`aa9a`, `a9a`, `aa99`)
        if n == 4
            && b[0].is_ascii_alphabetic()
            && b[1].is_ascii_alphabetic()
            && b[2].is_ascii_digit()
        {
            return true;
        }
    }
    // Merged UK/CA/NL 6-7 char alphanumeric postcodes (`sw1a1aa`, `m5v3l9`, `1012js`)
    if (6..=7).contains(&n)
        && b.iter().any(|c| c.is_ascii_alphabetic())
        && b.iter().any(|c| c.is_ascii_digit())
        && b.iter().all(|c| c.is_ascii_alphanumeric())
    {
        return true;
    }
    false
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
        // Street suffixes (US + International: DE/FR/ES/PT/IT/NL/PL/TR)
        "street" | "saint" => "st",
        "strasse" | "strase" => "str",
        "avenue" | "av" | "avenida" | "avda" | "avd" => "ave",
        "boulevard" | "boul" | "boulv" | "bd" | "bvd" => "blvd",
        "drive" | "drv" => "dr",
        "road" => "rd",
        "lane" => "ln",
        "place" | "platz" | "plac" => "pl",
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
        "cres" => "crescent",
        "imp" => "impasse",
        "plaza" | "plz" | "piazza" | "pza" | "pzza" => "plz",
        "viale" | "vle" => "viale",
        "corso" | "cso" => "corso",
        "calle" | "cl" => "calle",
        "paseo" | "pso" => "paseo",
        "travessa" | "travesa" | "travesia" | "travessera" | "tv" => "travessa",
        "ulica" => "ul",
        "aleja" => "al",
        "caddesi" => "cad",
        "sokak" | "sokagi" => "sok",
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
        "route" | "rte" => "rt",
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
        "st" | "str" | "ave"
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
            | "close"
            | "aly"
            | "plz"
            | "crescent"
            | "impasse"
            // International street prefixes/types so fake/unmatched street names
            // (`"Rua Asdfghjkl 9712"`, `"Calle Plmoknijb 6345"`) never match bare street types.
            | "rua"
            | "rue"
            | "calle"
            | "via"
            | "viale"
            | "corso"
            | "piazza"
            | "piazzale"
            | "vicolo"
            | "strada"
            | "contrada"
            | "paseo"
            | "carretera"
            | "chemin"
            | "travessa"
            | "estrada"
            | "rodovia"
            | "ul"
            | "ulitsa"
            | "vul"
            | "vulitsia"
            | "vulytsia"
            | "vulytsya"
            | "prospekt"
            | "pereulok"
            | "per"
            | "shosse"
            | "bul"
            | "bulvar"
            | "nab"
            | "naberezhnaya"
            | "ploschad"
            | "ploshchad"
            | "proezd"
            | "alleya"
            | "tupik"
            | "odos"
            | "leof"
            | "leoforos"
            | "plateia"
            | "parodos"
            | "ulica"
            | "aleja"
            | "jalan"
            | "jln"
            | "cad"
            | "caddesi"
            | "sok"
            | "sokak"
            | "sokagi"
            | "allee"
            | "gasse"
            | "strasse"
            | "straat"
            | "gracht"
            | "laan"
            | "plein"
            | "gatan"
            | "gade"
            | "vej"
            | "gatve"
            | "tanav"
            | "iela"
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
        "st" | "str" | "ave"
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
            | "close"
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
            | "off"
            | "suite"
            | "ste"
            | "apt"
            | "unit"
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
    let char_count = norm.chars().count();
    if norm.is_ascii() {
        if char_count < 4 {
            return false;
        }
        if norm.chars().all(|c| c.is_ascii_digit() || c == ' ') {
            return false;
        }
        true
    } else {
        // Non-ASCII scripts (e.g. CJK): require >= 3 characters so 2-char cities (`東京` vs `京都`)
        // never cross-match fuzzily.
        char_count >= 3
    }
}

/// Filter out low-signal / junk OSM or GIS names that pollute TEXSPACE's global attribute space.
pub fn is_junk_attribute(norm: &str) -> bool {
    if norm.is_empty() || norm.chars().count() > 80 {
        return true;
    }
    // Single characters are never useful standalone attributes.
    if norm.chars().count() <= 1 {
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

/// Expand a normalized autocomplete prefix with:
///   1. Canonicalized partial trailing street/directional suffixes (e.g. `"venetia stre"` ->
///      `"venetia st"`, `"holloway roa"` -> `"holloway rd"`, `"soames stree"` -> `"soames st"`),
///      matching stored canonical attributes (`"venetia st"`, `"holloway rd"`).
///   2. Romance street connector variants (`"calle numanc"` -> `"calle de numanc"`,
///      `"rua inverno"` -> `"rua do inverno"` / `"rua da inverno"`).
pub fn expand_autocomplete_prefix_variants(norm_prefix: &str) -> Vec<String> {
    let mut out = Vec::with_capacity(6);
    if norm_prefix.is_empty() {
        return out;
    }
    out.push(norm_prefix.to_string());

    let toks: Vec<&str> = norm_prefix.split_whitespace().collect();
    if toks.len() == 1 && toks[0].len() >= 2 {
        // Incomplete leading compass directionals (`"we"`/`"wes"` -> `"w "`, `"ea"`/`"eas"` ->
        // `"e "`, `"no"`/`"nor"` -> `"n "`, `"so"`/`"sou"` -> `"s "`) and Romance/European
        // street-type prefixes whose canonical form in `ATTR` is shorter/abbreviated!
        const LEADING_PREFIX_TO_CANON: &[(&str, &str, usize)] = &[
            ("north", "n ", 2),
            ("south", "s ", 2),
            ("east", "e ", 2),
            ("west", "w ", 2),
            ("saint", "st ", 3),
            ("mount", "mt ", 3),
            ("avenida", "ave ", 3),
            ("avenue", "ave ", 3),
            ("boulevard", "blvd ", 3),
            ("plaza", "plz ", 3),
            ("piazza", "plz ", 3),
            ("strasse", "str ", 3),
            ("viale", "vle ", 3),
            ("calle", "calle ", 3),
            ("paseo", "paseo ", 3),
            ("carrer", "carrer ", 3),
            ("travessa", "travessa ", 3),
        ];
        let t0 = toks[0];
        for &(full, canon, min_len) in LEADING_PREFIX_TO_CANON {
            if t0.len() >= min_len && full.starts_with(t0) && !canon.starts_with(t0) {
                let cand = canon.to_string();
                if !out.contains(&cand) {
                    out.push(cand);
                }
            }
        }
    }
    if toks.len() >= 2 {
        let last = toks[toks.len() - 1];
        if last.len() >= 2 && toks[0].len() >= 2 {
            const SUFFIX_FULL_TO_CANON: &[(&str, &str)] = &[
                ("street", "st"),
                ("strasse", "str"),
                ("avenue", "ave"),
                ("avenida", "ave"),
                ("boulevard", "blvd"),
                ("drive", "dr"),
                ("road", "rd"),
                ("lane", "ln"),
                ("place", "pl"),
                ("platz", "pl"),
                ("court", "ct"),
                ("circle", "cir"),
                ("terrace", "ter"),
                ("parkway", "pkwy"),
                ("highway", "hwy"),
                ("freeway", "fwy"),
                ("expressway", "expy"),
                ("trail", "trl"),
                ("square", "sq"),
                ("plaza", "plz"),
                ("piazza", "plz"),
                ("alley", "aly"),
            ];
            let head = toks[..toks.len() - 1].join(" ");
            for &(full, canon) in SUFFIX_FULL_TO_CANON {
                if full.starts_with(last) && !canon.starts_with(last) {
                    let cand = format!("{head} {canon}");
                    if !out.contains(&cand) {
                        out.push(cand);
                    }
                }
            }
        }

        // Romance connector insertion when omitted in typed prefixes (`"calle numanc"` -> `"calle de numanc"`).
        let is_connector = matches!(
            toks[1],
            "de" | "del" | "do" | "da" | "dos" | "das" | "du" | "des" | "di" | "d" | "la" | "el"
        );
        if !is_connector {
            let connectors: &[&str] = match toks[0] {
                "calle" | "paseo" | "plz" | "ave" => &["de", "del", "de la"],
                "rua" | "travessa" => &["do", "da", "de"],
                "rue" | "blvd" => &["de", "du", "des", "de la"],
                "via" | "viale" | "corso" => &["di", "del", "della"],
                _ => &[],
            };
            if !connectors.is_empty() {
                let rest = toks[1..].join(" ");
                for &conn in connectors {
                    let cand = format!("{} {} {}", toks[0], conn, rest);
                    if !out.contains(&cand) {
                        out.push(cand);
                    }
                }
            }
        }
    }
    out
}

/// Strip Romance street connector particles right after a Romance street prefix
/// (`"calle de numancia"` -> `"calle numancia"`, `"rua do inverno"` -> `"rua inverno"`).
pub fn strip_romance_street_connectors(norm: &str) -> Option<String> {
    let toks: Vec<&str> = norm.split_whitespace().collect();
    if toks.len() < 3 {
        return None;
    }
    if !matches!(
        toks[0],
        "calle" | "paseo" | "plz" | "ave" | "rua" | "travessa" | "rue" | "blvd" | "via" | "viale" | "corso"
    ) {
        return None;
    }
    let mut skip = 1usize;
    while skip < toks.len()
        && matches!(
            toks[skip],
            "de" | "del" | "do" | "da" | "dos" | "das" | "du" | "des" | "di" | "d" | "la" | "el" | "los" | "las" | "della"
        )
    {
        skip += 1;
    }
    if skip == 1 || skip >= toks.len() {
        return None;
    }
    let mut parts = Vec::with_capacity(toks.len() - skip + 1);
    parts.push(toks[0]);
    parts.extend_from_slice(&toks[skip..]);
    Some(parts.join(" "))
}

/// Split a comma-qualified place typeahead prefix (`"Siracusa, It"` -> `("siracusa", "it")`,
/// `"Cambridge, M"` -> `("cambridge", "m")`, `"Paris, Texas"` -> `("paris", "texas")`)
/// when there is no leading house number.
pub fn split_comma_admin_prefix(raw: &str) -> Option<(String, String)> {
    let idx = raw.rfind(',')?;
    let left = normalize_attribute(raw[..idx].trim());
    let right = normalize_attribute(raw[idx + 1..].trim());
    if left.len() >= 2 && !right.is_empty() {
        Some((left, right))
    } else {
        None
    }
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
            // like `"near market st"` when `"market st"` already exists, while preserving UK/English
            // `"The ..."` street/place names (`"the lanes"`, `"the mall"`, `"the close"`, `"the green"`),
            // French/English `"Place ..."` (`"place de la concorde"`, `"st james place"`), and
            // famous `"... Building"` landmarks (`"empire state building"`, `"san francisco ferry building"`).
            let leading_sw_blocked = is_stopword(&slice[0])
                && !(slice[0] == "the" && slice.len() <= 3)
                && slice[0] != "place";
            let trailing_sw_blocked = is_stopword(&slice[slice.len() - 1])
                && !matches!(slice[slice.len() - 1].as_str(), "building" | "place");
            if slice.len() > 1 && (leading_sw_blocked || trailing_sw_blocked) {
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
    fn zero_padded_ordinals_and_web_shorthand_normalize_cleanly() {
        assert_eq!(normalize_attribute("07Th St & Natoma St"), "7th st natoma st");
        assert_eq!(normalize_attribute("Brannan St and 03Rd St"), "brannan st and 3rd st");
        assert_eq!(normalize_attribute("05Th St and Stevenson St"), "5th st and stevenson st");
        assert_eq!(normalize_attribute("6 Rte d'Aubusson"), "6 rt daubusson");
        assert_eq!(normalize_attribute("19 Imp. du Marchand"), "19 impasse du marchand");
        assert_eq!(normalize_attribute("Avd. Albufera 279"), "ave albufera 279");
        assert_eq!(normalize_attribute("Pl. Defilad 1"), "pl defilad 1");
        assert_eq!(normalize_attribute("Plac Defilad 1"), "pl defilad 1");
        assert_eq!(normalize_attribute("c/Homer 47"), "calle homer 47");
        assert_eq!(normalize_attribute("Carretera francia s/n"), "carretera francia");
        assert_eq!(
            normalize_attribute("270 Atlantic Ave Boston 2110 Estados Unidos"),
            "270 atlantic ave boston 02110 united states"
        );
        assert_eq!(
            normalize_attribute("112-134 River St Hoboken 7030 Estados Unidos"),
            "112 134 river st hoboken 07030 united states"
        );
        assert_eq!(
            normalize_attribute("R. da Prata, 12 São Paulo"),
            "rua da prata 12 sao paulo"
        );
        assert!(expand_autocomplete_prefix_variants("holloway roa").contains(&"holloway rd".to_string()));
        assert!(expand_autocomplete_prefix_variants("venetia stre").contains(&"venetia st".to_string()));
        assert!(expand_autocomplete_prefix_variants("calle numanc").contains(&"calle de numanc".to_string()));
        assert!(expand_autocomplete_prefix_variants("rua inverno").contains(&"rua do inverno".to_string()));
        assert_eq!(
            split_comma_admin_prefix("Siracusa, It"),
            Some(("siracusa".to_string(), "it".to_string()))
        );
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

    #[test]
    fn cjk_and_european_multilingual_normalization() {
        // Japanese hierarchy-aware segmentation (without whitespace!)
        assert_eq!(
            tokenize("東京都渋谷区道玄坂1-2-3"),
            vec!["東京都", "渋谷区", "道玄坂", "1", "2", "3"]
        );
        assert_eq!(tokenize("東京駅"), vec!["東京駅"]);
        // Kyoto Prefecture (`京都府`) must stay intact (`京都府`, not split at `都`)
        assert_eq!(
            tokenize("京都府京都市中京区"),
            vec!["京都府", "京都市", "中京区"]
        );

        // German compound street decompounding & ß -> ss folding
        assert_eq!(normalize_attribute("Friedrichstraße"), "friedrichstrasse");
        let vars = decompound_street_variants("friedrichstrasse");
        assert!(vars.contains(&"friedrich str".to_string()));
        assert!(vars.contains(&"friedrich strasse".to_string()));
        assert_eq!(
            decompound_street_variants("friedrich str"),
            vec!["friedrichstrasse".to_string()]
        );

        // International postal patterns
        assert!(is_international_postal_token("94112"));
        assert!(is_international_postal_token("10115"));
        assert!(is_international_postal_token("110001"));
        assert!(is_international_postal_token("1000001"));
        assert!(is_international_postal_token("01310200"));
        assert!(is_international_postal_token("sw1a"));
        assert!(is_international_postal_token("sw1a1aa"));
        assert!(is_international_postal_token("m5v"));
        assert!(is_international_postal_token("m5v3l9"));
        assert!(!is_international_postal_token("london"));

        // NYC/US bare cardinal street ordinals (without corrupting Saint streets or highways)
        assert_eq!(normalize_attribute("5 AVE"), "5th ave");
        assert_eq!(normalize_attribute("50 ST"), "50th st");
        assert_eq!(normalize_attribute("E 42 ST"), "e 42nd st");
        assert_eq!(normalize_attribute("350 5 Ave, New York"), "350 5th ave new york");
        assert_eq!(normalize_attribute("350 Fifth Avenue"), "350 5th ave");
        assert_eq!(normalize_attribute("5 St Charles Ave"), "5 st charles ave");
        assert_eq!(normalize_attribute("Route 5 Ave"), "rt 5 ave");

        // Multiline international addresses containing non-ASCII characters before `\n`/`\r`/`\t`
        // must never glue adjacent lines together after `deunicode`.
        assert_eq!(
            tokenize("38 Amalienstraße\n80799 München\nGermany"),
            vec!["38", "amalienstrasse", "80799", "munchen", "germany"]
        );
        assert_eq!(
            tokenize("4 Šilo gatvė\r\n14028 Vilniaus rajonas\nLithuania"),
            vec!["4", "silo", "gatve", "14028", "vilniaus", "rajonas", "lithuania"]
        );
        assert_eq!(
            tokenize("12–16 Via Neri di Bicci\n00188 Rome Latium Region\nItaly"),
            vec!["12", "16", "via", "neri", "di", "bicci", "00188", "rome", "latium", "region", "italy"]
        );
        // European UPU/ISO 1- and 2-letter hyphenated postal prefixes must strip cleanly without
        // colliding with directionals (`se`, `s`, `n`), `"no"`, or `"pl"`, while preserving US highways.
        assert_eq!(
            tokenize("Bahnhofstrasse 1, CH-8001 Zürich"),
            vec!["bahnhofstrasse", "1", "8001", "zurich"]
        );
        assert_eq!(
            tokenize("ul. Marszałkowska 10, PL-00-001 Warszawa"),
            vec!["ul", "marszalkowska", "10", "00", "001", "warszawa"]
        );
        assert_eq!(
            tokenize("Kungsgatan 5, SE-111 22 Stockholm"),
            vec!["kungsgatan", "5", "111", "22", "stockholm"]
        );
        assert_eq!(
            tokenize("Karl Johans gate 1, NO-0150 Oslo"),
            vec!["karl", "johans", "gate", "1", "0150", "oslo"]
        );
        assert_eq!(
            tokenize("Damrak 1, NL-1012 LG Amsterdam"),
            vec!["damrak", "1", "1012", "lg", "amsterdam"]
        );
        assert_eq!(tokenize("CA-101 Highway"), vec!["ca", "101", "hwy"]);
    }

    #[test]
    fn html_entity_unescaping_and_cjk_section_normalization() {
        // Double-encoded and single-encoded HTML entities from messy open-data portals.
        assert_eq!(
            normalize_attribute("CALLE NUESTRA SE&amp;Ntilde;ORA DE LUZ 42"),
            "calle nuestra senora de luz 42"
        );
        assert_eq!(
            normalize_attribute("Caf&eacute; Fran&ccedil;ais &amp; Co"),
            "cafe francais co"
        );
        assert_eq!(
            normalize_attribute("Hammersmith (H&amp;C Line) Station"),
            "hammersmith h c line station"
        );

        // Taiwan Arabic road section numbers (`1段`..`10段`) fold to canonical Chinese sections (`一段`..`十段`).
        let tw1 = tokenize("台北市內湖區內湖路1段607號");
        assert!(tw1.contains(&"內湖路".to_string()), "got {tw1:?}");
        assert!(tw1.contains(&"一段".to_string()), "got {tw1:?}");
        assert!(tw1.contains(&"607".to_string()), "got {tw1:?}");

        let tw2 = tokenize("台北市內湖區堤頂大道2段407巷");
        assert!(tw2.contains(&"堤頂大道".to_string()), "got {tw2:?}");
        assert!(tw2.contains(&"二段".to_string()), "got {tw2:?}");
        assert!(tw2.contains(&"407".to_string()), "got {tw2:?}");

        let tw6 = tokenize("民權東路6段180巷");
        assert!(tw6.contains(&"民權東路".to_string()), "got {tw6:?}");
        assert!(tw6.contains(&"六段".to_string()), "got {tw6:?}");
    }

    #[test]
    fn splits_glued_web_tokens_expands_german_str_and_preserves_uk_streets() {
        // Glued digit+Word and CamelCase web tokens split cleanly without harming McDonald/DeKalb/postcodes.
        assert_eq!(tokenize("9Cours Lafayette"), vec!["9", "cours", "lafayette"]);
        assert_eq!(tokenize("12Rue de Rivoli"), vec!["12", "rue", "de", "rivoli"]);
        assert_eq!(
            tokenize("Pass RoadGulfport MS"),
            vec!["pass", "rd", "gulfport", "ms"]
        );
        assert_eq!(
            tokenize("TriquervilleHippodrome"),
            vec!["triquerville", "hippodrome"]
        );
        assert_eq!(
            tokenize("McDonald DeKalb LaSalle MacArthur VanBuren 12B 35b CB24 2012ST 15k1"),
            vec!["mcdonald", "dekalb", "lasalle", "macarthur", "vanburen", "12b", "35b", "cb24", "2012st", "15k1"]
        );

        // German single-token abbreviated compound `*str.` expands to `*strasse` & `* str`.
        let lahn = decompound_street_variants("lahnstr");
        assert!(lahn.contains(&"lahnstrasse".to_string()), "got {lahn:?}");
        assert!(lahn.contains(&"lahn str".to_string()), "got {lahn:?}");
        let haupt = decompound_street_variants("hauptstr");
        assert!(haupt.contains(&"hauptstrasse".to_string()), "got {haupt:?}");

        // UK `"The ..."` and `"* Close"` streets + Florida `"FL"` must be emitted by enumerate_subsequences.
        let uk_toks = tokenize("39 The Lanes Cambridge CB24 5NQ");
        let uk_subs: Vec<String> = enumerate_subsequences(&uk_toks, 4)
            .into_iter()
            .map(|s| s.text)
            .collect();
        assert!(uk_subs.contains(&"the lanes".to_string()), "got {uk_subs:?}");

        let close_toks = tokenize("14 Abbey Close London");
        let close_subs: Vec<String> = enumerate_subsequences(&close_toks, 4)
            .into_iter()
            .map(|s| s.text)
            .collect();
        assert!(close_subs.contains(&"abbey close".to_string()), "got {close_subs:?}");
        assert!(!close_subs.contains(&"close".to_string()), "bare close should stay skipped");

        let fl_toks = tokenize("Plantation FL 33317 US");
        let fl_subs: Vec<String> = enumerate_subsequences(&fl_toks, 4)
            .into_iter()
            .map(|s| s.text)
            .collect();
        assert!(fl_subs.contains(&"fl".to_string()), "FL state code must be emitted: {fl_subs:?}");

        // Polish `XX-YYY PL` postal code + country code must NEVER become `"100th pl"`.
        assert_eq!(
            tokenize("Rynek 16 Tarnów 33-100 PL"),
            vec!["rynek", "16", "tarnow", "33", "100", "pl"]
        );
    }

    #[test]
    fn international_dotted_ordinals_and_trailing_house_ranges_parse() {
        assert_eq!(
            tokenize("P.º de la Castellana, N.º 100, Madrid"),
            vec!["paseo", "de", "la", "castellana", "no", "100", "madrid"]
        );
        let it_toks = tokenize("Via Roma n. 12, Milano");
        assert!(crate::query_parse::is_house_number_adjacent(&it_toks, 3, 0, 2));
        let range_toks = tokenize("Calle Mayor 12-14, Madrid");
        assert!(crate::query_parse::is_house_number_adjacent(&range_toks, 2, 0, 2));
        assert!(crate::query_parse::is_house_number_adjacent(&range_toks, 3, 0, 2));
    }
}
