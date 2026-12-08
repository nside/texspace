//! Street suffix detection, international/Slavic/highway expansions, and compound word variants.

use crate::{Subsequence, decompound_street_variants};

use super::house::{is_fine_unit_postcode, spaced_fine_postcode_glued};
use super::is_directional;

pub(super) const GEO_COMPOUND_PREFIXES: &[&str] = &[
    "san", "santa", "saint", "los", "las", "la", "el", "de", "del", "st", "new", "old", "fort",
    "mount", "port", "north", "south", "east", "west", "van", "von", "mc", "mac",
];

/// Strip divided-roadway travel-direction & frontage-road qualifiers (`nb`/`sb`/`eb`/`wb`,
/// `northbound`..`westbound`, `svrd`, `service|frontage|access rd`).
/// Returns `Some(stripped_tokens)` only when at least one qualifier was removed and `>= 2` tokens remain.
pub(super) fn strip_roadway_qualifiers<'a>(toks: &[&'a str]) -> Option<Vec<&'a str>> {
    let mut stripped: Vec<&'a str> = Vec::with_capacity(toks.len());
    let mut i = 0;
    let mut removed = false;
    while i < toks.len() {
        let t = toks[i];
        if matches!(
            t,
            "nb" | "sb" | "eb" | "wb" | "northbound" | "southbound" | "eastbound" | "westbound"
                | "svrd"
        ) {
            removed = true;
            i += 1;
            continue;
        }
        if matches!(t, "service" | "frontage" | "access") && toks.get(i + 1).copied() == Some("rd")
        {
            removed = true;
            i += 2;
            continue;
        }
        stripped.push(t);
        i += 1;
    }
    (removed && stripped.len() >= 2).then_some(stripped)
}

/// Emit spaced postal recovery variants for unhyphenated 8-digit (BR), 7-digit (JP/PT), and
/// 6-char Dutch (`2012st` -> `2012 st`) single-token postcodes.
pub(super) fn push_unhyphenated_postal_splits(
    text: &str,
    mut push: impl FnMut(String),
) {
    if text.bytes().all(|b| b.is_ascii_digit()) {
        if text.len() == 8 {
            push(format!("{} {}", &text[..5], &text[5..]));
        } else if text.len() == 7 {
            push(format!("{} {}", &text[..3], &text[3..]));
            push(format!("{} {}", &text[..4], &text[4..]));
        }
    } else if is_fine_unit_postcode(text) && text.len() == 6 {
        let b = text.as_bytes();
        if b[0..4].iter().all(|c| c.is_ascii_digit())
            && b[4].is_ascii_alphabetic()
            && b[5].is_ascii_alphabetic()
        {
            push(format!("{} {}", &text[..4], &text[4..]));
        }
    }
}

