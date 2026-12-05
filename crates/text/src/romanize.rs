//! Automatic deterministic non-Latin-to-Latin romanization & multilingual road-type aliasing.
//!
//! Eliminates dependence on upstream OSM/Overture `name:en` aliases by generating clean Latin
//! forms at both index build time and focus-scoped query time for:
//!   - Chinese Hanzi (`建国门外大街` -> `"jianguomenwai dajie"`, `"jianguomenwai ave"`, `"jianguomenwaidajie"`)
//!   - Japanese Hiragana / Katakana (Hepburn romanization, `しんじゅく` -> `"shinjuku"`, `どうげんざか` -> `"dogenzaka"`)
//!   - Korean Hangul (`강남대로` -> `"gangnamdaero"`, `"gangnam daero"`, `"gangnam blvd"`, `"gangnam ave"`)
//!   - Cyrillic (`Тверская улица` -> `"tverskaya ulitsa"`, `"tverskaya st"`, `"ulitsa tverskaya"`)
//!   - Greek (`Οδός Ερμού` -> `"odos ermou"`, `"ermou st"`, `"ermou"`)
//!   - Arabic, Hebrew, Thai, Devanagari (`שדרות רוטשילד`, `شارع الرشيد`, `ถนนสุขุมวิท`)

use crate::normalize_attribute;
use crate::translit::to_ascii;

/// Fast-path detector: returns `true` only when `s` contains non-Latin script characters
/// (CJK/Hanzi/Kana/Hangul, Cyrillic, Greek, Arabic, Hebrew, Thai, Indic, Georgian, Armenian).
/// Pure ASCII and Latin-extended (French/German/Spanish/Polish/Lithuanian/Vietnamese) return `false`
/// immediately with zero allocations.
#[inline]
pub fn has_non_latin_script(s: &str) -> bool {
    s.chars().any(|c| {
        let u = c as u32;
        (0x0370..=0x05FF).contains(&u) // Greek, Cyrillic, Armenian, Hebrew
            || (0x0600..=0x077F).contains(&u) // Arabic / Syriac
            || (0x0900..=0x10FF).contains(&u) // Indic, Thai, Tibetan, Georgian
            || (0x3040..=0x30FF).contains(&u) // Hiragana / Katakana
            || (0x3400..=0x9FFF).contains(&u) // CJK Unified Ideographs
            || (0xAC00..=0xD7AF).contains(&u) // Hangul Syllables
            || (0xF900..=0xFAFF).contains(&u) // CJK Compatibility Ideographs
    })
}

