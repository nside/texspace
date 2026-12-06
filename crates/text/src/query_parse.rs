//! Shared pure-Rust query parsing, structural span filtering, international street/highway/transit
//! aliasing, house-number extraction, and postcode concordance.
//!
//! Single source of truth used by both `texspace-engine` (SQLite) and `texspace-txg` (HTTP-Range / WASM).

use crate::{
    Subsequence, decompound_street_variants, enumerate_subsequences, is_bare_street_affix,
    is_international_postal_token, is_numeric_like, is_stopword, normalize_attribute,
    normalize_housenumber, tokenize,
};

/// Identify token indices enclosed in a mid-query parenthetical note such as
/// `"Hammersmith (H&C Line) Underground Station, London"` or `"Edgware Road (Bakerloo) Underground Station"`.
/// Trailing parentheticals (e.g. `"Paris (TX)"`, `"Portland (OR)"`) are NEVER masked.
pub fn compute_mid_paren_mask(raw_query: &str, tokens: &[String]) -> u64 {
    if !raw_query.contains('(') || !raw_query.contains(')') {
        return 0;
    }
    let mut mask = 0u64;
    let mut search_start = 0usize;
    while let Some(rel_open) = raw_query[search_start..].find('(') {
        let open = search_start + rel_open;
        let Some(rel_close) = raw_query[open + 1..].find(')') else {
            break;
        };
        let close = open + 1 + rel_close;
        let before = &raw_query[..open];
        let inside = &raw_query[open + 1..close];
        let after = raw_query[close + 1..].trim_start_matches(|c: char| {
            c.is_whitespace() || matches!(c, ',' | ';' | '-' | '/')
        });
        if before.chars().any(|c| c.is_alphanumeric())
            && after.chars().any(|c| c.is_alphanumeric())
        {
            let before_toks = tokenize(before);
            let inside_toks = tokenize(inside);
            if !inside_toks.is_empty() && before_toks.len() + inside_toks.len() <= tokens.len() {
                let start = before_toks.len();
                if tokens[start..start + inside_toks.len()] == inside_toks[..] {
                    for idx in start..(start + inside_toks.len()) {
                        if idx < 64 {
                            mask |= 1u64 << idx;
                        }
                    }
                }
            }
        }
        search_start = close + 1;
    }
    mask
}

/// Identify token indices `i` immediately followed by a hard clause separator (`,`, `;`, `\n`)
/// in `raw_query`. Used to prevent cross-clause Frankenstein spans such as `"astana ul"` from
/// `"Астана, ул. Пушкина, 23"` or `"st austin"` from `"123 Main St, Austin"`.
pub fn compute_clause_break_mask(raw_query: &str, tokens: &[String]) -> u64 {
    if !raw_query.contains([',', ';', '\n']) || tokens.len() < 2 {
        return 0;
    }
    let mut mask = 0u64;
    let mut pos = 0usize;
    let parts: Vec<&str> = raw_query.split([',', ';', '\n']).collect();
    for (idx, part) in parts.iter().enumerate() {
        let ptoks = tokenize(part);
        if ptoks.is_empty() {
            continue;
        }
        if pos + ptoks.len() > tokens.len() || tokens[pos..pos + ptoks.len()] != ptoks[..] {
            return 0;
        }
        pos += ptoks.len();
        if idx + 1 < parts.len() && pos > 0 && pos < tokens.len() && (pos - 1) < 64 {
            mask |= 1u64 << (pos - 1);
        }
    }
    mask
}

/// True if a multi-token span crosses a hard clause boundary (`,` / `;` / `\n`) AND either ends
/// with a street-prefix token (beginning the next clause, e.g. `"Astana, ul."` -> `"astana ul"`)
/// or begins with a trailing street-suffix token (ending the prior clause, e.g. `"Main St, Austin"`
/// -> `"st austin"`).
pub fn is_clause_breaking_street_span(
    tokens: &[String],
    start: usize,
    len: usize,
    clause_break_mask: u64,
) -> bool {
    if len < 2 || clause_break_mask == 0 || start + len > tokens.len() {
        return false;
    }
    let mut crosses = false;
    for i in start..(start + len - 1) {
        if i < 64 && (clause_break_mask & (1u64 << i)) != 0 {
            crosses = true;
            break;
        }
    }
    if !crosses {
        return false;
    }
    let first = tokens[start].as_str();
    let last = tokens[start + len - 1].as_str();
    let last_is_prefix_street = matches!(
        last,
        "ul" | "ulitsa"
            | "rue"
            | "via"
            | "viale"
            | "corso"
            | "calle"
            | "rua"
            | "paseo"
            | "impasse"
            | "allee"
            | "chemin"
            | "route"
            | "carretera"
            | "travessa"
            | "prospekt"
            | "pereulok"
            | "shosse"
            | "улица"
            | "ул"
            | "проспект"
            | "пр"
            | "переулок"
            | "пер"
            | "шоссе"
            | "бульвар"
            | "набережная"
    );
    let first_is_suffix_street = matches!(
        first,
        "st" | "rd"
            | "dr"
            | "ln"
            | "ct"
            | "cir"
            | "ter"
            | "pkwy"
            | "fwy"
            | "expy"
            | "trl"
            | "way"
            | "aly"
            | "strasse"
            | "str"
            | "weg"
            | "straat"
            | "laan"
            | "gatan"
            | "vagen"
            | "gatve"
    );
    last_is_prefix_street || first_is_suffix_street
}

/// Enumerate subsequences from `tokens`, excluding `skip_mask`, plus bridged spans skipping
/// mid-query parentheticals (`paren_mask`).
pub fn enumerate_subsequences_with_paren(
    tokens: &[String],
    max_span: usize,
    skip_mask: u64,
    paren_mask: u64,
) -> Vec<Subsequence> {
    let mut subseqs = enumerate_subsequences(tokens, max_span);
    if skip_mask != 0 {
        subseqs.retain(|s| (s.mask & skip_mask) == 0);
    }
    if paren_mask == 0 {
        return subseqs;
    }
    let mut kept_toks: Vec<String> = Vec::with_capacity(tokens.len());
    let mut orig_idx: Vec<usize> = Vec::with_capacity(tokens.len());
    for (i, t) in tokens.iter().enumerate() {
        if i >= 64 || ((skip_mask | paren_mask) & (1u64 << i)) == 0 {
            kept_toks.push(t.clone());
            orig_idx.push(i);
        }
    }
    if kept_toks.is_empty() {
        return subseqs;
    }
    let bridged = enumerate_subsequences(&kept_toks, max_span);
    for b in bridged {
        let first_orig = orig_idx[b.start];
        let last_orig = orig_idx[b.start + b.len - 1];
        if last_orig - first_orig + 1 == b.len {
            continue;
        }
        let mut mask = 0u64;
        for pos in first_orig..=last_orig {
            if pos < 64 && (skip_mask & (1u64 << pos)) == 0 {
                mask |= 1u64 << pos;
            }
        }
        if !subseqs.iter().any(|s| s.text == b.text && s.mask == mask) {
            subseqs.push(Subsequence {
                text: b.text,
                mask,
                start: first_orig,
                len: last_orig - first_orig + 1,
            });
        }
    }
    subseqs
}

/// Generic facility words/phrases that should not stand alone after a proper name
/// (e.g. `"Chalk Farm Underground Station"` should not match `"Underground Station"` globally,
/// and `"Houston Park, Chicago"` should not match a bare `"PARK"` street 1,500 km away).
pub fn is_generic_facility_phrase(norm: &str) -> bool {
    matches!(
        norm,
        "underground station"
            | "london underground station"
            | "subway station"
            | "metro station"
            | "tube station"
            | "train station"
            | "railway station"
            | "rail station"
            | "overground station"
            | "dlr station"
            | "bus station"
            | "tram station"
            | "police station"
            | "fire station"
            | "power station"
            | "international airport"
            | "station"
            | "underground"
            | "railway"
            | "park"
            | "municipal"
            | "school"
            | "elementary school"
            | "middle school"
            | "high school"
            | "primary school"
            | "public school"
    )
}

