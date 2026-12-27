//! Pack-time entity alias generation (`pack_entity_aliases`) and lean query-time span
//! normalizations (`txg_query_span_normalizations`).

use crate::{Subsequence, decompound_street_variants, is_bare_street_affix, is_stopword};

use super::street::{
    GEO_COMPOUND_PREFIXES, attr_has_street_suffix, cardinal_to_ordinal_street_variant,
    directional_swap_variant, expand_intl_abbrev_street_variants, expand_slavic_street_variants,
    plural_street_stem_variant, push_unhyphenated_postal_splits, romance_article_strip_variant,
    strip_roadway_qualifiers,
};

fn emit_pack_route_aliases(src: &str, push: &mut impl FnMut(String)) {
    const REPLACEMENTS: &[(&str, &[&str])] = &[
        ("farm to market rd ", &["fm ", "farm to market "]),
        ("farm to market ", &["fm ", "farm to market rd "]),
        (
            "ranch to market rd ",
            &["rm ", "rr ", "ranch to market ", "ranch rd "],
        ),
        (
            "ranch to market ",
            &["rm ", "rr ", "ranch to market rd ", "ranch rd "],
        ),
        ("ranch rd ", &["rr ", "rm ", "ranch to market rd "]),
        ("state hwy ", &["sh ", "sr ", "state rt ", "state rd "]),
        ("state rt ", &["sr ", "sh ", "state hwy ", "state rd "]),
        ("state rte ", &["state rt ", "sr ", "sh ", "state hwy ", "state rd "]),
        ("st rt ", &["state rt ", "sr ", "sh ", "state hwy "]),
        ("st rte ", &["state rt ", "sr ", "sh ", "state hwy "]),
        ("state rd ", &["sr ", "state rt ", "state hwy "]),
        ("county rd ", &["cr ", "co rd "]),
        ("co rd ", &["county rd ", "cr "]),
        ("township rd ", &["twp rd ", "tr "]),
        ("twp rd ", &["township rd ", "tr "]),
        ("united states hwy ", &["us hwy ", "us ", "us rt "]),
        ("us hwy ", &["us ", "us rt ", "united states hwy "]),
        ("us rt ", &["us hwy ", "us ", "united states hwy "]),
        ("us rte ", &["us rt ", "us hwy ", "us "]),
        ("interstate ", &["i ", "ih "]),
    ];
    for &(pat, alts) in REPLACEMENTS {
        if let Some(pos) = src.find(pat) {
            let after = &src[pos + pat.len()..];
            let next_tok = after.split_whitespace().next().unwrap_or("");
            if !next_tok.is_empty() && next_tok.bytes().all(|b| b.is_ascii_digit()) {
                let prefix = &src[..pos];
                for &alt in alts {
                    let v = format!("{prefix}{alt}{after}");
                    push(v.clone());
                    if let Some(no_rd) = v.strip_suffix(" rd") {
                        push(no_rd.to_string());
                    }
                }
                if matches!(pat, "united states hwy " | "us hwy ") && after == next_tok {
                    push(format!("{prefix}us {after} hwy"));
                }
            }
        }
    }
    let stoks: Vec<&str> = src.split_whitespace().collect();
    for idx in 0..stoks.len().saturating_sub(1) {
        if !stoks[idx + 1].bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let exp: Option<&[&str]> = match stoks[idx] {
            "fm" => Some(&["farm to market", "farm to market rd"]),
            "rm" => Some(&["ranch to market", "ranch to market rd", "ranch rd"]),
            "rr" => Some(&["ranch rd", "ranch to market", "ranch to market rd"]),
            "sh" => Some(&["state hwy", "state rt"]),
            "sr" => Some(&["state rt", "state hwy"]),
            "cr" => Some(&["county rd"]),
            "ih" => Some(&["interstate", "i"]),
            "i" => Some(&["interstate", "ih"]),
            "us" => Some(&["us hwy", "united states hwy"]),
            _ => None,
        };
        if let Some(alts) = exp {
            let pre = stoks[..idx].join(" ");
            let post = stoks[idx + 1..].join(" ");
            let fmt = |mid: &str| {
                if pre.is_empty() {
                    format!("{mid} {post}")
                } else {
                    format!("{pre} {mid} {post}")
                }
            };
            for &alt in alts {
                push(fmt(alt));
            }
            if stoks[idx] == "us" && idx + 2 == stoks.len() {
                push(if pre.is_empty() {
                    format!("us {post} hwy")
                } else {
                    format!("{pre} us {post} hwy")
                });
            }
        }
    }
}