/// Generate clean normalized Latin romanization variants for a non-Latin place/street name.
/// Returns an empty `Vec` for pure Latin strings.
pub fn romanize_to_latin_variants(raw: &str) -> Vec<String> {
    if !has_non_latin_script(raw) {
        return Vec::new();
    }

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let mut out: Vec<String> = Vec::with_capacity(6);
    let mut push = |cand: String| {
        let norm = normalize_attribute(&cand);
        if norm.len() >= 3
            && norm.is_ascii()
            && norm.bytes().any(|b| b.is_ascii_alphabetic())
            && !out.contains(&norm)
        {
            out.push(norm);
        }
    };

    // 1. Japanese Hiragana / Katakana Hepburn romanization (more accurate than `deunicode` for Kana).
    if has_japanese_kana(trimmed) {
        let hepburn = romanize_japanese_kana(trimmed);
        if !hepburn.is_empty() {
            push(hepburn.clone());
            // Strip Japanese street suffix `-dori` / `dori` / `-cho` variants
            if let Some(stem) = hepburn.strip_suffix("dori").or_else(|| hepburn.strip_suffix(" dori")) {
                let st = stem.trim();
                if st.len() >= 3 {
                    push(format!("{st} dori"));
                    push(format!("{st} st"));
                    push(format!("{st} ave"));
                }
            }
        }
    }

    // 2. Chinese Hanzi Pinyin stem-joining & road/landmark suffix translation.
    if has_hanzi(trimmed) && !has_japanese_kana(trimmed) {
        const CN_SUFFIXES: &[(&str, &[&str])] = &[
            ("大街", &["dajie", "ave", "st"]),
            ("大道", &["dadao", "blvd", "ave"]),
            ("公路", &["gonglu", "hwy", "rd"]),
            ("胡同", &["hutong", "ln", "alley"]),
            ("广场", &["guangchang", "square", "plaza"]),
            ("廣場", &["guangchang", "square", "plaza"]),
            ("公园", &["gongyuan", "park"]),
            ("公園", &["gongyuan", "park"]),
            ("大厦", &["dasha", "building", "tower"]),
            ("大廈", &["dasha", "building", "tower"]),
            ("路", &["lu", "rd"]),
            ("街", &["jie", "st"]),
            ("巷", &["xiang", "ln"]),
            ("弄", &["nong", "ln"]),
            ("桥", &["qiao", "bridge"]),
            ("橋", &["qiao", "bridge"]),
            ("站", &["zhan", "station"]),
        ];
        let mut matched_cn_suffix = false;
        for &(suf, aliases) in CN_SUFFIXES {
            if let Some(stem_raw) = trimmed.strip_suffix(suf) {
                let stem_raw = stem_raw.trim();
                if !stem_raw.is_empty() {
                    let stem_joined = join_pinyin_syllables(stem_raw);
                    if stem_joined.len() >= 2 {
                        matched_cn_suffix = true;
                        for &al in aliases {
                            push(format!("{stem_joined} {al}"));
                        }
                        push(format!("{stem_joined}{}", aliases[0]));
                        // Also handle trailing cardinal direction inside stem (`南京东路` -> `nanjing e rd`, `e nanjing rd`)
                        for &(dir_ch, dir_en) in &[("东", "e"), ("東", "e"), ("西", "w"), ("南", "s"), ("北", "n"), ("中", "")] {
                            if let Some(base_raw) = stem_raw.strip_suffix(dir_ch) {
                                let base_joined = join_pinyin_syllables(base_raw);
                                if base_joined.len() >= 2 && !dir_en.is_empty() {
                                    push(format!("{dir_en} {base_joined} {}", aliases[1]));
                                    push(format!("{base_joined} {dir_en} {}", aliases[1]));
                                }
                            }
                        }
                    }
                    break;
                }
            }
        }
        let full_joined = join_pinyin_syllables(trimmed);
        if !matched_cn_suffix || !full_joined.is_empty() {
            push(full_joined);
        }
    }

    // 3. Korean Hangul Revised Romanization + road suffix splitting (`강남대로`, `테헤란로`, `종로`).
    if has_hangul(trimmed) {
        const KR_SUFFIXES: &[(&str, &[&str])] = &[
            ("대로", &["daero", "blvd", "ave"]),
            ("로", &["ro", "rd"]),
            ("길", &["gil", "st", "ln"]),
            ("역", &["yeok", "station"]),
            ("구", &["gu"]),
            ("동", &["dong"]),
        ];
        for &(suf, aliases) in KR_SUFFIXES {
            if let Some(stem_raw) = trimmed.strip_suffix(suf) {
                let stem_raw = stem_raw.trim();
                if !stem_raw.is_empty() {
                    let stem = clean_deunicode_joined(stem_raw);
                    if stem.len() >= 2 {
                        for &al in aliases {
                            push(format!("{stem} {al}"));
                        }
                        push(format!("{stem}{}", aliases[0]));
                    }
                    break;
                }
            }
        }
        let full_kr = clean_deunicode_spaced(trimmed);
        push(full_kr);
    }

    // 4. General `deunicode` transliteration (Cyrillic, Greek, Hebrew, Arabic, Thai, Indic, etc.)
    //    plus Cyrillic/Greek/Hebrew/Arabic road-type translations & spelling equivalences.
    let base_lat = clean_deunicode_spaced(trimmed);
    if !base_lat.is_empty() {
        push(base_lat.clone());

        if has_cyrillic(trimmed) {
            let cyr = normalize_cyrillic_latin(&base_lat);
            push(cyr.clone());
            emit_european_road_aliases(
                &cyr,
                &[
                    ("ulitsa", &["ul", "st"]),
                    ("ul", &["ulitsa", "st"]),
                    ("prospekt", &["pr", "ave"]),
                    ("pereulok", &["per", "ln"]),
                    ("bulvar", &["blvd"]),
                    ("ploshchad", &["pl", "square"]),
                    ("shosse", &["hwy"]),
                    ("naberezhnaya", &["embankment"]),
                    ("proezd", &["dr"]),
                ],
                &mut push,
            );
        } else if has_greek(trimmed) {
            emit_european_road_aliases(
                &base_lat,
                &[
                    ("odos", &["st"]),
                    ("leoforos", &["ave", "blvd"]),
                    ("plateia", &["square", "pl"]),
                ],
                &mut push,
            );
        } else if has_hebrew_or_arabic(trimmed) {
            emit_european_road_aliases(
                &base_lat,
                &[
                    ("sderot", &["blvd", "ave"]),
                    ("rehov", &["st"]),
                    ("rechov", &["st"]),
                    ("sharia", &["st"]),
                    ("shari", &["st"]),
                    ("tariq", &["rd"]),
                ],
                &mut push,
            );
        } else if has_thai(trimmed) {
            emit_european_road_aliases(
                &base_lat,
                &[("thanon", &["rd", "st"]), ("soi", &["ln", "alley"])],
                &mut push,
            );
        }
    }

    out
}