/// Generic civic/school facility prefixes/acronyms that should NEVER stand alone as a
/// partial AMR when additional proper-name tokens are present in the query (e.g.
/// `"Ecole élémentaire publique Pierre Loti, Bourg-la-Reine"` must not resolve to an
/// unrelated POI literally titled `"Ecole Elémentaire"`).
pub fn is_prefix_generic_facility_phrase(norm: &str) -> bool {
    matches!(
        norm,
        "ecole"
            | "ecole elementaire"
            | "ecole maternelle"
            | "ecole primaire"
            | "ecole elementaire publique"
            | "ecole maternelle publique"
            | "ecole primaire publique"
            | "elementary school"
            | "middle school"
            | "high school"
            | "primary school"
            | "public school"
            | "emef"
            | "emei"
            | "ceip"
            | "centro deportivo"
            | "centro deportivo municipal"
    )
}

pub fn is_directional(tok: &str) -> bool {
    matches!(tok, "n" | "s" | "e" | "w" | "ne" | "nw" | "se" | "sw")
}

pub fn canonical_dir_str(tok: &str) -> Option<&'static str> {
    match tok {
        "n" => Some("n"),
        "s" => Some("s"),
        "e" => Some("e"),
        "w" => Some("w"),
        "ne" => Some("ne"),
        "nw" => Some("nw"),
        "se" => Some("se"),
        "sw" => Some("sw"),
        _ => None,
    }
}

pub fn extract_street_directional(norm: &str) -> Option<&'static str> {
    let mut it = norm.split_whitespace();
    let first = it.next()?;
    let last = it.last()?; // requires >= 2 tokens
    canonical_dir_str(first).or_else(|| canonical_dir_str(last))
}

/// Extract an explicit directional from the street span or 1 token immediately before/after it.
/// Returns `(directional, true_if_outside_span)`.
pub fn extract_query_directional(
    tokens: &[String],
    street_start: usize,
    street_len: usize,
) -> (Option<&'static str>, bool) {
    let end = (street_start + street_len).min(tokens.len());
    let slice = &tokens[street_start..end];
    if slice.len() >= 2 {
        if let Some(d) = canonical_dir_str(&slice[0]) {
            return (Some(d), false);
        }
        if let Some(d) = canonical_dir_str(&slice[slice.len() - 1]) {
            return (Some(d), false);
        }
    }
    if street_start > 0 {
        if let Some(d) = canonical_dir_str(&tokens[street_start - 1]) {
            return (Some(d), true);
        }
    }
    if let Some(after) = tokens.get(end) {
        if let Some(d) = canonical_dir_str(after) {
            return (Some(d), true);
        }
    }
    (None, false)
}

pub fn are_opposite_directionals(a: &str, b: &str) -> bool {
    matches!(
        (a, b),
        ("n", "s")
            | ("s", "n")
            | ("e", "w")
            | ("w", "e")
            | ("ne", "sw")
            | ("sw", "ne")
            | ("nw", "se")
            | ("se", "nw")
    )
}

/// Directional concordance adjustment (`W` vs `E`, `N` vs `S`).
pub fn directional_concordance_adjust(q_dir: Option<&str>, street_dir: Option<&str>) -> f64 {
    match (q_dir, street_dir) {
        (Some(q), Some(s)) if q == s => 0.9,
        (Some(q), Some(s)) if are_opposite_directionals(q, s) => -3.2,
        (Some(_), Some(_)) => -2.0,
        (Some(_), None) => -0.3,
        (None, _) => 0.0,
    }
}

pub fn attr_has_street_suffix(norm: &str) -> bool {
    let toks: Vec<&str> = norm.split_whitespace().collect();
    if toks.len() < 2 {
        return false;
    }
    let first = toks[0];
    let last = toks[toks.len() - 1];
    matches!(
        first,
        "rue" | "ave" | "blvd" | "calle" | "rua" | "via" | "viale" | "corso" | "paseo" | "impasse"
            | "allee" | "chemin" | "route" | "carretera" | "travessa" | "ul" | "ulitsa"
            | "prospekt" | "pereulok" | "shosse" | "улица" | "ул" | "проспект" | "пр"
            | "переулок" | "пер" | "шоссе" | "бульвар" | "набережная"
    ) || matches!(
        last,
        "st" | "ave" | "blvd" | "dr" | "rd" | "ln" | "ct" | "pl" | "cir" | "ter" | "pkwy" | "hwy"
            | "fwy" | "expy" | "trl" | "sq" | "way" | "aly" | "plz" | "strasse" | "str" | "weg"
            | "platz" | "laan" | "straat" | "gracht" | "gatan" | "vagen" | "gatve" | "ulitsa"
            | "prospekt" | "pereulok" | "shosse" | "улица" | "проспект" | "переулок" | "шоссе"
            | "бульвар" | "набережная"
    )
}

/// Swap leading <-> trailing directional (`"w broadway"` <-> `"broadway w"`).
fn directional_swap_variant(norm: &str) -> Option<String> {
    let toks: Vec<&str> = norm.split_whitespace().collect();
    if toks.len() < 2 {
        return None;
    }
    let first = toks[0];
    let last = toks[toks.len() - 1];
    if is_directional(first) && !is_directional(last) {
        let mut reordered = Vec::with_capacity(toks.len());
        reordered.extend_from_slice(&toks[1..]);
        reordered.push(first);
        return Some(reordered.join(" "));
    }
    if is_directional(last) && !is_directional(first) {
        let mut reordered = Vec::with_capacity(toks.len());
        reordered.push(last);
        reordered.extend_from_slice(&toks[..toks.len() - 1]);
        return Some(reordered.join(" "));
    }
    None
}

/// Strip leading Romance street articles (`"calle de la paz"` -> `"calle paz"`).
fn romance_article_strip_variant(norm: &str) -> Option<String> {
    let toks: Vec<&str> = norm.split_whitespace().collect();
    if toks.len() < 3 {
        return None;
    }
    let is_romance_prefix = matches!(
        toks[0],
        "calle" | "ave" | "paseo" | "plz" | "rue" | "blvd" | "impasse" | "via" | "viale"
            | "corso" | "rua" | "travessa" | "allee" | "pl"
    );
    if !is_romance_prefix {
        return None;
    }
    let is_article = |t: &str| {
        matches!(
            t,
            "de" | "del" | "la" | "el" | "los" | "las" | "du" | "des" | "le" | "l" | "d"
                | "da" | "do" | "das" | "dos" | "della" | "delle" | "degli" | "di"
        )
    };
    let mut skip = 1usize;
    while skip < toks.len() && is_article(toks[skip]) {
        skip += 1;
    }
    if skip == 1 || skip >= toks.len() {
        return None;
    }
    let rest = toks[skip..].join(" ");
    if rest.len() < 4 {
        return None;
    }
    Some(format!("{} {rest}", toks[0]))
}