fn pack_street_aliases(norm: &str, push_u: &mut impl FnMut(String)) {
    let toks: Vec<&str> = norm.split_whitespace().collect();
    if toks.len() < 2 {
        return;
    }
    // 1. Zero-padded GIS ordinal (`"07th st"` -> `"7th st"`).
    if let Some(rest) = toks[0].strip_prefix('0') {
        if matches!(rest, "1st" | "2nd" | "3rd" | "4th" | "5th" | "6th" | "7th" | "8th" | "9th")
            && toks.len() == 2
        {
            push_u(format!("{rest} {}", toks[1]));
        }
    }
    // 2-4. Directional swap, Romance article strip, singular street stem.
    if let Some(swapped) = directional_swap_variant(norm) {
        push_u(swapped);
    }
    if let Some(stripped) = romance_article_strip_variant(norm) {
        push_u(stripped);
    }
    if let Some(sing) = plural_street_stem_variant(norm) {
        push_u(sing);
    }
    // 5. Divided-roadway / frontage base form + bidirectional route/highway forms.
    let base = if let Some(stripped_toks) = strip_roadway_qualifiers(&toks) {
        let b = stripped_toks.join(" ");
        push_u(b.clone());
        b
    } else {
        norm.to_string()
    };
    emit_pack_route_aliases(norm, push_u);
    if base != norm {
        emit_pack_route_aliases(&base, push_u);
    }
    // 6b. Directional-stripped highway aliases (`"hwy 101 n"` -> `"hwy 101"`).
    let has_route_kw = base.split_whitespace().any(|t| {
        matches!(
            t,
            "hwy" | "us" | "sr" | "sh" | "cr" | "fm" | "rm" | "rr" | "rt" | "rte" | "interstate"
        )
    });
    let has_route_num = base
        .split_whitespace()
        .any(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()));
    if has_route_kw && has_route_num {
        if let Some(nodir) = crate::strip_directional_affix(&base) {
            if nodir != base && nodir.split_whitespace().count() >= 2 {
                push_u(nodir.clone());
                emit_pack_route_aliases(&nodir, push_u);
            }
        }
    }
    // 6c. 3-token Romance Surname-First <-> Firstname-Surname swap.
    if toks.len() == 3
        && matches!(
            toks[0],
            "via" | "viale" | "vle" | "corso" | "piazza" | "plz" | "calle" | "ave" | "rue"
                | "blvd" | "rua" | "paseo" | "strada" | "largo" | "vicolo" | "travessa"
        )
        && toks[1].len() >= 4
        && toks[2].len() >= 4
        && toks[1].chars().all(|c| c.is_alphabetic())
        && toks[2].chars().all(|c| c.is_alphabetic())
        && !is_stopword(toks[1])
        && !is_stopword(toks[2])
        && !is_bare_street_affix(toks[1])
        && !is_bare_street_affix(toks[2])
    {
        push_u(format!("{} {} {}", toks[0], toks[2], toks[1]));
    }
    // 7. Slavic (Latin & Cyrillic), Baltic, OpenAddresses 2-letter GIS suffixes, Roman-numeral days.
    let mut slavic = Vec::new();
    expand_slavic_street_variants(norm, &mut slavic);
    for v in slavic {
        push_u(v);
    }
    const CYRILLIC_AFFIXES: &[(&str, &str, &str)] = &[
        ("улица ", " улица", "ул "),
        ("проспект ", " проспект", "пр "),
        ("переулок ", " переулок", "пер "),
        ("шоссе ", " шоссе", "ш "),
        ("бульвар ", " бульвар", "бул "),
        ("набережная ", " набережная", "наб "),
        ("площадь ", " площадь", "пл "),
    ];
    for &(full_pfx, full_suf, short_pfx) in CYRILLIC_AFFIXES {
        if let Some(rest) = norm.strip_prefix(full_pfx) {
            if rest.chars().count() >= 4 {
                push_u(format!("{rest}{full_suf}"));
                push_u(format!("{short_pfx}{rest}"));
            }
        } else if let Some(stem) = norm.strip_suffix(full_suf) {
            if stem.chars().count() >= 4 {
                push_u(format!("{full_pfx}{stem}"));
                push_u(format!("{short_pfx}{stem}"));
            }
        } else if let Some(rest) = norm.strip_prefix(short_pfx) {
            if rest.chars().count() >= 4 {
                push_u(format!("{full_pfx}{rest}"));
                push_u(format!("{rest}{full_suf}"));
            }
        }
    }
    const BALTIC_AND_GIS_SUFFIXES: &[(&str, &str)] = &[
        (" gatve", " g"),
        (" g", " gatve"),
        (" prospektas", " pr"),
        (" skersgatvis", " skg"),
        (" plentas", " pl"),
        (" kelias", " kel"),
        (" bl", " blvd"),
        (" bv", " blvd"),
        (" wy", " way"),
        (" pk", " pkwy"),
        (" py", " pkwy"),
        (" tr", " trl"),
        (" pz", " plz"),
        (" cr", " cir"),
        (" al", " aly"),
        (" av", " ave"),
    ];
    for &(from_suf, to_suf) in BALTIC_AND_GIS_SUFFIXES {
        if let Some(stem) = norm.strip_suffix(from_suf) {
            if stem.len() >= 3 {
                push_u(format!("{stem}{to_suf}"));
            }
        }
    }
    const ROMAN_DAYS: &[(&str, &str)] = &[
        ("iv", "4"), ("vi", "6"), ("vii", "7"), ("viii", "8"), ("ix", "9"),
        ("xi", "11"), ("xii", "12"), ("xiii", "13"), ("xiv", "14"), ("xv", "15"),
        ("xvi", "16"), ("xvii", "17"), ("xviii", "18"), ("xix", "19"), ("xx", "20"),
        ("xxi", "21"), ("xxii", "22"), ("xxiii", "23"), ("xxiv", "24"), ("xxv", "25"),
        ("xxvi", "26"), ("xxvii", "27"), ("xxviii", "28"), ("xxix", "29"), ("xxx", "30"),
        ("xxxi", "31"),
    ];
    if toks.len() >= 3 {
        for (ti, &tok) in toks.iter().enumerate().skip(1) {
            if let Some(&(_, arabic)) = ROMAN_DAYS.iter().find(|&&(r, _)| r == tok) {
                let mut alt = toks.clone();
                alt[ti] = arabic;
                push_u(alt.join(" "));
                break;
            }
        }
    }
}