fn emit_european_road_aliases(
    lat: &str,
    mappings: &[(&str, &[&str])],
    push: &mut impl FnMut(String),
) {
    let toks: Vec<&str> = lat.split_whitespace().collect();
    if toks.len() < 2 {
        return;
    }
    let first = toks[0];
    let last = *toks.last().unwrap();
    for &(native, aliases) in mappings {
        if first == native {
            let rest = toks[1..].join(" ");
            if rest.len() >= 3 {
                push(rest.clone());
                for &al in aliases {
                    push(format!("{rest} {al}"));
                    push(format!("{al} {rest}"));
                }
                push(format!("{rest} {native}"));
            }
            return;
        }
        if last == native {
            let rest = toks[..toks.len() - 1].join(" ");
            if rest.len() >= 3 {
                push(rest.clone());
                for &al in aliases {
                    push(format!("{rest} {al}"));
                }
                push(format!("{native} {rest}"));
            }
            return;
        }
    }
}

/// Normalize Russian/Slavic `deunicode` quirks (`tverskaia` -> `tverskaya`, `nevskii` -> `nevsky`,
/// `shch` / soft signs) into standard English map romanization.
fn normalize_cyrillic_latin(lat: &str) -> String {
    lat.split_whitespace()
        .map(|tok| {
            let t = tok.replace('\'', "");
            if let Some(stem) = t.strip_suffix("skaia") {
                format!("{stem}skaya")
            } else if let Some(stem) = t.strip_suffix("naia") {
                format!("{stem}naya")
            } else if let Some(stem) = t.strip_suffix("ia") {
                if stem.len() >= 3 {
                    format!("{stem}ya")
                } else {
                    t
                }
            } else if let Some(stem) = t.strip_suffix("skii") {
                format!("{stem}sky")
            } else if let Some(stem) = t.strip_suffix("ii") {
                if stem.len() >= 3 {
                    format!("{stem}y")
                } else {
                    t
                }
            } else {
                t
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn join_pinyin_syllables(raw: &str) -> String {
    let dec = to_ascii(raw);
    let mut out = String::with_capacity(dec.len());
    for ch in dec.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        }
    }
    out
}

fn clean_deunicode_joined(raw: &str) -> String {
    let dec = to_ascii(raw);
    let mut out = String::with_capacity(dec.len());
    for ch in dec.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        }
    }
    out
}

fn clean_deunicode_spaced(raw: &str) -> String {
    let dec = to_ascii(raw);
    let mut out = String::with_capacity(dec.len());
    let mut prev_space = true;
    for ch in dec.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim().to_string()
}

fn has_hanzi(s: &str) -> bool {
    s.chars().any(|c| {
        let u = c as u32;
        (0x3400..=0x9FFF).contains(&u) || (0xF900..=0xFAFF).contains(&u)
    })
}

fn has_japanese_kana(s: &str) -> bool {
    s.chars().any(|c| {
        let u = c as u32;
        (0x3040..=0x30FF).contains(&u)
    })
}

fn has_hangul(s: &str) -> bool {
    s.chars()
        .any(|c| (0xAC00..=0xD7AF).contains(&(c as u32)))
}

fn has_cyrillic(s: &str) -> bool {
    s.chars()
        .any(|c| (0x0400..=0x052F).contains(&(c as u32)))
}

fn has_greek(s: &str) -> bool {
    s.chars()
        .any(|c| (0x0370..=0x03FF).contains(&(c as u32)))
}

fn has_hebrew_or_arabic(s: &str) -> bool {
    s.chars().any(|c| {
        let u = c as u32;
        (0x0590..=0x06FF).contains(&u)
    })
}

fn has_thai(s: &str) -> bool {
    s.chars()
        .any(|c| (0x0E00..=0x0E7F).contains(&(c as u32)))
}

/// Normalize Katakana (`ァ..ン`) to Hiragana (`ぁ..ん`) for unified Hepburn table lookup.
fn to_hiragana(c: char) -> char {
    let u = c as u32;
    if (0x30A1..=0x30F6).contains(&u) {
        char::from_u32(u - 0x60).unwrap_or(c)
    } else {
        c
    }
}