fn expand_intl_abbrev_street_variants(norm: &str, out: &mut Vec<String>) {
    let mut push_u = |v: String| {
        if v != norm && !out.contains(&v) {
            out.push(v);
        }
    };
    const PREFIX_ABBREVS: &[(&str, &str)] = &[
        ("r ", "rua "),
        ("c ", "calle "),
        ("ctra ", "carretera "),
        ("chem ", "chemin "),
        ("rte ", "route "),
        ("vle ", "viale "),
        ("cso ", "corso "),
        ("jl ", "jalan "),
        ("jln ", "jalan "),
    ];
    for &(pfx, full) in PREFIX_ABBREVS {
        if let Some(rest) = norm.strip_prefix(pfx) {
            if rest.len() >= 4 {
                push_u(format!("{full}{rest}"));
            }
        }
    }
    if let Some(stem) = norm.strip_suffix(" wy") {
        if stem.len() >= 3 {
            push_u(format!("{stem} way"));
        }
    }
    if let Some(stem) = norm.strip_suffix(" tpke") {
        if stem.len() >= 3 {
            push_u(format!("{stem} turnpike"));
        }
    } else if let Some(stem) = norm.strip_suffix(" turnpike") {
        if stem.len() >= 3 {
            push_u(format!("{stem} tpke"));
        }
    }
    if let Some(stem) = norm.strip_suffix(" expy") {
        if stem.len() >= 3 {
            push_u(format!("{stem} expressway"));
        }
    }
}

/// Convert US/English cardinal numbered streets (`"42 st"`, `"3 ave"`, `"e 96 st"`, `"bay 40 st"`,
/// `"63 dr"`) to their ordinal form (`"42nd st"`, `"3rd ave"`, `"e 96th st"`, `"bay 40th st"`,
/// `"63rd dr"`) so municipal DOT queries without ordinal suffixes match OSM/Overture streets.
fn cardinal_to_ordinal_street_variant(norm: &str) -> Option<String> {
    let toks: Vec<&str> = norm.split_whitespace().collect();
    if toks.len() < 2 || !attr_has_street_suffix(norm) {
        return None;
    }
    let num_idx = toks.len() - 2;
    let num_tok = toks[num_idx];
    if num_tok.is_empty()
        || num_tok.len() > 3
        || !num_tok.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let n: u32 = num_tok.parse().ok()?;
    if n == 0 || n > 300 {
        return None;
    }
    let ord = match (n % 100, n % 10) {
        (11..=13, _) => "th",
        (_, 1) => "st",
        (_, 2) => "nd",
        (_, 3) => "rd",
        _ => "th",
    };
    let mut out_toks: Vec<String> = toks.iter().map(|s| (*s).to_string()).collect();
    out_toks[num_idx] = format!("{n}{ord}");
    Some(out_toks.join(" "))
}

fn expand_slavic_street_variants(norm: &str, out: &mut Vec<String>) {
    let mut push_u = |v: String| {
        if v != norm && !out.contains(&v) {
            out.push(v);
        }
    };
    const PREFIX_MAP: &[(&str, &[&str], Option<&str>)] = &[
        ("ul ", &[" ulitsa", " ul"], Some("ulitsa ")),
        ("ulitsa ", &[" ulitsa"], None),
        ("sh ", &[" shosse"], Some("shosse ")),
        ("shosse ", &[" shosse"], None),
        ("pr ", &[" prospekt"], Some("prospekt ")),
        ("prospekt ", &[" prospekt"], None),
        ("per ", &[" pereulok"], Some("pereulok ")),
        ("pereulok ", &[" pereulok"], None),
        ("nab ", &[" naberezhnaia"], None),
    ];
    for &(pfx, sufs, full_pfx) in PREFIX_MAP {
        if let Some(rest) = norm.strip_prefix(pfx) {
            if rest.len() >= 4 {
                for &suf in sufs {
                    push_u(format!("{rest}{suf}"));
                }
                if let Some(fp) = full_pfx {
                    push_u(format!("{fp}{rest}"));
                }
            }
        }
    }
    const SUFFIX_MAP: &[(&str, &[&str])] = &[
        (" ulitsa", &["ul ", "ulitsa "]),
        (" shosse", &["sh ", "shosse "]),
        (" prospekt", &["prospekt ", "pr "]),
        (" pereulok", &["per ", "pereulok "]),
    ];
    for &(suf, pfxs) in SUFFIX_MAP {
        if let Some(stem) = norm.strip_suffix(suf) {
            if stem.len() >= 4 {
                for &pfx in pfxs {
                    push_u(format!("{pfx}{stem}"));
                }
            }
        }
    }
}

/// Expand North American highway prefixes (`FM`, `RM`, `SH`, `SR`, `CR`, `US`, `IH`) and
/// divided-roadway travel-direction / frontage-road qualifiers (`NB`, `SB`, `EB`, `WB`, `SVRD`).
pub fn expand_highway_and_roadway_variants(norm: &str, out: &mut Vec<String>) {
    let toks: Vec<&str> = norm.split_whitespace().collect();
    if toks.len() < 2 {
        return;
    }
    let mut push_u = |v: String| {
        if v != norm && !out.contains(&v) {
            out.push(v);
        }
    };

    let mut travel_dir: Option<&'static str> = None;
    let mut has_svrd = false;
    let mut has_hwy_tok = false;
    let mut cleaned: Vec<&str> = Vec::with_capacity(toks.len());
    for &t in &toks {
        match t {
            "nb" | "northbound" => travel_dir = Some("northbound"),
            "sb" | "southbound" => travel_dir = Some("southbound"),
            "eb" | "eastbound" => travel_dir = Some("eastbound"),
            "wb" | "westbound" => travel_dir = Some("westbound"),
            "svrd" => has_svrd = true,
            _ => {
                if t == "hwy" {
                    has_hwy_tok = true;
                }
                cleaned.push(t);
            }
        }
    }

    let mut expanded_bases: Vec<String> = Vec::new();
    let expand_once = |src: &[&str], sr_target: &str| -> (String, bool) {
        let mut buf: Vec<&str> = Vec::with_capacity(src.len() + 3);
        let mut changed = false;
        let mut i = 0;
        while i < src.len() {
            let t = src[i];
            let next_is_num = src
                .get(i + 1)
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
            if next_is_num {
                match t {
                    "fm" => {
                        buf.extend_from_slice(&["farm", "to", "market"]);
                        changed = true;
                        i += 1;
                        continue;
                    }
                    "rm" => {
                        buf.extend_from_slice(&["ranch", "to", "market"]);
                        changed = true;
                        i += 1;
                        continue;
                    }
                    "rr" => {
                        buf.extend_from_slice(&["ranch", "rd"]);
                        changed = true;
                        i += 1;
                        continue;
                    }
                    "sh" => {
                        buf.extend_from_slice(&["state", "hwy"]);
                        changed = true;
                        i += 1;
                        continue;
                    }
                    "sr" => {
                        buf.extend(sr_target.split_whitespace());
                        changed = true;
                        i += 1;
                        continue;
                    }
                    "cr" => {
                        buf.extend_from_slice(&["county", "rd"]);
                        changed = true;
                        i += 1;
                        continue;
                    }
                    "ih" => {
                        buf.push("i");
                        changed = true;
                        i += 1;
                        continue;
                    }
                    "us" => {
                        buf.extend_from_slice(&["united", "states", "hwy", src[i + 1]]);
                        changed = true;
                        i += if src.get(i + 2).copied() == Some("hwy") {
                            3
                        } else {
                            2
                        };
                        continue;
                    }
                    _ => {}
                }
            }
            buf.push(t);
            i += 1;
        }
        (buf.join(" "), changed)
    };

    let (exp1, ch1) = expand_once(&cleaned, "state rt");
    if ch1 {
        expanded_bases.push(exp1.clone());
        if let Some(no_rd) = exp1.strip_suffix(" rd") {
            expanded_bases.push(no_rd.to_string());
        }
        // TX OSM/OA commonly stores `"Farm-to-Market Road 685"` (`"farm to market rd 685"`) and
        // `"Ranch to Market Road 2222"` / `"Ranch Road 2222"` alongside `"Farm to Market 685"`.
        if exp1.contains("farm to market ") && !exp1.contains("farm to market rd ") {
            expanded_bases.push(exp1.replacen("farm to market ", "farm to market rd ", 1));
        }
        if exp1.contains("ranch to market ") && !exp1.contains("ranch to market rd ") {
            expanded_bases.push(exp1.replacen("ranch to market ", "ranch to market rd ", 1));
            expanded_bases.push(exp1.replacen("ranch to market ", "ranch rd ", 1));
        }
        if cleaned.contains(&"rr") && exp1.contains("ranch rd ") {
            expanded_bases.push(exp1.replacen("ranch rd ", "ranch to market rd ", 1));
            expanded_bases.push(exp1.replacen("ranch rd ", "ranch to market ", 1));
        }
        if cleaned.contains(&"sr") {
            let (exp2, _) = expand_once(&cleaned, "state hwy");
            if exp2 != exp1 {
                expanded_bases.push(exp2);
            }
        }
    } else if travel_dir.is_some() || has_svrd {
        expanded_bases.push(cleaned.join(" "));
    }

    for base in &expanded_bases {
        if base.split_whitespace().count() < 2 {
            continue;
        }
        if let Some(td) = travel_dir {
            if has_svrd {
                push_u(format!("{base} service rd {td}"));
                if has_hwy_tok {
                    push_u(format!("{base} hwy service rd {td}"));
                }
            }
            push_u(format!("{base} {td}"));
            push_u(format!("{base} service rd {td}"));
            if has_hwy_tok {
                push_u(format!("{base} hwy service rd {td}"));
            }
            push_u(base.clone());
        } else if has_svrd {
            push_u(format!("{base} service rd"));
            push_u(base.clone());
        } else {
            // Emit base highway FIRST so synthetic divided-highway bounds never evict it.
            push_u(base.clone());
            if let Some(first_tok) = cleaned.first().copied() {
                match first_tok {
                    "e" | "w" => {
                        push_u(format!("{base} eastbound"));
                        push_u(format!("{base} westbound"));
                    }
                    "n" | "s" => {
                        push_u(format!("{base} northbound"));
                        push_u(format!("{base} southbound"));
                    }
                    _ => {}
                }
            }
        }
    }
}

