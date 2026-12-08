//! POI / facility / airport classification, structural span filtering, highlights & parentheticals.

use crate::{is_bare_street_affix, is_international_postal_token, normalize_attribute, tokenize};

use super::house::{is_en_street_suffix_tok, is_zip_plus4_extension};

/// Generic facility words/phrases that should not stand alone after a proper name.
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

/// Generic civic/school facility prefixes/acronyms that should NEVER stand alone as a partial AMR.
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
pub fn should_skip_attr_span(
    tokens: &[String],
    start: usize,
    len: usize,
    raw_norm: &str,
) -> bool {
    if is_polish_postcode_pl_tail(tokens, start, len)
        || (start > 0 && is_generic_facility_phrase(raw_norm))
        || (len < tokens.len() && is_prefix_generic_facility_phrase(raw_norm))
    {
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
    if len != 1 {
        return false;
    }
    if let Some(num) = raw_norm.strip_suffix('號').or_else(|| raw_norm.strip_suffix('号')) {
        if !num.is_empty() && num.len() <= 4 && num.bytes().all(|b| b.is_ascii_digit()) {
            return true;
        }
    }
    if matches!(raw_norm, "no" | "nr" | "us")
        && tokens
            .get(start + 1)
            .is_some_and(|t| !t.is_empty() && t.len() <= 3 && t.bytes().all(|b| b.is_ascii_digit()))
    {
        return true;
    }
    if !raw_norm.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    if raw_norm.len() <= 3 {
        return true;
    }
    if raw_norm.len() == 4 {
        if is_zip_plus4_extension(tokens, start) {
            return true;
        }
        let followed_by_en_suffix = tokens
            .iter()
            .skip(start + 1)
            .take(4)
            .any(|t| is_en_street_suffix_tok(t.as_str()));
        let followed_by_any_affix = tokens
            .iter()
            .skip(start + 1)
            .take(4)
            .any(|t| is_bare_street_affix(t));
        let preceded_by_prefix_affix = start > 0
            && tokens[start.saturating_sub(4)..start].iter().any(|t| {
                matches!(
                    t.as_str(),
                    "rue" | "ave" | "avenue" | "av" | "avda" | "avenida" | "blvd" | "boulevard"
                        | "calle" | "carrer" | "rua" | "via" | "viale" | "corso" | "paseo"
                        | "passeig" | "plaza" | "placa" | "avinguda" | "rambla" | "calzada"
                        | "estrada" | "rodovia" | "impasse" | "allee" | "chemin" | "route"
                        | "carretera" | "travessa" | "ul" | "ulitsa" | "prospekt"
                )
            });
        let has_later_postal = tokens.iter().skip(start + 1).any(|t| {
            is_international_postal_token(t)
                || (t.len() == 4 && t.bytes().all(|b| b.is_ascii_digit()) && t != raw_norm)
        });
        return (start == 0 && followed_by_any_affix)
            || followed_by_en_suffix
            || ((followed_by_any_affix || preceded_by_prefix_affix) && has_later_postal);
    }
    if raw_norm.len() == 5 {
        let prev_is_state = start > 0
            && tokens[start - 1].len() == 2
            && tokens[start - 1].bytes().all(|b| b.is_ascii_alphabetic());
        let followed_by_en_suffix = !prev_is_state
            && tokens
                .iter()
                .skip(start + 1)
                .take(4)
                .take_while(|t| !(t.len() >= 4 && t.bytes().all(|b| b.is_ascii_digit())))
                .any(|t| is_en_street_suffix_tok(t.as_str()));
        let has_later_postal = tokens.iter().skip(start + 2).any(|t| {
            (t.len() == 5 && t.bytes().all(|b| b.is_ascii_digit()))
                || is_international_postal_token(t)
        });
        let followed_by_any_affix = tokens
            .iter()
            .skip(start + 1)
            .take(4)
            .any(|t| is_bare_street_affix(t));
        return followed_by_en_suffix || (start == 0 && followed_by_any_affix && has_later_postal);
    }
    false
}

/// Compute merged character-offset `[start, end]` highlight spans in `label` matching query tokens.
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

/// Single-source-of-truth aviation facility keywords (multilingual, normalized).
#[inline]
pub fn is_airport_keyword(tok: &str) -> bool {
    matches!(
        tok,
        "airport"
            | "aeroport"
            | "aeropuerto"
            | "aeroporto"
            | "flughafen"
            | "luchthaven"
            | "flygplats"
            | "lufthavn"
            | "lotnisko"
            | "letiste"
            | "airfield"
            | "airpark"
            | "aerodrome"
    )
}

/// Aviation qualifier words stripped/normalized when reconciling airport names.
#[inline]
pub fn is_airport_qualifier(tok: &str) -> bool {
    matches!(
        tok,
        "international"
            | "intl"
            | "regional"
            | "municipal"
            | "national"
            | "intercontinental"
            | "metropolitan"
            | "executive"
            | "county"
            | "memorial"
            | "domestic"
            | "civil"
            | "commercial"
            | "city"
    )
}

/// True if an entity's display name explicitly names an airport across scripts.
pub fn name_mentions_airport(name: &str) -> bool {
    let nl = name.to_lowercase();
    [
        "airport",
        "aéroport",
        "aeroport",
        "aeropuerto",
        "aeroporto",
        "flughafen",
        "luchthaven",
        "аэропорт",
        "공항",
        "空港",
        "机场",
    ]
    .iter()
    .any(|k| nl.contains(k))
}

/// Unambiguous non-English street-type prefixes (`"ul."`, `"Calle"`, `"Via"`, `"Rue"`, ...).
#[inline]
pub fn is_unambiguous_street_prefix(tok: &str) -> bool {
    matches!(
        tok,
        "ul" | "ulica"
            | "ulitsa"
            | "vulytsia"
            | "vul"
            | "calle"
            | "carrer"
            | "via"
            | "viale"
            | "corso"
            | "strada"
            | "rue"
            | "rua"
            | "avenida"
            | "avda"
            | "estrada"
            | "rodovia"
            | "carretera"
            | "chemin"
            | "impasse"
            | "paseo"
            | "travessa"
            | "aleja"
    )
}

/// Structural civic/title abbreviation equivalence (`"ctr"` <-> `"center"`, `"hosp"` <-> `"hospital"`).
pub fn is_civic_abbrev_pair(a: &str, b: &str) -> bool {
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
                | ("deli", "delicatessen")
                | ("st", "saint" | "sankt" | "santa" | "santo" | "san" | "sao")
        )
    };
    pair(a, b) || pair(b, a)
}