fn hepburn_digraph(a: char, b: char) -> Option<&'static str> {
    match (a, b) {
        ('き', 'ゃ') => Some("kya"), ('き', 'ゅ') => Some("kyu"), ('き', 'ょ') => Some("kyo"),
        ('し', 'ゃ') => Some("sha"), ('し', 'ゅ') => Some("shu"), ('し', 'ょ') => Some("sho"),
        ('ち', 'ゃ') => Some("cha"), ('ち', 'ゅ') => Some("chu"), ('ち', 'ょ') => Some("cho"),
        ('に', 'ゃ') => Some("nya"), ('に', 'ゅ') => Some("nyu"), ('に', 'ょ') => Some("nyo"),
        ('ひ', 'ゃ') => Some("hya"), ('ひ', 'ゅ') => Some("hyu"), ('ひ', 'ょ') => Some("hyo"),
        ('み', 'ゃ') => Some("mya"), ('み', 'ゅ') => Some("myu"), ('み', 'ょ') => Some("myo"),
        ('り', 'ゃ') => Some("rya"), ('り', 'ゅ') => Some("ryu"), ('り', 'ょ') => Some("ryo"),
        ('ぎ', 'ゃ') => Some("gya"), ('ぎ', 'ゅ') => Some("gyu"), ('ぎ', 'ょ') => Some("gyo"),
        ('じ', 'ゃ') => Some("ja"),  ('じ', 'ゅ') => Some("ju"),  ('じ', 'ょ') => Some("jo"),
        ('び', 'ゃ') => Some("bya"), ('び', 'ゅ') => Some("byu"), ('び', 'ょ') => Some("byo"),
        ('ぴ', 'ゃ') => Some("pya"), ('ぴ', 'ゅ') => Some("pyu"), ('ぴ', 'ょ') => Some("pyo"),
        _ => None,
    }
}

fn hepburn_monograph(c: char) -> Option<&'static str> {
    match c {
        'あ' => Some("a"), 'い' => Some("i"), 'う' => Some("u"), 'え' => Some("e"), 'お' => Some("o"),
        'か' => Some("ka"), 'き' => Some("ki"), 'く' => Some("ku"), 'け' => Some("ke"), 'こ' => Some("ko"),
        'さ' => Some("sa"), 'し' => Some("shi"), 'す' => Some("su"), 'せ' => Some("se"), 'そ' => Some("so"),
        'た' => Some("ta"), 'ち' => Some("chi"), 'つ' => Some("tsu"), 'て' => Some("te"), 'と' => Some("to"),
        'な' => Some("na"), 'に' => Some("ni"), 'ぬ' => Some("nu"), 'ね' => Some("ne"), 'の' => Some("no"),
        'は' => Some("ha"), 'ひ' => Some("hi"), 'ふ' => Some("fu"), 'へ' => Some("he"), 'ほ' => Some("ho"),
        'ま' => Some("ma"), 'み' => Some("mi"), 'む' => Some("mu"), 'め' => Some("me"), 'も' => Some("mo"),
        'や' => Some("ya"), 'ゆ' => Some("yu"), 'よ' => Some("yo"),
        'ら' => Some("ra"), 'り' => Some("ri"), 'る' => Some("ru"), 'れ' => Some("re"), 'ろ' => Some("ro"),
        'わ' => Some("wa"), 'を' => Some("o"), 'ん' => Some("n"),
        'が' => Some("ga"), 'ぎ' => Some("gi"), 'ぐ' => Some("gu"), 'げ' => Some("ge"), 'ご' => Some("go"),
        'ざ' => Some("za"), 'じ' => Some("ji"), 'ず' => Some("zu"), 'ぜ' => Some("ze"), 'ぞ' => Some("zo"),
        'だ' => Some("da"), 'ぢ' => Some("ji"), 'づ' => Some("zu"), 'で' => Some("de"), 'ど' => Some("do"),
        'ば' => Some("ba"), 'び' => Some("bi"), 'ぶ' => Some("bu"), 'べ' => Some("be"), 'ぼ' => Some("bo"),
        'ぱ' => Some("pa"), 'ぴ' => Some("pi"), 'ぷ' => Some("pu"), 'ぺ' => Some("pe"), 'ぽ' => Some("po"),
        'ぁ' => Some("a"), 'ぃ' => Some("i"), 'ぅ' => Some("u"), 'ぇ' => Some("e"), 'ぉ' => Some("o"),
        _ => None,
    }
}