fn is_generic_venue_stem(s: &str) -> bool {
    s.len() < 3
        || matches!(
            s,
            "the" | "new" | "old" | "one" | "two" | "top" | "pro" | "all" | "our" | "red"
                | "sun" | "big" | "hot" | "fun" | "art" | "pet" | "car" | "bar" | "pub" | "inn"
                | "spa" | "gym" | "med" | "vet" | "eye" | "day" | "way" | "bay" | "oak" | "elm"
                | "fox" | "box" | "cup" | "tea" | "pie" | "oil" | "gas" | "air" | "sea" | "sky"
                | "usa" | "nyc" | "city" | "town" | "main" | "first" | "best" | "good" | "great"
                | "super" | "mini" | "little" | "royal" | "grand" | "golden" | "silver" | "star"
                | "park" | "green" | "blue" | "white" | "black" | "north" | "south" | "east"
                | "west" | "central" | "local" | "urban" | "metro" | "express" | "family"
                | "community" | "village" | "corner" | "plaza" | "center" | "centre" | "square"
                | "street" | "avenue" | "market" | "store" | "shop" | "house" | "home" | "world"
                | "prime" | "fresh" | "happy" | "lucky" | "magic" | "union" | "state"
                | "national" | "american"
        )
}

fn pack_poi_and_venue_aliases(layer: u8, norm: &str, push_u: &mut impl FnMut(String)) {
    const STATION_EQUIVS: &[(&str, &[&str])] = &[
        (" tube station", &[" underground station", " station"]),
        (
            " london underground station",
            &[" underground station", " tube station", " station"],
        ),
        (
            " underground station",
            &[" tube station", " london underground station", " station"],
        ),
        (" subway station", &[" metro station", " station"]),
        (" metro station", &[" subway station", " station"]),
        (" railway station", &[" train station", " station"]),
        (" train station", &[" railway station", " station"]),
        (" overground station", &[" station"]),
        (" dlr station", &[" station"]),
        (" international airport", &[" airport", " intl airport"]),
        (" intl airport", &[" international airport", " airport"]),
        (" regional airport", &[" airport"]),
        (" metropolitan airport", &[" airport"]),
    ];
    for &(suf, alts) in STATION_EQUIVS {
        if let Some(stem) = norm.strip_suffix(suf) {
            if stem.len() >= 3 {
                for &alt in alts {
                    push_u(format!("{stem}{alt}"));
                }
            }
        }
    }
    if let Some(rest) = norm.strip_prefix("the ") {
        if rest.len() >= 6 && rest.contains(' ') {
            push_u(rest.to_string());
        }
    }
    if !matches!(layer, 10 | 11) {
        return;
    }
    if let Some(stem) = norm.strip_suffix(" delicatessen") {
        if stem.len() >= 3 && !is_generic_venue_stem(stem) {
            push_u(format!("{stem} deli"));
        }
    }
    const VENUE_SUFFIX_STRIPS: &[(&str, usize)] = &[
        (" pharmacy", 3),
        (" wholesale club", 3),
        (" wholesale", 3),
        (" supercenter", 4),
        (" neighborhood market", 4),
        (" supermarket", 4),
        (" market", 5),
        (" coffee company", 4),
        (" coffee roasters", 4),
        (" coffeehouse", 4),
        (" coffee house", 4),
        (" coffee", 5),
        (" espresso", 5),
        (" bookstore", 5),
        (" books", 5),
        (" restaurant", 6),
        (" bakery", 6),
        (" boulangerie", 6),
        (" brasserie", 6),
        (" bistro", 6),
        (" steak house", 6),
        (" steakhouse", 6),
        (" pizzeria", 6),
        (" trattoria", 6),
        (" tavern", 6),
        (" diner", 6),
        (" cafe", 6),
        (" grill", 6),
        (" kitchen", 6),
        (" pizza", 6),
        (" burgers", 6),
        (" burger", 6),
    ];
    for &(suf, min_stem_len) in VENUE_SUFFIX_STRIPS {
        if let Some(stem) = norm.strip_suffix(suf) {
            let stem = stem.trim();
            if stem.len() >= min_stem_len && !is_generic_venue_stem(stem) {
                push_u(stem.to_string());
                if let Some(no_the) = stem.strip_prefix("the ") {
                    if no_the.len() >= 6 && no_the.contains(' ') {
                        push_u(no_the.to_string());
                    }
                }
            }
        }
    }
    let vtoks: Vec<&str> = norm.split_whitespace().collect();
    if vtoks.len() >= 3 {
        let last = vtoks[vtoks.len() - 1];
        let prev = vtoks[vtoks.len() - 2];
        if last.bytes().all(|b| b.is_ascii_digit())
            && matches!(prev, "unit" | "store" | "no" | "num" | "number" | "branch")
        {
            let base = vtoks[..vtoks.len() - 2].join(" ");
            if base.len() >= 3 && !is_generic_venue_stem(&base) {
                push_u(base);
            }
        }
    }
}