/// Singular/plural stem alias for multi-token street names (`"bee caves rd"` -> `"bee cave rd"`).
fn plural_street_stem_variant(norm: &str) -> Option<String> {
    let toks: Vec<&str> = norm.split_whitespace().collect();
    if toks.len() < 2 || !attr_has_street_suffix(norm) {
        return None;
    }
    let prev = toks[toks.len() - 2];
    if prev.len() >= 4 && prev.ends_with('s') && !prev.ends_with("ss") {
        let mut alt = toks.clone();
        alt[toks.len() - 2] = &prev[..prev.len() - 1];
        return Some(alt.join(" "));
    }
    None
}

/// Structural street aliases co-emitted alongside exact verbatim matches.
pub fn street_coemit_aliases(norm: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(swapped) = directional_swap_variant(norm) {
        out.push(swapped);
    }
    if let Some(stripped) = romance_article_strip_variant(norm) {
        if !out.contains(&stripped) {
            out.push(stripped);
        }
    }
    if let Some(sing) = plural_street_stem_variant(norm) {
        if !out.contains(&sing) {
            out.push(sing);
        }
    }
    if let Some(ord) = cardinal_to_ordinal_street_variant(norm) {
        if !out.contains(&ord) {
            out.push(ord);
        }
    }
    expand_slavic_street_variants(norm, &mut out);
    expand_intl_abbrev_street_variants(norm, &mut out);
    expand_highway_and_roadway_variants(norm, &mut out);
    // Co-emit zero-padded municipal GIS ordinal street alias (`"7th st"` -> `"07th st"`,
    // `"3rd st"` -> `"03rd st"`) so existing indexes containing SF/GIS zero-padded street
    // clouds resolve alongside canonical OSM `"7th Street"` polylines!
    let mut it = norm.split_whitespace();
    if let (Some(t0), Some(t1), None) = (it.next(), it.next(), it.next()) {
        if matches!(
            t0,
            "1st" | "2nd" | "3rd" | "4th" | "5th" | "6th" | "7th" | "8th" | "9th"
        ) && matches!(t1, "st" | "ave")
        {
            let zp = format!("0{t0} {t1}");
            if !out.contains(&zp) {
                out.push(zp);
            }
        }
    }
    out
}

/// Generate batched exact lookup variants for compound geographic names, transit stations,
/// international street suffixes, and merged/split words.
///
/// When `exhaustive_word_splits` is `false` (HTTP Range mode), 1-token word splitting is
/// restricted to known geographic prefixes (`san`, `los`, `el`, ...) to keep Range fetches tight.
pub fn generate_compound_variants(sub: &Subsequence, exhaustive_word_splits: bool) -> Vec<String> {
    let mut out = decompound_street_variants(&sub.text);
    // Split unhyphenated 8-digit Brazilian CEPs (`"04637041"` -> `"04637 041"`) and 7-digit
    // Japanese/Portuguese postcodes (`"1500002"` -> `"150 0002"`, `"2685333"` -> `"2685 333"`).
    if sub.len == 1 && sub.text.bytes().all(|b| b.is_ascii_digit()) {
        if sub.text.len() == 8 {
            let split = format!("{} {}", &sub.text[..5], &sub.text[5..]);
            if !out.contains(&split) {
                out.push(split);
            }
        } else if sub.text.len() == 7 {
            for split in [
                format!("{} {}", &sub.text[..3], &sub.text[3..]),
                format!("{} {}", &sub.text[..4], &sub.text[4..]),
            ] {
                if !out.contains(&split) {
                    out.push(split);
                }
            }
        }
    }
    if sub.len >= 2 {
        for alias in street_coemit_aliases(&sub.text) {
            if !out.contains(&alias) {
                out.push(alias);
            }
        }
        const TRANSIT_SUFFIXES: &[(&str, &[&str])] = &[
            (
                " underground station",
                &[
                    " london underground station",
                    " tube station",
                    " station",
                    " train station",
                    " railway station",
                ],
            ),
            (
                " subway station",
                &[" station", " metro station", " train station"],
            ),
            (
                " metro station",
                &[" station", " subway station", " train station"],
            ),
            (
                " tube station",
                &[
                    " underground station",
                    " london underground station",
                    " station",
                ],
            ),
            (" railway station", &[" station", " train station"]),
            (" train station", &[" station", " railway station"]),
            (
                " overground station",
                &[" station", " railway station", " train station"],
            ),
            (" dlr station", &[" station"]),
        ];
        for &(from_suf, alts) in TRANSIT_SUFFIXES {
            if let Some(stem) = sub.text.strip_suffix(from_suf) {
                if stem.len() >= 3 {
                    if stem.ends_with(" station") && !out.contains(&stem.to_string()) {
                        out.push(stem.to_string());
                    }
                    for &alt in alts {
                        let v = format!("{stem}{alt}");
                        if !out.contains(&v) {
                            out.push(v);
                        }
                    }
                }
            }
        }
        const INTL_SUFFIX_ALIASES: &[(&str, &str)] = &[
            (" gatve", " g"),
            (" g", " gatve"),
            (" prospektas", " pr"),
            (" skersgatvis", " skg"),
            (" plentas", " pl"),
            (" kelias", " kel"),
            (" rajonas", " rajono savivaldybe"),
        ];
        for &(from_suf, to_suf) in INTL_SUFFIX_ALIASES {
            if let Some(stem) = sub.text.strip_suffix(from_suf) {
                if stem.len() >= 3 {
                    let v = format!("{stem}{to_suf}");
                    if !out.contains(&v) {
                        out.push(v);
                    }
                }
            }
        }
    }
    if sub.len == 1
        && sub.text.len() >= 7
        && sub.text.len() <= 24
        && sub.text.bytes().all(|b| b.is_ascii_alphabetic())
    {
        if exhaustive_word_splits {
            for cut in 2..=(sub.text.len() - 3) {
                let v = format!("{} {}", &sub.text[..cut], &sub.text[cut..]);
                if !out.contains(&v) {
                    out.push(v);
                }
            }
        } else {
            const GEO_PREFIXES: &[&str] = &[
                "san", "santa", "saint", "los", "las", "la", "el", "de", "del", "st", "new",
                "old", "fort", "mount", "port", "north", "south", "east", "west", "van", "von",
                "mc", "mac",
            ];
            for &pfx in GEO_PREFIXES {
                if let Some(rest) = sub.text.strip_prefix(pfx) {
                    if rest.len() >= 3 {
                        let v = format!("{pfx} {rest}");
                        if !out.contains(&v) {
                            out.push(v);
                        }
                    }
                }
            }
        }
    } else if (sub.len == 2 || sub.len == 3)
        && sub.text.bytes().all(|b| b.is_ascii_alphabetic() || b == b' ')
        && (exhaustive_word_splits || !attr_has_street_suffix(&sub.text))
    {
        let merged: String = sub.text.chars().filter(|&c| c != ' ').collect();
        if merged.len() >= 6 && merged.len() <= 24 && !out.contains(&merged) {
            out.push(merged);
        }
    }
    // Dutch glued 6-char postcode (`2012st` -> `2012 st`).
    if sub.len == 1 && is_fine_unit_postcode(&sub.text) && sub.text.len() == 6 {
        let b = sub.text.as_bytes();
        if b[0..4].iter().all(|c| c.is_ascii_digit())
            && b[4].is_ascii_alphabetic()
            && b[5].is_ascii_alphabetic()
        {
            let spaced = format!("{} {}", &sub.text[..4], &sub.text[4..]);
            if !out.contains(&spaced) {
                out.push(spaced);
            }
        }
    }
    // Spaced Canadian (`h3b 2y5` -> `h3b2y5`) and Dutch (`1012 js` -> `1012js`) postcodes.
    if let Some(glued) = spaced_fine_postcode_glued(&sub.text) {
        if !out.contains(&glued) {
            out.push(glued);
        }
    }
    out
}

