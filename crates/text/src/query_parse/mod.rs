//! Shared pure-Rust query parsing, structural span filtering, international street/highway/transit
//! aliasing, house-number extraction, and postcode concordance.
//!
//! Single source of truth used by both `texspace-engine` (SQLite) and `texspace-txg` (HTTP-Range / WASM).

mod aliases;
mod focus;
mod house;
mod poi;
mod street;

use crate::{Subsequence, enumerate_subsequences, tokenize};

pub use aliases::{
    expand_metro_and_territory_code, is_non_prefix_metro_code, metro_code_component_names,
    pack_entity_aliases, txg_query_span_normalizations,
};
pub use focus::{score_focus_entity_match, score_local_street_rescue};
pub use house::{
    PostcodeConcordance, compact_postcode, count_meaningful_tokens,
    effective_housenumber_for_street, effective_housenumber_for_street_span,
    extract_query_postcodes, extract_unmapped_house_numbers, is_fine_unit_postcode,
    is_house_number_adjacent, is_house_number_adjacent_masked, is_house_number_prefix,
    is_housenumber_modifier, is_likely_zip_token, is_single_unit_letter, is_unit_designator,
    is_zip_plus4_extension, parse_adjacent_house_range, parse_adjacent_house_range_span,
    postcode_concordance, spaced_fine_postcode_glued, try_hyphenated_zone_prefix,
};
pub use poi::{
    compute_highlights, expand_poi_abbrev, is_airport_keyword, is_airport_qualifier,
    is_civic_abbrev_pair, is_generic_facility_phrase, is_poi_civic_synonym,
    is_polish_postcode_pl_tail, is_prefix_generic_facility_phrase, is_unambiguous_street_prefix,
    name_mentions_airport, should_skip_attr_span, strip_parentheticals,
};
pub use street::{
    attr_has_street_suffix, expand_highway_and_roadway_variants, generate_compound_variants,
    street_coemit_aliases,
};