/// Generate canonical pack-time attribute aliases for an entity so route codes, divided-highway
/// bases, zero-padded GIS ordinals, directional swaps, and transit station variants live in the
/// `.txg` `ATTR` index rather than as speculative query-time fan-out heuristics.
pub fn pack_entity_aliases(layer: u8, norm: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push_u = |s: String| {
        if s.len() >= 2 && s != norm && !out.contains(&s) {
            out.push(s);
        }
    };
    if layer == 9 {
        pack_street_aliases(norm, &mut push_u);
    } else if matches!(layer, 2..=6) {
        if let Some(stem) = norm.strip_suffix(" rajono savivaldybe") {
            if stem.len() >= 3 {
                push_u(format!("{stem} rajonas"));
            }
        }
    } else if matches!(layer, 8 | 10 | 11) {
        pack_poi_and_venue_aliases(layer, norm, &mut push_u);
    }
    out
}

/// Official IATA Resolution 763 Multi-Airport Metropolitan Area Codes and unambiguous ISO/civic
/// territory & metro abbreviations that do not collide with single-hub airport IATA codes or
/// USPS/Canadian 2-letter state/province codes.
pub fn expand_metro_and_territory_code(code: &str) -> &'static [&'static str] {
    match code {
        "nyc" => &["new york city"],
        "tyo" => &["tokyo"],
        "lon" => &["london"],
        "par" => &["paris"],
        "chi" => &["chicago"],
        "was" => &["washington d c", "district of columbia"],
        "yto" => &["toronto"],
        "ymq" => &["montreal"],
        "dtt" => &["detroit"],
        "rom" => &["rome"],
        "mil" => &["milan"],
        "sto" => &["stockholm"],
        "mow" => &["moscow"],
        "bjs" => &["beijing"],
        "sel" => &["seoul"],
        "osa" => &["osaka"],
        "sao" => &["sao paulo"],
        "rio" => &["rio de janeiro"],
        "bue" => &["buenos aires"],
        "rek" => &["reykjavik"],
        "buh" => &["bucharest"],
        "izm" => &["izmir"],
        "tci" => &["tenerife"],
        "hk" => &["hong kong"],
        "cdmx" => &["ciudad de mexico", "mexico city"],
        "dc" => &["district of columbia", "washington d c"],
        "sf" => &["san francisco"],
        "hcmc" => &["ho chi minh city"],
        "uae" => &["united arab emirates"],
        _ => &[],
    }
}