/// If `norm` is a spaced 2-token Canadian (`"h3b 2y5"`) or Dutch (`"1012 js"`) unit postcode,
/// return its compact glued form (`"h3b2y5"`, `"1012js"`). Excludes US/English street suffixes
/// (`st`, `rd`, `dr`, `ln`, `ct`, `pl`, `av`, `ne`, `nw`, `se`, `sw`).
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
            | "kv" | "kvartira" | "pom"
    )
}

pub fn is_house_number_prefix(tokens: &[String], idx: usize) -> bool {
    if matches!(tokens[idx].as_str(), "號" | "号")
        && idx > 0
        && is_numeric_like(&tokens[idx - 1])
    {
        return true;
    }
    matches!(tokens[idx].as_str(), "no" | "nr" | "d")
        && tokens.get(idx + 1).is_some_and(|t| is_numeric_like(t))
}

pub fn is_likely_zip_token(tokens: &[String], idx: usize, tok: &str) -> bool {
    if tok.len() != 5 || !tok.chars().all(|c| c.is_ascii_digit()) {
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
        if idx == 0
            && tok == "one"
            && tokens
                .iter()
                .skip(1)
                .take(4)
                .any(|t| is_bare_street_affix(t))
        {
            out.push((idx, "1".to_string()));
            continue;
        }
        let norm = normalize_housenumber(tok);
        let b = norm.as_bytes();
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
        let leading_val: i64 = norm
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .parse()
            .unwrap_or(0);
        if leading_val <= 0 {
            continue;
        }
        let alpha_cnt = norm.chars().filter(|c| c.is_ascii_alphabetic()).count();
        let mostly_digits = is_numeric_like(&norm)
            || (norm.len() <= 6 && alpha_cnt <= 1)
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
    if tok_idx + 2 != street_start {
        return None;
    }
    let a = tokens.get(tok_idx)?;
    let b = tokens.get(tok_idx + 1)?;
    if !is_numeric_like(a) || !is_numeric_like(b) {
        return None;
    }
    let n1: u32 = a.parse().ok()?;
    let n2: u32 = b.parse().ok()?;
    if n1 > 0 && n2 > n1 && (n2 - n1) <= max_span {
        Some((format!("{n1}-{n2}"), b.clone(), tok_idx + 1))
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
    let end = street_start + street_len;
    if tok_idx + 1 == street_start || tok_idx == end {
        return true;
    }
    if tok_idx == end + 1
        && tokens
            .get(end)
            .is_some_and(|t| matches!(t.as_str(), "no" | "nr" | "d"))
    {
        return true;
    }
    if tok_idx + 2 == street_start
        && tokens.get(tok_idx + 1).is_some_and(|t| {
            is_directional(t.as_str())
                || is_single_unit_letter(t.as_str())
                || is_housenumber_modifier(t.as_str())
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
    if tok_idx + 2 == street_start {
        if let Some(mid) = tokens.get(tok_idx + 1) {
            let hn_pure_digits = !hn.is_empty() && hn.bytes().all(|b| b.is_ascii_digit());
            if (hn_pure_digits && is_single_unit_letter(mid.as_str()))
                || is_housenumber_modifier(mid.as_str())
            {
                return (format!("{hn}{mid}"), 1);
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
                if tokens.len() <= 2
                    || (idx > 0 && (is_trailing || numeric_tok_count >= 2 || next_is_nl_letters))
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
        if qp == &ac {
            return PostcodeConcordance::Exact;
        }
        if qp.len() >= 5 && ac.len() >= 5 && (qp.starts_with(&ac[..5]) || ac.starts_with(&qp[..5]))
        {
            return PostcodeConcordance::Exact;
        }
        if ac.len() == 3 && qp.len() >= 6 && qp.starts_with(&ac) {
            return PostcodeConcordance::Exact;
        }
        if qp.len() == 3 && ac.len() >= 5 && ac.starts_with(qp.as_str()) {
            return PostcodeConcordance::Exact;
        }
    }
    for qp in query_pcs {
        let pfx_len = if ac.bytes().all(|b| b.is_ascii_digit())
            && qp.bytes().all(|b| b.is_ascii_digit())
        {
            if ac.len() == 5 && qp.len() == 5 {
                2
            } else {
                3
            }
        } else {
            3
        };
        if ac.len() >= pfx_len && qp.len() >= pfx_len && ac[..pfx_len] == qp[..pfx_len] {
            return PostcodeConcordance::SamePrefix;
        }
    }
    PostcodeConcordance::Conflict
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

    // Streets (`layer == 9`): normalize GIS zero-padded ordinals, route/highway short forms,
    // divided-roadway base names, directional swaps, and Romance article drops at pack time.
    if layer == 9 {
        let toks: Vec<&str> = norm.split_whitespace().collect();
        if toks.len() >= 2 {
            // 1. Zero-padded GIS ordinal (`"07th st"` -> `"7th st"`).
            if let Some(rest) = toks[0].strip_prefix('0') {
                if matches!(rest, "1st" | "2nd" | "3rd" | "4th" | "5th" | "6th" | "7th" | "8th" | "9th")
                    && toks.len() == 2
                {
                    push_u(format!("{rest} {}", toks[1]));
                }
            }
            // 2. Directional prefix <-> suffix swap (`"w broadway"` <-> `"broadway w"`).
            if let Some(swapped) = directional_swap_variant(norm) {
                push_u(swapped);
            }
            // 3. Romance article strip (`"ave la gavia"` -> `"ave gavia"`).
            if let Some(stripped) = romance_article_strip_variant(norm) {
                push_u(stripped);
            }
            // 4. Singular street stem (`"bee caves rd"` -> `"bee cave rd"`).
            if let Some(sing) = plural_street_stem_variant(norm) {
                push_u(sing);
            }
            // 5. Divided-roadway / frontage base form (`"e united states hwy 290 westbound"` ->
            //    `"e united states hwy 290"`, `"e us hwy 290"`, `"e us 290"`).
            let mut base_toks: Vec<&str> = Vec::with_capacity(toks.len());
            let mut i = 0;
            let mut stripped_bound = false;
            while i < toks.len() {
                let t = toks[i];
                if matches!(
                    t,
                    "northbound" | "southbound" | "eastbound" | "westbound" | "nb" | "sb" | "eb"
                        | "wb" | "svrd"
                ) {
                    stripped_bound = true;
                    i += 1;
                    continue;
                }
                if matches!(t, "service" | "frontage" | "access")
                    && toks.get(i + 1).copied() == Some("rd")
                {
                    stripped_bound = true;
                    i += 2;
                    continue;
                }
                base_toks.push(t);
                i += 1;
            }
            let base = if stripped_bound && base_toks.len() >= 2 {
                let b = base_toks.join(" ");
                push_u(b.clone());
                b
            } else {
                norm.to_string()
            };

            // 6. Bidirectional route/highway short <-> expanded forms at pack time.
            let emit_route_aliases = |src: &str, push: &mut dyn FnMut(String)| {
                let replacements: &[(&str, &[&str])] = &[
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
                    ("state hwy ", &["sh ", "sr "]),
                    ("state rt ", &["sr ", "sh "]),
                    ("county rd ", &["cr "]),
                    ("united states hwy ", &["us hwy ", "us "]),
                    ("us hwy ", &["us ", "united states hwy "]),
                    ("interstate ", &["i ", "ih "]),
                ];
                for &(pat, alts) in replacements {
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
                            if matches!(pat, "united states hwy " | "us hwy ")
                                && after == next_tok
                            {
                                push(format!("{prefix}us {after} hwy"));
                            }
                        }
                    }
                }
                // Short code -> canonical expanded form (`"fm 685"` -> `"farm to market 685"`).
                let stoks: Vec<&str> = src.split_whitespace().collect();
                for idx in 0..stoks.len().saturating_sub(1) {
                    if stoks[idx + 1].bytes().all(|b| b.is_ascii_digit()) {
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
                            for &alt in alts {
                                let v = if pre.is_empty() {
                                    format!("{alt} {post}")
                                } else {
                                    format!("{pre} {alt} {post}")
                                };
                                push(v);
                            }
                            if stoks[idx] == "us" && idx + 2 == stoks.len() {
                                let v = if pre.is_empty() {
                                    format!("us {post} hwy")
                                } else {
                                    format!("{pre} us {post} hwy")
                                };
                                push(v);
                            }
                        }
                    }
                }
            };
            emit_route_aliases(norm, &mut push_u);
            if base != norm {
                emit_route_aliases(&base, &mut push_u);
            }

            // 7. Slavic (Latin & Cyrillic), Baltic, OpenAddresses 2-letter GIS suffixes, and
            //    European Roman-numeral date streets (`"via xxiv maggio"` -> `"via 24 maggio"`)
            //    indexed once at pack time.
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
            // Roman-numeral date streets (`"via xxiv maggio"` -> `"via 24 maggio"`).
            const ROMAN_DAYS: &[(&str, &str)] = &[
                ("iv", "4"), ("vi", "6"), ("vii", "7"), ("viii", "8"), ("ix", "9"),
                ("xi", "11"), ("xii", "12"), ("xiii", "13"), ("xiv", "14"), ("xv", "15"),
                ("xvi", "16"), ("xvii", "17"), ("xviii", "18"), ("xix", "19"), ("xx", "20"),
                ("xxi", "21"), ("xxii", "22"), ("xxiii", "23"), ("xxiv", "24"), ("xxv", "25"),
                ("xxvi", "26"), ("xxvii", "27"), ("xxviii", "28"), ("xxix", "29"), ("xxx", "30"),
                ("xxxi", "31"),
            ];
            if toks.len() >= 3 {
                for (ti, &tok) in toks.iter().enumerate() {
                    if ti > 0 {
                        if let Some(&(_, arabic)) = ROMAN_DAYS.iter().find(|&&(r, _)| r == tok) {
                            let mut alt = toks.clone();
                            alt[ti] = arabic;
                            push_u(alt.join(" "));
                            break;
                        }
                    }
                }
            }
        }
    }

    // Municipalities (`layer == 2..=6`): Lithuanian `"rajono savivaldybe"` -> `"rajonas"`.
    if matches!(layer, 2..=6) {
        if let Some(stem) = norm.strip_suffix(" rajono savivaldybe") {
            if stem.len() >= 3 {
                push_u(format!("{stem} rajonas"));
            }
        }
    }

    // Transit stations, airports, & civic landmarks (`layer == 8 CAMPUS | 10 LANDMARK | 11 VENUE`):
    // index canonical station, airport, and article-stripped forms once at pack time so query-time
    // lookup hits directly in 1 exact ATTR probe.
    if matches!(layer, 8 | 10 | 11) {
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
            (
                " international airport",
                &[" airport", " intl airport"],
            ),
            (
                " intl airport",
                &[" international airport", " airport"],
            ),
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
    }

    out
}

/// Lean query-side input canonicalizations for pure TEXSPACE (`.txg` v3) lookup.
///
/// Only performs input-syntax recovery (postal spacing/hyphenation, cardinal-to-ordinal street
/// numbers, user-typed roadway qualifiers like `svrd wb`, short international prefix abbreviations,
/// single canonical transit base `"<X> station"`, and compound word splits/merges).
/// All route/highway/ordinal/transit/corridor aliases are pre-indexed at pack time.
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
        if sub.text.bytes().all(|b| b.is_ascii_digit()) {
            if sub.text.len() == 8 {
                push_u(
                    format!("{} {}", &sub.text[..5], &sub.text[5..]),
                    0.98,
                    false,
                    true,
                );
            } else if sub.text.len() == 7 {
                push_u(
                    format!("{} {}", &sub.text[..3], &sub.text[3..]),
                    0.98,
                    false,
                    true,
                );
                push_u(
                    format!("{} {}", &sub.text[..4], &sub.text[4..]),
                    0.98,
                    false,
                    true,
                );
            }
        } else if is_fine_unit_postcode(&sub.text) && sub.text.len() == 6 {
            let b = sub.text.as_bytes();
            if b[0..4].iter().all(|c| c.is_ascii_digit())
                && b[4].is_ascii_alphabetic()
                && b[5].is_ascii_alphabetic()
            {
                push_u(
                    format!("{} {}", &sub.text[..4], &sub.text[4..]),
                    0.98,
                    false,
                    true,
                );
            }
        }
    }

    // 2. Germanic decompounding (`"hauptstr"` -> `"hauptstrasse"` / `"haupt str"`).
    for alias in decompound_street_variants(&sub.text) {
        push_u(alias, 0.99, true, true);
    }

    if sub.len >= 2 {
        // 3. Cardinal -> ordinal numbered streets (`"6 ave"` -> `"6th ave"`, `"42 st"` -> `"42nd st"`)
        //    and Romance article stripping (`"calle la gallera"` -> `"calle gallera"`).
        if let Some(ord) = cardinal_to_ordinal_street_variant(&sub.text) {
            push_u(ord, 0.99, true, true);
        }
        if let Some(no_art) = romance_article_strip_variant(&sub.text) {
            push_u(no_art, 0.99, true, true);
        }

        // 4. Strip user-typed roadway travel direction / frontage qualifiers (`"e us 290 svrd wb"`
        //    -> `"e us 290"`) so it hits the pack-time canonical highway attribute in 1 lookup.
        let toks: Vec<&str> = sub.text.split_whitespace().collect();
        let mut stripped: Vec<&str> = Vec::with_capacity(toks.len());
        let mut i = 0;
        let mut removed_qual = false;
        while i < toks.len() {
            let t = toks[i];
            if matches!(
                t,
                "nb" | "sb" | "eb" | "wb" | "northbound" | "southbound" | "eastbound" | "westbound"
                    | "svrd"
            ) {
                removed_qual = true;
                i += 1;
                continue;
            }
            if matches!(t, "service" | "frontage" | "access")
                && toks.get(i + 1).copied() == Some("rd")
            {
                removed_qual = true;
                i += 2;
                continue;
            }
            stripped.push(t);
            i += 1;
        }
        if removed_qual && stripped.len() >= 2 {
            push_u(stripped.join(" "), 0.99, true, true);
        }

        // 5. Short international street prefix/suffix abbreviations in user input (`"r augusta"` ->
        //    `"rua augusta"`, `"c mayor"` -> `"calle mayor"`, `"jl ..."` -> `"jalan ..."`,
        //    Slavic `"ul ..."` -> `"ulitsa ..."` / `"... ulitsa"`, and French/English Montreal
        //    directional endings `"rue ... w"` -> `"rue ... ouest"`).
        let mut intl = Vec::new();
        expand_intl_abbrev_street_variants(&sub.text, &mut intl);
        if sub.text.starts_with("ul ")
            || sub.text.starts_with("pr ")
            || sub.text.starts_with("per ")
            || sub.text.starts_with("sh ")
            || sub.text.starts_with("nab ")
            || sub.text.starts_with("ulitsa ")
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

        // 6. Single canonical transit station base fallback (`"<stem> underground/tube/... station"`
        //    -> `"<stem> station"`), replacing 6-way query-time station fan-out.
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
                    if stem.ends_with(" station") {
                        push_u(stem.to_string(), 0.97, false, true);
                    } else {
                        push_u(format!("{stem} station"), 0.97, false, true);
                    }
                    break;
                }
            }
        }
    }

    // 7. Compound word split/merge boundary recovery (`"sanfrancisco"` <-> `"san francisco"`).
    if sub.len == 1
        && sub.text.len() >= 7
        && sub.text.len() <= 24
        && sub.text.bytes().all(|b| b.is_ascii_alphabetic())
    {
        const GEO_PREFIXES: &[&str] = &[
            "san", "santa", "saint", "los", "las", "la", "el", "de", "del", "st", "new", "old",
            "fort", "mount", "port", "north", "south", "east", "west", "van", "von", "mc", "mac",
        ];
        for &pfx in GEO_PREFIXES {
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
        if merged.len() >= 6 && merged.len() <= 24 {
            push_u(merged, 0.96, false, false);
        }
    }

    out
}