pub fn attr_has_street_suffix(norm: &str) -> bool {
    let toks: Vec<&str> = norm.split_whitespace().collect();
    if toks.is_empty() {
        return false;
    }
    let last = toks[toks.len() - 1];
    // Single- or multi-word Germanic/Nordic/Baltic compound streets.
    if last.len() >= 7
        && (last.ends_with("gatan")
            || last.ends_with("vagen")
            || last.ends_with("torget")
            || last.ends_with("platsen")
            || last.ends_with("stigen")
            || last.ends_with("backen")
            || last.ends_with("strasse")
            || last.ends_with("gasse")
            || last.ends_with("allee")
            || last.ends_with("platz")
            || last.ends_with("chaussee")
            || last.ends_with("straat")
            || last.ends_with("gracht")
            || last.ends_with("plein")
            || last.ends_with("dreef")
            || last.ends_with("singel")
            || last.ends_with("steeg")
            || last.ends_with("gade")
            || last.ends_with("katu")
            || last.ends_with("kuja")
            || last.ends_with("polku")
            || last.ends_with("gatve")
            || last.ends_with("iela"))
    {
        return true;
    }
    if toks.len() < 2 {
        return false;
    }
    let first = toks[0];
    // Numbered US/international highways & routes (`"state rt 7"`, `"us hwy 101"`, `"fm 685"`).
    if last.bytes().all(|b| b.is_ascii_digit()) && !last.is_empty() && last.len() <= 4 {
        let prev = toks[toks.len() - 2];
        if matches!(
            prev,
            "hwy" | "rt" | "route" | "sr" | "sh" | "cr" | "fm" | "rm" | "rr" | "ih"
        ) || (toks.len() >= 3
            && prev == "rd"
            && matches!(
                toks[toks.len() - 3],
                "state" | "county" | "co" | "twp" | "township" | "ranch" | "market" | "farm"
            ))
        {
            return true;
        }
    }
    matches!(
        first,
        "rue" | "ave" | "blvd" | "calle" | "carrer" | "rua" | "via" | "viale" | "corso"
            | "vicolo" | "piazza" | "piazzale" | "paseo" | "passeig" | "plaza" | "plz"
            | "placa" | "avinguda" | "rambla" | "travesia" | "calzada" | "estrada" | "praca"
            | "rodovia" | "impasse" | "allee" | "chemin" | "route" | "carretera" | "travessa"
            | "cours" | "quai" | "faubourg" | "ul" | "ulitsa" | "vul" | "vulytsya" | "ulice"
            | "namesti" | "trida" | "prospekt" | "pereulok" | "per" | "shosse" | "bul" | "bulvar"
            | "nab" | "naberezhnaya" | "ploshchad" | "ploschad" | "proezd" | "alleya" | "tupik"
            | "odos" | "leof" | "leoforos" | "plateia" | "parodos" | "улица" | "ул"
            | "проспект" | "пр" | "переулок" | "пер" | "шоссе" | "бульвар" | "набережная"
    ) || matches!(
        last,
        "st" | "ave" | "blvd" | "dr" | "rd" | "ln" | "ct" | "pl" | "cir" | "ter" | "pkwy" | "hwy"
            | "fwy" | "expy" | "trl" | "sq" | "way" | "aly" | "plz" | "strasse" | "str" | "weg"
            | "platz" | "gasse" | "allee" | "damm" | "ufer" | "chaussee" | "laan" | "straat"
            | "gracht" | "plein" | "kade" | "dreef" | "singel" | "steeg" | "gatan" | "vagen"
            | "torget" | "platsen" | "gade" | "vej" | "katu" | "kuja" | "tie" | "gatve" | "iela"
            | "cad" | "caddesi" | "sok" | "sokak" | "sokagi" | "bulvari" | "ulice" | "namesti"
            | "trida" | "aleja" | "ulitsa" | "vulytsya" | "prospekt" | "pereulok" | "shosse"
            | "bulvar" | "naberezhnaya" | "ploshchad" | "ploschad" | "proezd" | "alleya" | "tupik"
            | "odos" | "leoforos" | "plateia" | "улица" | "проспект" | "переулок" | "шоссе"
            | "бульвар" | "набережная"
    )
}