/// Expand short ASCII civic abbreviations to their canonical full English word for `POI_TOK` probes.
#[inline]
pub fn expand_poi_abbrev(tok: &str) -> Option<&'static str> {
    match tok {
        "ctr" => Some("center"),
        "stn" => Some("station"),
        "intl" => Some("international"),
        "univ" => Some("university"),
        "hosp" => Some("hospital"),
        "natl" => Some("national"),
        "meml" => Some("memorial"),
        "dept" => Some("department"),
        "bldg" => Some("building"),
        "deli" => Some("delicatessen"),
        "mt" => Some("mount"),
        "ft" => Some("fort"),
        _ => None,
    }
}

/// Structural civic abbreviation + cross-language POI type synonym equivalence (`"museum"` <-> `"museo"`).
pub fn is_poi_civic_synonym(a: &str, b: &str) -> bool {
    if is_civic_abbrev_pair(a, b) {
        return true;
    }
    let pair = |x: &str, y: &str| -> bool {
        matches!(
            (x, y),
            ("saint", "san" | "santa" | "santo" | "sao" | "sankt" | "sint")
                | ("museum", "museo" | "musee" | "museu" | "muzeum" | "muzej" | "muzeul" | "muzeo")
                | ("gallery", "galeria" | "galleria" | "galerie")
                | ("cathedral", "catedral" | "cathedrale" | "cattedrale" | "kathedrale" | "dom")
                | ("church", "iglesia" | "eglise" | "chiesa" | "kirche" | "igreja" | "kerk")
                | ("palace", "palacio" | "palais" | "palazzo" | "palast" | "schloss")
                | ("castle", "castillo" | "chateau" | "castello" | "burg" | "castelo")
                | ("tower", "torre" | "tour" | "turm" | "toren")
                | ("bridge", "puente" | "pont" | "ponte" | "brucke" | "brug")
                | ("park", "parque" | "parc" | "parco" | "parcul")
                | ("garden" | "gardens", "jardin" | "jardins" | "jardim" | "giardino" | "garten")
                | ("square" | "plaza", "place" | "piazza" | "platz" | "praca" | "plein")
                | ("station", "estacion" | "estacao" | "gare" | "stazione" | "bahnhof" | "hauptbahnhof" | "eki")
                | ("airport", "aeropuerto" | "aeroporto" | "aeroport" | "flughafen" | "luchthaven")
                | ("library", "biblioteca" | "bibliotheque" | "bibliothek" | "bibliotheek")
                | ("university", "universidad" | "universidade" | "universite" | "universita" | "universitat")
                | ("hospital", "hopital" | "ospedale" | "krankenhaus" | "ziekenhuis")
                | ("theater" | "theatre", "teatro")
                | ("market", "mercado" | "marche" | "mercato" | "markt")
                | ("fountain", "fuente" | "fontaine" | "fontana" | "brunnen")
                | ("gate", "puerta" | "porte" | "porta" | "tor" | "poort")
                | ("hall", "halle" | "sala" | "rathaus" | "ayuntamiento")
                | ("center" | "centre", "centro" | "zentrum" | "centrum")
                | ("national", "nacional" | "nazionale")
                | ("art" | "arts", "arte" | "artes" | "kunst")
                | ("stadium", "estadio" | "stade" | "stadio" | "stadion")
                | ("beach", "playa" | "plage" | "spiaggia" | "strand" | "praia")
                | ("temple", "templo" | "tempio")
                | ("basilica", "basilique")
                | ("botanical", "botanico" | "botanique" | "botanischer")
                | ("royal", "real" | "reale" | "koniglich")
                | ("central", "centrale" | "zentral")
        )
    };
    pair(a, b) || pair(b, a)
}

/// Strip balanced parenthetical remarks from a raw display name (`"Harding (Frederick) Park"` -> `"Harding  Park"`).
/// Returns `None` when no balanced `(...)` group exists; unclosed trailing `'('` is preserved verbatim.
pub fn strip_parentheticals(raw: &str) -> Option<String> {
    if !raw.contains('(') {
        return None;
    }
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut stripped_any = false;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'(' {
            let mut depth = 1usize;
            let mut j = i + 1;
            while j < bytes.len() && depth > 0 {
                match bytes[j] {
                    b'(' => depth += 1,
                    b')' => depth -= 1,
                    _ => {}
                }
                j += 1;
            }
            if depth == 0 {
                stripped_any = true;
                i = j;
                continue;
            }
        }
        let ch = raw[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    stripped_any.then_some(out)
}