/// Identify token indices enclosed in a mid-query parenthetical note such as
/// `"Hammersmith (H&C Line) Underground Station, London"` or `"Edgware Road (Bakerloo) Underground Station"`.
/// Trailing parentheticals (e.g. `"Paris (TX)"`, `"Portland (OR)"`) are NEVER masked here
/// (trailing descriptive address notes like `"(Near Downtown)"` are masked in `compute_web_noise_mask`).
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
    let crosses = (start..(start + len - 1))
        .any(|i| i < 64 && (clause_break_mask & (1u64 << i)) != 0);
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
        (None, Some(_)) => -0.25,
        (None, None) => 0.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rescue_scorer_enforces_numeric_cjk_and_precision_fidelity() {
        let lane_q: Vec<String> = ["仁愛路", "四段", "216", "巷"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let exact = score_local_street_rescue(&lane_q, "仁愛路 四段 216 巷", None);
        let wrong_lane = score_local_street_rescue(&lane_q, "仁愛路 四段 999 巷", None);
        let near_lane = score_local_street_rescue(&lane_q, "仁愛路 四段 218 巷", None);
        assert!(exact >= 0.98, "exact CJK lane should score high: {exact}");
        assert_eq!(wrong_lane, 0.0, "mismatched CJK lane number must score 0");
        assert_eq!(near_lane, 0.0, "1-digit off CJK lane number must score 0");

        let dir_q: Vec<String> = ["忠孝東路", "四段"].iter().map(|s| s.to_string()).collect();
        assert_eq!(
            score_local_street_rescue(&dir_q, "忠孝西路 四段", None),
            0.0
        );

        let hwy_q: Vec<String> = ["us", "hwy", "101"].iter().map(|s| s.to_string()).collect();
        assert!(score_local_street_rescue(&hwy_q, "us hwy 101", None) >= 0.98);
        assert_eq!(score_local_street_rescue(&hwy_q, "us hwy 202", None), 0.0);
        assert_eq!(score_local_street_rescue(&hwy_q, "us hwy 102", None), 0.0);

        let roma_q: Vec<String> = ["via", "roma"].iter().map(|s| s.to_string()).collect();
        let exact_roma = score_local_street_rescue(&roma_q, "via roma", None);
        let extra_roma = score_local_street_rescue(&roma_q, "via roma vecchia", None);
        assert!(exact_roma > extra_roma + 0.008);
        let mattei_q: Vec<String> = ["via", "mattei"].iter().map(|s| s.to_string()).collect();
        let mattei_s = score_local_street_rescue(&mattei_q, "via enrico mattei", None);
        assert!(mattei_s >= 0.96, "middle-name expansion should stay >= 0.96: {mattei_s}");
    }

    #[test]
    fn shared_classification_and_parenthetical_helpers_cover_edge_cases() {
        assert_eq!(strip_parentheticals("Plain Name"), None);
        assert_eq!(strip_parentheticals("Unbalanced (only"), None);
        assert_eq!(strip_parentheticals("Inverted ) before ("), None);
        assert_eq!(
            strip_parentheticals("Station (A) (Unclosed").as_deref(),
            Some("Station  (Unclosed")
        );
        assert_eq!(
            strip_parentheticals("Harding (Frederick) Park").as_deref(),
            Some("Harding  Park")
        );
        assert_eq!(
            strip_parentheticals("Station (Line A (North)) Exit").as_deref(),
            Some("Station  Exit")
        );

        assert!(is_airport_keyword("airport"));
        assert!(is_airport_keyword("flughafen"));
        assert!(!is_airport_keyword("station"));
        assert!(name_mentions_airport("Aéroport de Paris-Charles-de-Gaulle"));
        assert!(name_mentions_airport("成田国際空港"));
        assert!(name_mentions_airport("인천국제공항"));
        assert!(!name_mentions_airport("Central Train Station"));

        assert!(is_unambiguous_street_prefix("calle"));
        assert!(is_unambiguous_street_prefix("ul"));
        assert!(!is_unambiguous_street_prefix("st"));
        assert!(!is_unambiguous_street_prefix("la"));

        assert_eq!(expand_poi_abbrev("univ"), Some("university"));
        assert_eq!(expand_poi_abbrev("unknown"), None);
        assert!(is_poi_civic_synonym("intl", "international"));
        assert!(is_poi_civic_synonym("station", "bahnhof"));
        assert!(!is_poi_civic_synonym("station", "hospital"));
    }

    #[test]
    fn pack_entity_aliases_and_query_span_normalizations_preserve_key_variants() {
        // Street aliases: roadway qualifier stripping, route code aliases, directional variants.
        let st_aliases = pack_entity_aliases(9, "us hwy 101 northbound");
        assert!(st_aliases.iter().any(|a| a == "us hwy 101"));
        assert!(st_aliases.iter().any(|a| a == "us 101"));
        assert!(st_aliases.iter().any(|a| a == "us 101 hwy"));

        let intl_street = pack_entity_aliases(9, "calle de alcala");
        assert!(intl_street.iter().any(|a| a == "calle alcala"));

        // Admin alias: Lithuanian municipality suffix.
        let lt_admin = pack_entity_aliases(3, "vilniaus rajono savivaldybe");
        assert!(lt_admin.iter().any(|a| a == "vilniaus rajonas"));

        // Venue / landmark aliases: transit suffix stripping.
        let station = pack_entity_aliases(10, "hammersmith underground station");
        assert!(station.iter().any(|a| a == "hammersmith station"));

        // Query span normalizations: unhyphenated postal splits + roadway qualifiers.
        let br_sub = Subsequence {
            start: 0,
            len: 1,
            mask: 0b1,
            text: "01310100".to_string(),
        };
        let br_spans = txg_query_span_normalizations(&br_sub);
        assert!(br_spans.iter().any(|(s, _, _, _)| s == "01310 100"));

        let nl_sub = Subsequence {
            start: 0,
            len: 1,
            mask: 0b1,
            text: "1012ab".to_string(),
        };
        let nl_spans = txg_query_span_normalizations(&nl_sub);
        assert!(nl_spans.iter().any(|(s, _, _, _)| s == "1012 ab"));

        let hwy_sub = Subsequence {
            start: 0,
            len: 4,
            mask: 0b1111,
            text: "us highway 290 eastbound".to_string(),
        };
        let hwy_spans = txg_query_span_normalizations(&hwy_sub);
        assert!(hwy_spans.iter().any(|(s, _, _, _)| s == "us highway 290"));
    }

    #[test]
    fn focus_entity_match_handles_exact_abbrev_and_fallback_scoring() {
        let q_exact: Vec<String> = ["mission", "street"].iter().map(|s| s.to_string()).collect();
        let q_abbrev: Vec<String> = ["mission", "st"].iter().map(|s| s.to_string()).collect();
        let q_other: Vec<String> = ["market", "street"].iter().map(|s| s.to_string()).collect();

        let exact = score_focus_entity_match(&q_exact, "mission street", None);
        let abbrev = score_focus_entity_match(&q_abbrev, "mission street", None);
        let unrelated = score_focus_entity_match(&q_other, "van ness avenue", None);
        assert!(exact >= 0.99, "exact focus match should be ~1.0: {exact}");
        assert!(abbrev >= 0.90, "abbreviated focus match should score high: {abbrev}");
        assert!(unrelated < 0.2, "unrelated focus match should score near 0: {unrelated}");

        // Empty query / candidate must never panic and returns 0.0.
        assert_eq!(score_focus_entity_match(&[], "mission street", None), 0.0);
        assert_eq!(score_focus_entity_match(&q_exact, "", None), 0.0);
    }

    #[test]
    fn metro_and_territory_codes_coemit_without_colliding_states_or_airports() {
        assert_eq!(expand_metro_and_territory_code("nyc"), &["new york city"]);
        assert_eq!(metro_code_component_names("nyc"), &["new york city", "new york"]);
        assert_eq!(
            expand_metro_and_territory_code("dc"),
            &["district of columbia", "washington d c"]
        );
        assert_eq!(
            metro_code_component_names("dc"),
            &["district of columbia", "washington d c", "washington"]
        );
        assert_eq!(
            expand_metro_and_territory_code("was"),
            &["washington d c", "district of columbia"]
        );
        assert_eq!(expand_metro_and_territory_code("sf"), &["san francisco"]);
        assert_eq!(expand_metro_and_territory_code("hk"), &["hong kong"]);
        assert_eq!(expand_metro_and_territory_code("cdmx"), &["ciudad de mexico", "mexico city"]);
        assert_eq!(expand_metro_and_territory_code("ymq"), &["montreal"]);
        assert!(expand_metro_and_territory_code("la").is_empty());
        assert!(expand_metro_and_territory_code("ca").is_empty());
        assert!(expand_metro_and_territory_code("sfo").is_empty());
        assert!(expand_metro_and_territory_code("lhr").is_empty());

        assert!(is_non_prefix_metro_code("nyc"));
        assert!(is_non_prefix_metro_code("sf"));
        assert!(!is_non_prefix_metro_code("par"));
        assert!(!is_non_prefix_metro_code("mil"));
    }
}