/// Pure, language-agnostic TEXSPACE Section 5.5 focus-scoped entity matcher.
///
/// Evaluates token alignment inside a compact spatial focus using only general structural rules:
///   1. Directional contradiction veto (`E` vs `W`, `N` vs `S`).
///   2. Exact token match (`1.0`), typo/phonetic match (`>= 0.84`), and anchored prefix-abbreviation
///      expansion (`"ch"` -> `"charles"`, `"l"` -> `"louis"`, `"prof"` -> `"professora"`,
///      `"hosp"` -> `"hospital"`) ONLY when anchored by a distinctive content token (`>= 4` chars).
///   3. Order-independent token-set scoring (handles surname swaps & omitted given names without
///      any country- or language-specific word lists).
pub fn score_focus_entity_match(
    query_toks: &[String],
    cand_norm: &str,
    q_dir: Option<&str>,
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
    let dir_bonus = if q_dir.is_some() && q_dir == s_dir {
        0.04
    } else {
        0.0
    };

    // Structural affixes and short grammatical connectors (never distinctive proper nouns).
    let is_struct = |t: &str| {
        is_bare_street_affix(t)
            || is_directional(t)
            || is_stopword(t)
            || matches!(
                t,
                "de" | "du" | "des" | "la" | "le" | "les" | "au" | "aux" | "et" | "en" | "da"
                    | "do" | "dos" | "das" | "di" | "del" | "el" | "los" | "las" | "al" | "am"
                    | "im" | "van" | "von" | "der" | "den" | "und" | "and" | "of" | "the" | "y"
                    | "e" | "d"
            )
    };

    // General non-prefix structural civic/title abbreviations (only applied when anchored by a
    // distinctive content token so bare abbreviations never trigger false matches).
    let is_civic_abbrev = |a: &str, b: &str| -> bool {
        let pair = |x: &str, y: &str| -> bool {
            matches!(
                (x, y),
                ("ctr", "center" | "centre")
                    | ("stn", "station")
                    | ("intl", "international")
                    | ("univ", "university")
                    | ("hosp", "hospital")
                    | ("dr", "doctor" | "doutor" | "docteur")
                    | ("prof", "professor" | "professora" | "professeur")
                    | ("profa", "professora")
                    | ("mt", "mount")
                    | ("ft", "fort")
                    | ("pt", "point" | "port")
                    | ("pk", "park")
                    | ("sq", "square")
                    | ("bldg", "building")
                    | ("dept", "department")
                    | ("natl", "national")
                    | ("meml", "memorial")
                    | ("st", "saint" | "sankt" | "santa" | "santo")
            )
        };
        pair(a, b) || pair(b, a)
    };

    // Bounded Damerau-Levenshtein guard paired with Jaro-Winkler so shared-prefix unrelated words
    // (e.g. `"alderwood"` vs `"allwood"`, `"silverwood"` vs `"silverton"`) never pass as typos,
    // while truncated compound stems (`"hauptstr"` <-> `"hauptstrasse"`) still match cleanly.
    let fuzzy_tok_sim = |qt: &str, ct: &str| -> Option<f64> {
        if qt.len() < 4 || ct.len() < 4 {
            return None;
        }
        let min_len = qt.len().min(ct.len());
        let len_diff = qt.len().abs_diff(ct.len());
        let s = strsim::jaro_winkler(qt, ct);
        // Exact compound stem truncation (e.g. `"hauptstr"` -> `"hauptstrasse"`): requires one
        // token to be an exact prefix of the other (`len >= 6`, tail `<= 5`), never unrelated suffixes.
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
        if len_diff > max_edits {
            return None;
        }
        let ed = strsim::damerau_levenshtein(qt, ct);
        if ed > max_edits {
            return None;
        }
        if s >= 0.86 {
            Some(s)
        } else if s >= 0.82 && crate::phonetic_match(qt, ct) {
            Some(0.86)
        } else {
            None
        }
    };

    // Detect explicit conflicting street-type affixes (`Crescent` vs `Drive`, `Blvd` vs `St`).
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
        && !q_street_affixes
            .iter()
            .any(|qa| c_street_affixes.contains(qa));

    // Pass 1: check whether at least one distinctive content token (`>= 4` chars or CJK) strongly
    // anchors the query to this local candidate entity.
    let mut has_distinctive_anchor = false;
    for qt in query_toks {
        if qt.is_empty() || is_struct(qt) {
            continue;
        }
        let is_cjk = crate::contains_cjk(qt);
        if !is_cjk && qt.len() < 4 {
            continue;
        }
        let anchored = cand_toks
            .iter()
            .any(|&ct| qt == ct || fuzzy_tok_sim(qt, ct).is_some());
        if anchored {
            has_distinctive_anchor = true;
            break;
        }
    }

    // Pass 2: score each query token against its best candidate token (order-independent).
    let mut dist_matched = 0usize;
    let mut dist_total = 0usize;
    let mut abbrev_matched = 0usize;
    let mut abbrev_total = 0usize;
    let mut tok_score_sum = 0.0f64;
    let mut weight_sum = 0.0f64;

    for qt in query_toks {
        if qt.is_empty() {
            continue;
        }
        let struct_tok = is_struct(qt);
        let is_cjk = crate::contains_cjk(qt);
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
            if !struct_tok && has_distinctive_anchor {
                if is_civic_abbrev(qt, ct) {
                    best_t = best_t.max(0.92);
                    continue;
                }
                // Anchored prefix-abbreviation expansion (`"ch"` -> `"charles"`, `"l"` -> `"louis"`,
                // `"prof"` -> `"professora"`, `"hosp"` -> `"hospital"`).
                if qt.len() <= 4 && ct.len() >= qt.len() + 2 && ct.starts_with(qt.as_str()) {
                    best_t = best_t.max(0.90);
                    continue;
                }
                if ct.len() <= 4 && qt.len() >= ct.len() + 2 && qt.starts_with(ct) {
                    best_t = best_t.max(0.88);
                    continue;
                }
                // Recover 1-char UTF-8 replacement/diacritic drop in short proper-noun tokens
                // (`"joo"` -> `"joao"` in `"Rua Joo Brgido"`) when anchored by a long token.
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
        tok_score_sum += best_t * w;
    }

    // Allow 1-edit typos even when street suffixes differ (`"Oakwod Rd"` vs `"Oakwood Ave"`),
    // while keeping bounded Damerau-Levenshtein (`fuzzy_tok_sim`) to reject unrelated fake streets.
    let dist_ok = if dist_total == 0 {
        jw_full >= 0.90
    } else if dist_total <= 2 {
        dist_matched == dist_total
    } else {
        dist_matched * 4 >= dist_total * 3
    };
    let abbrev_ok = abbrev_total == 0 || abbrev_matched == abbrev_total;
    if !dist_ok || !abbrev_ok {
        // If every distinctive content word matched and only an optional middle initial/short
        // token differed (e.g. `"Via G. Garibaldi"` vs `"Via Garibaldi"`), allow high `jw_full`.
        if dist_ok && dist_total > 0 && !conflicting_street_affix && jw_full >= 0.91 {
            return jw_full;
        }
        // Recover compound-word spacing splits (`"bahnhof strasse"` vs `"bahnhofstrasse"`) and
        // strict 1-edit whole-string typos without admitting multi-edit shared-prefix fake names.
        let q_compact: String = q_joined.chars().filter(|c| !c.is_whitespace()).collect();
        let c_compact: String = cand_norm.chars().filter(|c| !c.is_whitespace()).collect();
        let compound_match = q_compact.len() >= 7
            && q_compact.len().abs_diff(c_compact.len()) <= 1
            && strsim::damerau_levenshtein(&q_compact, &c_compact) <= 1;
        return if !conflicting_street_affix && compound_match {
            jw_full.max(0.93)
        } else {
            0.0
        };
    }

    // Check candidate precision so a short query never hijacks a long unrelated entity name.
    let cand_content: Vec<&str> = cand_toks
        .iter()
        .copied()
        .filter(|t| !is_struct(t) && t.len() >= 2)
        .collect();
    if cand_content.len() > query_toks.len() + 3 {
        return 0.0;
    }

    let tok_avg = if weight_sum > 0.0 {
        tok_score_sum / weight_sum
    } else {
        0.0
    };
    let base = if dist_total > 0 && dist_matched == dist_total && !conflicting_street_affix {
        tok_avg.max(jw_full)
    } else {
        tok_avg
    };
    (base + dir_bonus).min(0.99)
}

/// Token-aware fuzzy + initial-expansion + subset-containment scorer for local street rescue.
pub fn score_local_street_rescue(
    query_toks: &[String],
    cand_norm: &str,
    q_dir: Option<&str>,
) -> f64 {
    score_focus_entity_match(query_toks, cand_norm, q_dir)
}

/// True if a 2-token `<3-digit> pl` span is actually a Polish `XX-YYY PL` postcode + country tail.
pub fn is_polish_postcode_pl_tail(tokens: &[String], start: usize, len: usize) -> bool {
    if len != 2 || tokens.get(start + 1).map(|s| s.as_str()) != Some("pl") {
        return false;
    }
    let num = tokens.get(start).map(|s| s.as_str()).unwrap_or("");
    num.len() == 3
        && num.bytes().all(|b| b.is_ascii_digit())
        && start > 0
        && tokens
            .get(start - 1)
            .is_some_and(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Unified structural filter for non-attribute query spans (house numbers, ZIP+4 extensions,
/// `"No. 123"` prefixes, Polish `XX-YYY PL` tails, trailing generic facility phrases).
/// Shared across shard routing and intra-shard lookup so both engines never diverge.
pub fn should_skip_attr_span(
    tokens: &[String],
    start: usize,
    len: usize,
    raw_norm: &str,
) -> bool {
    if is_polish_postcode_pl_tail(tokens, start, len) {
        return true;
    }
    if start > 0 && is_generic_facility_phrase(raw_norm) {
        return true;
    }
    if len < tokens.len() && is_prefix_generic_facility_phrase(raw_norm) {
        return true;
    }
    if len == 2 {
        if let (Some(a), Some(b)) = (tokens.get(start), tokens.get(start + 1)) {
            if matches!(b.as_str(), "號" | "号")
                && !a.is_empty()
                && a.len() <= 4
                && a.bytes().all(|ch| ch.is_ascii_digit())
            {
                return true;
            }
        }
    }
    if len == 1 {
        if let Some(num) = raw_norm.strip_suffix('號').or_else(|| raw_norm.strip_suffix('号')) {
            if !num.is_empty() && num.len() <= 4 && num.bytes().all(|b| b.is_ascii_digit()) {
                return true;
            }
        }
        if matches!(raw_norm, "no" | "nr" | "us")
            && tokens.get(start + 1).is_some_and(|t| {
                !t.is_empty() && t.len() <= 3 && t.bytes().all(|b| b.is_ascii_digit())
            })
        {
            return true;
        }
        if raw_norm.bytes().all(|b| b.is_ascii_digit()) {
            if raw_norm.len() <= 3 {
                return true;
            }
            if raw_norm.len() == 4 {
                if is_zip_plus4_extension(tokens, start) {
                    return true;
                }
                if start == 0
                    && tokens
                        .iter()
                        .skip(1)
                        .take(4)
                        .any(|t| is_bare_street_affix(t))
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Compute merged character-offset `[start, end]` highlight spans in `label` matching query tokens
/// (Unicode/diacritic-aware via `normalize_attribute`).
pub fn compute_highlights(label: &str, query: &str) -> Vec<[usize; 2]> {
    let q_tokens = tokenize(query);
    if q_tokens.is_empty() || label.is_empty() {
        return Vec::new();
    }
    let chars: Vec<char> = label.chars().collect();
    let mut spans: Vec<[usize; 2]> = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i].is_alphanumeric() {
            let start = i;
            while i < chars.len() && chars[i].is_alphanumeric() {
                i += 1;
            }
            let raw: String = chars[start..i].iter().collect();
            let norm = normalize_attribute(&raw);
            for qt in &q_tokens {
                if norm == *qt {
                    spans.push([start, i]);
                    break;
                } else if norm.starts_with(qt.as_str()) {
                    let len = qt.chars().count().min(i - start);
                    if len > 0 {
                        spans.push([start, start + len]);
                        break;
                    }
                }
            }
        } else {
            i += 1;
        }
    }
    let mut merged: Vec<[usize; 2]> = Vec::new();
    for sp in spans {
        if let Some(last) = merged.last_mut() {
            if sp[0] <= last[1]
                || (sp[0] == last[1] + 1 && chars.get(last[1]).is_some_and(|c| *c == ' '))
            {
                last[1] = last[1].max(sp[1]);
                continue;
            }
        }
        merged.push(sp);
    }
    merged
}