fn romanize_japanese_kana(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len() * 2);
    let mut double_next = false;
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch == 'ー' {
            // Prolonged sound mark in Katakana: skip (standard Hepburn maps e.g. ラーメン -> ramen).
            i += 1;
            continue;
        }
        let h = to_hiragana(ch);
        if h == 'っ' {
            double_next = true;
            i += 1;
            continue;
        }
        if i + 1 < chars.len() {
            let h2 = to_hiragana(chars[i + 1]);
            if let Some(syl) = hepburn_digraph(h, h2) {
                if double_next {
                    if let Some(first_c) = syl.chars().next() {
                        out.push(first_c);
                    }
                    double_next = false;
                }
                out.push_str(syl);
                i += 2;
                continue;
            }
        }
        if let Some(syl) = hepburn_monograph(h) {
            if double_next {
                if let Some(first_c) = syl.chars().next() {
                    out.push(first_c);
                }
                double_next = false;
            }
            out.push_str(syl);
        } else if ch.is_ascii_alphanumeric() {
            double_next = false;
            out.push(ch.to_ascii_lowercase());
        } else if ch.is_whitespace() || ch == '-' || ch == '・' {
            double_next = false;
            if !out.ends_with(' ') {
                out.push(' ');
            }
        } else {
            double_next = false;
            let dec = to_ascii(&ch.to_string());
            for dc in dec.chars() {
                if dc.is_ascii_alphanumeric() {
                    out.push(dc.to_ascii_lowercase());
                }
            }
        }
        i += 1;
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_path_skips_latin_and_detects_non_latin() {
        assert!(!has_non_latin_script("4865 Mission St, San Francisco"));
        assert!(!has_non_latin_script("20 bis avenue Raymond Bergougnan, Émile Zola"));
        assert!(!has_non_latin_script("Friedrichstraße 38, München"));
        assert!(!has_non_latin_script("4 Šilo gatvė, Vilniaus"));
        assert!(has_non_latin_script("建国门外大街"));
        assert!(has_non_latin_script("Тверская улица"));
        assert!(has_non_latin_script("강남대로"));
        assert!(has_non_latin_script("Οδός Ερμού"));
        assert!(has_non_latin_script("しんじゅく"));
        assert!(has_non_latin_script("שדרות רוטשילד"));
    }

    #[test]
    fn romanizes_chinese_japanese_korean_cyrillic_and_greek_streets() {
        let cn = romanize_to_latin_variants("建国门外大街");
        assert!(cn.contains(&"jianguomenwai dajie".to_string()), "cn={cn:?}");
        assert!(cn.contains(&"jianguomenwai ave".to_string()), "cn={cn:?}");
        assert!(cn.contains(&"jianguomenwai st".to_string()), "cn={cn:?}");

        let wfj = romanize_to_latin_variants("王府井大街");
        assert!(wfj.contains(&"wangfujing dajie".to_string()), "wfj={wfj:?}");
        assert!(wfj.contains(&"wangfujing st".to_string()), "wfj={wfj:?}");

        let jp = romanize_to_latin_variants("しんじゅく");
        assert!(jp.contains(&"shinjuku".to_string()), "jp={jp:?}");
        let jp_kat = romanize_to_latin_variants("シブヤ");
        assert!(jp_kat.contains(&"shibuya".to_string()), "jp_kat={jp_kat:?}");
        let jp_sokuon = romanize_to_latin_variants("ろっぽんぎ");
        assert!(jp_sokuon.contains(&"roppongi".to_string()), "jp_sokuon={jp_sokuon:?}");

        let kr = romanize_to_latin_variants("강남대로");
        assert!(kr.contains(&"gangnam daero".to_string()), "kr={kr:?}");
        assert!(kr.contains(&"gangnam blvd".to_string()), "kr={kr:?}");

        let ru = romanize_to_latin_variants("Тверская улица");
        assert!(ru.contains(&"tverskaya ulitsa".to_string()), "ru={ru:?}");
        assert!(ru.contains(&"tverskaya st".to_string()), "ru={ru:?}");

        let nev = romanize_to_latin_variants("Невский проспект");
        assert!(nev.contains(&"nevsky prospekt".to_string()), "nev={nev:?}");
        assert!(nev.contains(&"nevsky ave".to_string()), "nev={nev:?}");

        let gr = romanize_to_latin_variants("Οδός Ερμού");
        assert!(gr.contains(&"odos ermou".to_string()), "gr={gr:?}");
        assert!(gr.contains(&"ermou st".to_string()), "gr={gr:?}");
    }
}