/// Names that may appear in formatted address labels or structured fields for a metro/territory
/// code (broader than [`expand_metro_and_territory_code`] so `"New York"` matches `"NYC"` and
/// `"Washington"` matches `"DC"` during label/component concordance without routing to states).
pub fn metro_code_component_names(code: &str) -> &'static [&'static str] {
    match code {
        "nyc" => &["new york city", "new york"],
        "dc" | "was" => &["district of columbia", "washington d c", "washington"],
        _ => expand_metro_and_territory_code(code),
    }
}

/// Non-lexical metro/territory codes whose target name does not start with `code` and that do not
/// collide with common street-name prefixes (`"par*"`, `"mil*"`, `"sto*"`, `"sel*"`, `"mow*"`).
#[inline]
pub fn is_non_prefix_metro_code(code: &str) -> bool {
    matches!(
        code,
        "nyc" | "tyo" | "yto" | "ymq" | "dtt" | "bjs" | "cdmx" | "hcmc" | "sf" | "hk" | "dc" | "uae"
    )
}

/// Lean query-side input canonicalizations for pure TEXSPACE (`.txg`) lookup.
///
/// Returns `(normalized_lookup, text_score, is_exact, is_coemit)`.
pub fn txg_query_span_normalizations(sub: &Subsequence) -> Vec<(String, f64, bool, bool)> {
    let mut out: Vec<(String, f64, bool, bool)> = Vec::new();
    let mut push_u = |norm: String, score: f64, exact: bool, coemit: bool| {
        if norm.len() >= 2 && norm != sub.text && !out.iter().any(|(s, _, _, _)| s == &norm) {
            out.push((norm, score, exact, coemit));
        }
    };

    // 1. Postal spacing & hyphenation recovery (Brazilian 8-digit, JP/PT 7-digit, Dutch 6-char).
    if sub.len == 1 {
        push_unhyphenated_postal_splits(&sub.text, |s| push_u(s, 0.98, false, true));
    }

    // 2. Germanic decompounding (`"hauptstr"` -> `"hauptstrasse"` / `"haupt str"`).
    for alias in decompound_street_variants(&sub.text) {
        push_u(alias, 0.99, true, true);
    }

    if sub.len >= 2 {
        // 3. Cardinal -> ordinal numbered streets & Romance article stripping.
        if let Some(ord) = cardinal_to_ordinal_street_variant(&sub.text) {
            push_u(ord, 0.99, true, true);
        }
        if let Some(no_art) = romance_article_strip_variant(&sub.text) {
            push_u(no_art, 0.99, true, true);
        }

        // 4. Strip user-typed roadway travel direction / frontage qualifiers.
        let toks: Vec<&str> = sub.text.split_whitespace().collect();
        let stripped_opt = strip_roadway_qualifiers(&toks);
        if let Some(ref stripped) = stripped_opt {
            push_u(stripped.join(" "), 0.99, true, true);
        }

        // 4b. Concise query-side US highway/route normalization.
        let hwy_src = stripped_opt.as_deref().unwrap_or(toks.as_slice());
        if (2..=4).contains(&hwy_src.len()) {
            let last = hwy_src[hwy_src.len() - 1];
            if !last.is_empty() && last.len() <= 4 && last.bytes().all(|b| b.is_ascii_digit()) {
                let alts: &[&str] = match &hwy_src[..hwy_src.len() - 1] {
                    ["state", "rt"] => &["state rte", "sr", "state hwy", "hwy"],
                    ["state", "hwy"] => &["state rt", "state rte", "sr", "hwy"],
                    ["sr"] => &["state rt", "state rte", "state hwy"],
                    ["sh"] => &["state hwy", "state rt", "sr"],
                    ["us", "hwy"] => &["hwy", "us", "united states hwy"],
                    ["us", "rt"] => &["us hwy", "hwy", "us"],
                    ["us"] => &["us hwy", "hwy"],
                    ["county", "rd"] => &["co rd", "cr"],
                    ["co", "rd"] => &["county rd", "cr"],
                    ["cr"] => &["county rd", "co rd"],
                    ["twp", "rd"] => &["township rd"],
                    ["township", "rd"] => &["twp rd"],
                    ["fm"] => &["farm to market", "farm to market rd"],
                    ["rm"] => &["ranch to market", "ranch rd"],
                    _ => &[],
                };
                for &a in alts {
                    push_u(format!("{a} {last}"), 0.99, true, true);
                }
            }
        }

        // 5. Short international prefix abbreviations, Slavic & French directional endings.
        let mut intl = Vec::new();
        expand_intl_abbrev_street_variants(&sub.text, &mut intl);
        if [
            "ul ", "pr ", "per ", "sh ", "nab ", "ulitsa ",
        ]
        .iter()
        .any(|p| sub.text.starts_with(p))
            || sub.text.ends_with(" ulitsa")
            || sub.text.ends_with(" prospekt")
        {
            expand_slavic_street_variants(&sub.text, &mut intl);
        }
        if toks.len() >= 3 && matches!(toks[0], "rue" | "blvd" | "ave" | "chemin") {
            let fr_dir = match toks[toks.len() - 1] {
                "w" => Some("ouest"),
                "e" => Some("est"),
                "n" => Some("nord"),
                "s" => Some("sud"),
                _ => None,
            };
            if let Some(fd) = fr_dir {
                let mut alt = toks.clone();
                let last = alt.len() - 1;
                alt[last] = fd;
                intl.push(alt.join(" "));
            }
        }
        for v in intl {
            push_u(v, 0.99, true, true);
        }

        // 6. Single canonical transit station base fallback (`"<X> underground station"` -> `"<X> station"`).
        const TRANSIT_MODES: &[&str] = &[
            " london underground station",
            " underground station",
            " tube station",
            " subway station",
            " metro station",
            " railway station",
            " train station",
            " overground station",
            " dlr station",
        ];
        for &suf in TRANSIT_MODES {
            if let Some(stem) = sub.text.strip_suffix(suf) {
                if stem.len() >= 3 {
                    let v = if stem.ends_with(" station") {
                        stem.to_string()
                    } else {
                        format!("{stem} station")
                    };
                    push_u(v, 0.97, false, true);
                    break;
                }
            }
        }
    }

    // 7. Compound word split/merge boundary recovery (`"sanfrancisco"` <-> `"san francisco"`).
    if sub.len == 1
        && (7..=24).contains(&sub.text.len())
        && sub.text.bytes().all(|b| b.is_ascii_alphabetic())
    {
        for &pfx in GEO_COMPOUND_PREFIXES {
            if let Some(rest) = sub.text.strip_prefix(pfx) {
                if rest.len() >= 3 {
                    push_u(format!("{pfx} {rest}"), 0.96, false, false);
                }
            }
        }
    } else if (sub.len == 2 || sub.len == 3)
        && sub.text.bytes().all(|b| b.is_ascii_alphabetic() || b == b' ')
        && !attr_has_street_suffix(&sub.text)
    {
        let merged: String = sub.text.chars().filter(|&c| c != ' ').collect();
        if (6..=24).contains(&merged.len()) {
            push_u(merged, 0.96, false, false);
        }
    }

    out
}