/// Swap leading <-> trailing directional (`"w broadway"` <-> `"broadway w"`).
pub(super) fn directional_swap_variant(norm: &str) -> Option<String> {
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
pub(super) fn romance_article_strip_variant(norm: &str) -> Option<String> {
    let toks: Vec<&str> = norm.split_whitespace().collect();
    if toks.len() < 3 {
        return None;
    }
    let is_romance_prefix = matches!(
        toks[0],
        "calle" | "carrer" | "ave" | "avinguda" | "paseo" | "passeig" | "plz" | "placa" | "rambla"
            | "ronda" | "camino" | "travesia" | "rue" | "blvd" | "impasse" | "via" | "viale"
            | "corso" | "largo" | "vicolo" | "strada" | "rua" | "travessa" | "allee" | "pl"
            | "cours" | "quai" | "passage" | "square" | "faubourg"
    );
    if !is_romance_prefix {
        return None;
    }
    let is_article = |t: &str| {
        matches!(
            t,
            "de" | "del" | "la" | "el" | "los" | "las" | "du" | "des" | "le" | "l" | "d" | "da"
                | "do" | "das" | "dos" | "della" | "delle" | "degli" | "di"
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
    (rest.len() >= 4).then(|| format!("{} {rest}", toks[0]))
}

pub(super) fn expand_intl_abbrev_street_variants(norm: &str, out: &mut Vec<String>) {
    let mut push_u = |v: String| {
        if v != norm && !out.contains(&v) {
            out.push(v);
        }
    };
    const PREFIX_ABBREVS: &[(&str, &str)] = &[
        ("r ", "rua "),
        ("c ", "calle "),
        ("ctra ", "carretera "),
        ("calz ", "calzada "),
        ("prol ", "prolongacion "),
        ("chem ", "chemin "),
        ("imp ", "impasse "),
        ("crs ", "cours "),
        ("fg ", "faubourg "),
        ("sq ", "square "),
        ("rte ", "route "),
        ("vle ", "viale "),
        ("cso ", "corso "),
        ("lgo ", "largo "),
        ("pzza ", "plz "),
        ("ple ", "piazzale "),
        ("str ", "strada "),
        ("pso ", "paseo "),
        ("pg ", "passeig "),
        ("rbla ", "rambla "),
        ("trav ", "travessa "),
        ("passeig ", "paseo "),
        ("paseo ", "passeig "),
        ("carrer ", "calle "),
        ("placa ", "plz "),
        ("avinguda ", "ave "),
        ("jl ", "jalan "),
        ("jln ", "jalan "),
    ];
    for &(pfx, full) in PREFIX_ABBREVS {
        if let Some(rest) = norm.strip_prefix(pfx) {
            if rest.len() >= 4 {
                let expanded = format!("{full}{rest}");
                if let Some(stripped) = romance_article_strip_variant(&expanded) {
                    push_u(stripped);
                }
                push_u(expanded);
            }
        }
    }
    // Expand `"pl "` (`Pl. Catalunya`) ONLY when remainder starts with a letter (never Polish `"PL 00-001"`).
    if let Some(rest) = norm.strip_prefix("pl ") {
        if rest.len() >= 5 && rest.as_bytes()[0].is_ascii_alphabetic() {
            for full in ["plz ", "placa ", "place "] {
                let expanded = format!("{full}{rest}");
                if let Some(stripped) = romance_article_strip_variant(&expanded) {
                    push_u(stripped);
                }
                push_u(expanded);
            }
        }
    }
    for &(from_s, to_s) in &[
        (" wy", " way"),
        (" tpke", " turnpike"),
        (" turnpike", " tpke"),
        (" expy", " expressway"),
    ] {
        if let Some(stem) = norm.strip_suffix(from_s) {
            if stem.len() >= 3 {
                push_u(format!("{stem}{to_s}"));
            }
        }
    }
}

/// Convert US/English cardinal numbered streets (`"42 st"` -> `"42nd st"`).
pub(super) fn cardinal_to_ordinal_street_variant(norm: &str) -> Option<String> {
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

pub(super) fn expand_slavic_street_variants(norm: &str, out: &mut Vec<String>) {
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

fn expand_route_tokens(src: &[&str], sr_target: &str) -> (String, bool) {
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
                "fm" => buf.extend_from_slice(&["farm", "to", "market"]),
                "rm" => buf.extend_from_slice(&["ranch", "to", "market"]),
                "rr" => buf.extend_from_slice(&["ranch", "rd"]),
                "sh" => buf.extend_from_slice(&["state", "hwy"]),
                "sr" => buf.extend(sr_target.split_whitespace()),
                "cr" => buf.extend_from_slice(&["county", "rd"]),
                "ih" => buf.push("i"),
                "us" => {
                    buf.extend_from_slice(&["united", "states", "hwy", src[i + 1]]);
                    changed = true;
                    i += if src.get(i + 2).copied() == Some("hwy") { 3 } else { 2 };
                    continue;
                }
                _ => {
                    buf.push(t);
                    i += 1;
                    continue;
                }
            }
            changed = true;
            i += 1;
            continue;
        }
        buf.push(t);
        i += 1;
    }
    (buf.join(" "), changed)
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
    let (exp1, ch1) = expand_route_tokens(&cleaned, "state rt");
    if ch1 {
        expanded_bases.push(exp1.clone());
        if let Some(no_rd) = exp1.strip_suffix(" rd") {
            expanded_bases.push(no_rd.to_string());
        }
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
            let (exp2, _) = expand_route_tokens(&cleaned, "state hwy");
            if exp2 != exp1 {
                expanded_bases.push(exp2);
            }
        }
    } else if travel_dir.is_some() || has_svrd {
        expanded_bases.push(cleaned.join(" "));
    }

    if cleaned.len() >= 3 {
        let joined_clean = cleaned.join(" ");
        let mut add_pair = |pat: &str, reps: &[&str]| {
            if joined_clean.contains(pat) {
                for &rep in reps {
                    let cand = joined_clean.replacen(pat, rep, 1);
                    if cand != joined_clean && !expanded_bases.contains(&cand) {
                        expanded_bases.push(cand);
                    }
                }
            }
        };
        if cleaned.windows(3).any(|w| {
            w[0] == "state"
                && matches!(w[1], "rt" | "rte" | "route")
                && w[2].bytes().all(|b| b.is_ascii_digit())
        }) {
            add_pair("state rt ", &["state rte ", "sr ", "state hwy "]);
            add_pair("state rte ", &["state rt ", "sr ", "state hwy "]);
        }
        if cleaned.windows(3).any(|w| {
            w[0] == "county" && w[1] == "rd" && w[2].bytes().all(|b| b.is_ascii_digit())
        }) {
            add_pair("county rd ", &["cr ", "co rd "]);
        }
        if cleaned.windows(3).any(|w| {
            matches!(w[0], "twp" | "township")
                && w[1] == "rd"
                && w[2].bytes().all(|b| b.is_ascii_digit())
        }) {
            add_pair("twp rd ", &["township rd "]);
            add_pair("township rd ", &["twp rd "]);
        }
        if cleaned.windows(3).any(|w| {
            w[0] == "us" && w[1] == "hwy" && w[2].bytes().all(|b| b.is_ascii_digit())
        }) {
            add_pair("us hwy ", &["united states hwy ", "us "]);
        }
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
pub(super) fn plural_street_stem_variant(norm: &str) -> Option<String> {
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
    let mut push_u = |v: String| {
        if !out.contains(&v) {
            out.push(v);
        }
    };
    if let Some(swapped) = directional_swap_variant(norm) {
        push_u(swapped);
    }
    if let Some(stripped) = romance_article_strip_variant(norm) {
        push_u(stripped);
    }
    if let Some(sing) = plural_street_stem_variant(norm) {
        push_u(sing);
    }
    if let Some(ord) = cardinal_to_ordinal_street_variant(norm) {
        push_u(ord);
    }
    expand_slavic_street_variants(norm, &mut out);
    expand_intl_abbrev_street_variants(norm, &mut out);
    expand_highway_and_roadway_variants(norm, &mut out);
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
pub fn generate_compound_variants(sub: &Subsequence, exhaustive_word_splits: bool) -> Vec<String> {
    let mut out = decompound_street_variants(&sub.text);
    let mut push_u = |v: String| {
        if !out.contains(&v) {
            out.push(v);
        }
    };

    if sub.len == 1 {
        push_unhyphenated_postal_splits(&sub.text, &mut push_u);
    }
    if sub.len >= 2 {
        for alias in street_coemit_aliases(&sub.text) {
            push_u(alias);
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
                &[" underground station", " london underground station", " station"],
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
                    if stem.ends_with(" station") {
                        push_u(stem.to_string());
                    }
                    for &alt in alts {
                        push_u(format!("{stem}{alt}"));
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
                    push_u(format!("{stem}{to_suf}"));
                }
            }
        }
    }
    if sub.len == 1
        && (7..=24).contains(&sub.text.len())
        && sub.text.bytes().all(|b| b.is_ascii_alphabetic())
    {
        if exhaustive_word_splits {
            for cut in 2..=(sub.text.len() - 3) {
                push_u(format!("{} {}", &sub.text[..cut], &sub.text[cut..]));
            }
        } else {
            for &pfx in GEO_COMPOUND_PREFIXES {
                if let Some(rest) = sub.text.strip_prefix(pfx) {
                    if rest.len() >= 3 {
                        push_u(format!("{pfx} {rest}"));
                    }
                }
            }
        }
    } else if (sub.len == 2 || sub.len == 3)
        && sub.text.bytes().all(|b| b.is_ascii_alphabetic() || b == b' ')
        && (exhaustive_word_splits || !attr_has_street_suffix(&sub.text))
    {
        let merged: String = sub.text.chars().filter(|&c| c != ' ').collect();
        if (6..=24).contains(&merged.len()) {
            push_u(merged);
        }
    }
    if let Some(glued) = spaced_fine_postcode_glued(&sub.text) {
        push_u(glued);
    }
    out
}
