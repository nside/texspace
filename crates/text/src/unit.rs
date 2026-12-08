//! Sub-premise & secondary unit intelligence (`Apt`, `Suite`, `Unit`, `Floor`, `Bldg`, `Room`,
//! `Lot`, `Space`, `Gate`, `Terminal`, `PH`, `Bsmt`, `#2B`, and `PO Box`).
//!
//! Extracts canonical secondary units cleanly without polluting street/house-number matching or
//! falsely stripping iconic landmarks (`Golden Gate Bridge`, `Empire State Building`,
//! `Grand Central Terminal`, `Space Needle`).

use crate::normalize_attribute;

/// Canonical extracted sub-premise / secondary unit attached to a geocoding query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubPremise {
    /// Canonical designator (`"Apt"`, `"Suite"`, `"Unit"`, `"Floor"`, `"Bldg"`, `"Room"`,
    /// `"Lot"`, `"Space"`, `"Gate"`, `"Terminal"`, `"PH"`, `"Bsmt"`, `"PO Box"`).
    pub unit_type: String,
    /// Normalized uppercase unit value (`"4B"`, `"300"`, `"1234"`, `"C"`, or `""` for bare suffix).
    pub value: String,
    /// Human-readable canonical display (`"Apt 4B"`, `"Suite 300"`, `"PO Box 1234"`, `"Floor 3"`, `"Bsmt"`).
    pub display: String,
    /// True when the query addresses a postal box (`PO Box 1234`, `P.O. Box 505`, `Post Office Box 88`).
    pub is_po_box: bool,
    /// Bitmask of token positions in `tokens` consumed by this sub-premise (up to 64 tokens).
    pub token_mask: u64,
}

/// Extract a canonical secondary unit or PO Box from the raw query and its normalized tokens.
/// Returns `None` when no unambiguous sub-premise is present.
pub fn extract_sub_premise(raw_query: &str, tokens: &[String]) -> Option<SubPremise> {
    if tokens.is_empty() {
        return None;
    }

    // 1. PO Box detection (`"PO Box 1234"`, `"P.O. Box 505"`, `"POBox 88"`, `"Post Office Box 42"`).
    if let Some(pob) = detect_po_box(tokens) {
        return Some(pob);
    }

    // 1b. Leading commercial/residential sub-premise prefixes (`"Level 5, 100 George St"`,
    //     `"Part Ground, 226 Swanston St"`, `"Ground Floor, 120 Collins St"`, `"Shop 4, 50 Queen St"`,
    //     `"Flat 3B, 10 Downing St"`, `"Unit 12, 88 Market St"`).
    if let Some(u) = detect_leading_sub_premise(tokens) {
        return Some(u);
    }

    // 1c. Leading slash unit/house notation (`"3/45 George St, Sydney"`, `"2A/120 Collins St"`),
    //     preserving consecutive same-parity street ranges (`"12/14 High St"`) and US fractions
    //     (`"123 1/2 Main St"`).
    if let Some(u) = detect_leading_slash_unit(raw_query, tokens) {
        return Some(u);
    }

    // 2. Explicit unit designator + value (`Apt 4B`, `Suite 300`, `Unit #5`, `Floor 3`, `Bldg C`, etc.)
    //    and reversed ordinal floors (`3rd Floor`, `2nd Fl`).
    if let Some(u) = detect_designator_unit(tokens) {
        return Some(u);
    }

    // 3. Raw `#` hash unit marker (`"4865 Mission St #2B, SF 94112"`, `"100 Main St # 405"`).
    if let Some(u) = detect_hash_unit(raw_query, tokens) {
        return Some(u);
    }

    // 4. Standalone trailing sub-premise designator (`"123 Main St Bsmt, Chicago"` / `"PH"`).
    if let Some(u) = detect_standalone_suffix_unit(tokens) {
        return Some(u);
    }

    // 5. CJK floor / room / suite suffixes (`4樓`, `6樓之1`, `1、2樓`, `地下1樓`, `3階`, `12室`).
    detect_cjk_unit(tokens)
}

fn detect_cjk_unit(tokens: &[String]) -> Option<SubPremise> {
    let n = tokens.len();
    for i in 1..n {
        let t = tokens[i].as_str();
        let (is_glued_sub, is_room) = match t {
            "樓" | "楼" | "階" => (false, false),
            "室" => (false, true),
            "樓之" | "楼之" => (true, false),
            "室之" => (true, true),
            _ => continue,
        };
        let prev = tokens[i - 1].as_str();
        let prev_is_num = !prev.is_empty()
            && prev.len() <= 3
            && prev.bytes().all(|b| b.is_ascii_digit());
        if !prev_is_num {
            continue;
        }
        let mut mask = bit(i - 1) | bit(i);
        let mut val = prev.to_string();
        // Handle multi-floor prefix (`"1、2樓"` -> `["1", "2", "樓"]`) or basement (`"地下", "1", "樓"`).
        if i >= 2 {
            let pp = tokens[i - 2].as_str();
            if pp == "地下" {
                mask |= bit(i - 2);
                val = format!("B{val}");
            } else if !pp.is_empty()
                && pp.len() <= 2
                && pp.bytes().all(|b| b.is_ascii_digit())
                && i >= 3
                && matches!(tokens[i - 3].as_str(), "號" | "号")
            {
                mask |= bit(i - 2);
                val = format!("{pp}-{val}");
            }
        }
        // Handle Taiwan sub-unit suffix `"6樓之1"` -> `["6", "樓之", "1"]` or `["6", "樓", "之", "1"]`.
        if is_glued_sub {
            if i + 1 < n
                && tokens[i + 1].len() <= 3
                && tokens[i + 1].bytes().all(|b| b.is_ascii_alphanumeric())
            {
                mask |= bit(i + 1);
                val = format!("{val}-{}", tokens[i + 1].to_ascii_uppercase());
            }
        } else if i + 1 < n && tokens[i + 1] == "之" {
            mask |= bit(i + 1);
            if i + 2 < n
                && tokens[i + 2].len() <= 3
                && tokens[i + 2].bytes().all(|b| b.is_ascii_alphanumeric())
            {
                mask |= bit(i + 2);
                val = format!("{val}-{}", tokens[i + 2].to_ascii_uppercase());
            }
        }
        let unit_type = if is_room { "Room" } else { "Floor" };
        return Some(SubPremise {
            unit_type: unit_type.to_string(),
            display: format!("{unit_type} {val}"),
            value: val,
            is_po_box: false,
            token_mask: mask,
        });
    }
    None
}

fn bit(idx: usize) -> u64 {
    if idx < 64 {
        1u64 << idx
    } else {
        0
    }
}

fn is_valid_po_box_val(tok: &str) -> bool {
    let len = tok.len();
    (1..=10).contains(&len)
        && tok.bytes().any(|b| b.is_ascii_digit())
        && tok.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn detect_po_box(tokens: &[String]) -> Option<SubPremise> {
    let n = tokens.len();
    for i in 0..n {
        let t = tokens[i].as_str();
        // `po box <val>`
        if t == "po" && i + 2 < n && tokens[i + 1] == "box" && is_valid_po_box_val(&tokens[i + 2]) {
            let val = tokens[i + 2].to_ascii_uppercase();
            return Some(SubPremise {
                unit_type: "PO Box".to_string(),
                display: format!("PO Box {val}"),
                value: val,
                is_po_box: true,
                token_mask: bit(i) | bit(i + 1) | bit(i + 2),
            });
        }
        // `p o box <val>` (from `"P.O. Box 1234"`)
        if t == "p"
            && i + 3 < n
            && tokens[i + 1] == "o"
            && tokens[i + 2] == "box"
            && is_valid_po_box_val(&tokens[i + 3])
        {
            let val = tokens[i + 3].to_ascii_uppercase();
            return Some(SubPremise {
                unit_type: "PO Box".to_string(),
                display: format!("PO Box {val}"),
                value: val,
                is_po_box: true,
                token_mask: bit(i) | bit(i + 1) | bit(i + 2) | bit(i + 3),
            });
        }
        // `pobox <val>`
        if t == "pobox" && i + 1 < n && is_valid_po_box_val(&tokens[i + 1]) {
            let val = tokens[i + 1].to_ascii_uppercase();
            return Some(SubPremise {
                unit_type: "PO Box".to_string(),
                display: format!("PO Box {val}"),
                value: val,
                is_po_box: true,
                token_mask: bit(i) | bit(i + 1),
            });
        }
        // `post office box <val>`
        if t == "post"
            && i + 3 < n
            && tokens[i + 1] == "office"
            && tokens[i + 2] == "box"
            && is_valid_po_box_val(&tokens[i + 3])
        {
            let val = tokens[i + 3].to_ascii_uppercase();
            return Some(SubPremise {
                unit_type: "PO Box".to_string(),
                display: format!("PO Box {val}"),
                value: val,
                is_po_box: true,
                token_mask: bit(i) | bit(i + 1) | bit(i + 2) | bit(i + 3),
            });
        }
    }
    None
}

fn canonical_unambiguous_designator(tok: &str) -> Option<&'static str> {
    match tok {
        "apt" | "apartment" => Some("Apt"),
        "suite" | "ste" => Some("Suite"),
        "unit" => Some("Unit"),
        "fl" | "floor" | "etazh" => Some("Floor"),
        "level" | "lvl" => Some("Level"),
        "shop" => Some("Shop"),
        "flat" => Some("Flat"),
        "bldg" => Some("Bldg"),
        "rm" => Some("Room"),
        "spc" => Some("Space"),
        "trlr" | "trailer" => Some("Trlr"),
        "ph" | "penthouse" => Some("PH"),
        _ => None,
    }
}

/// Detect leading sub-premise prefixes immediately preceding a street address (`<prefix> <hn> <street...>`):
/// - `"Part Ground, 226 Swanston St"`, `"Ground Floor, 120 Collins St"`, `"Lower Ground, 80 Bourke St"`
/// - `"Level 5, 100 George St"`, `"Shop 4, 50 Queen St"`, `"Flat 3B, 10 Downing St"`, `"Suite 400, 350 5th Ave"`
///
/// Strictly requires a following house number + alphabetic street token so standalone names like
/// `"Level 42"` or `"Ground Zero"` are never stripped.
fn detect_leading_sub_premise(tokens: &[String]) -> Option<SubPremise> {
    let n = tokens.len();
    if n < 3 {
        return None;
    }
    let has_following_address = |start: usize| -> bool {
        if start + 1 >= n {
            return false;
        }
        let hn_tok = tokens[start].as_str();
        let is_hn = !hn_tok.is_empty()
            && hn_tok.len() <= 6
            && hn_tok.as_bytes()[0].is_ascii_digit()
            && hn_tok.bytes().all(|b| b.is_ascii_alphanumeric());
        if !is_hn {
            return false;
        }
        tokens[start + 1..]
            .iter()
            .any(|t| t.len() >= 2 && t.bytes().any(|b| b.is_ascii_alphabetic()))
    };

    let t0 = tokens[0].as_str();
    let t1 = tokens[1].as_str();

    // 2-token leading floor qualifiers (`"part ground"`, `"ground floor"`, `"ground fl"`,
    // `"lower ground"`, `"upper ground"`, `"sub basement"`).
    let two_tok_floor = match (t0, t1) {
        ("part", "ground") => Some(("Floor", "G", "Part Ground")),
        ("ground", "floor" | "fl") => Some(("Floor", "G", "Ground Floor")),
        ("lower", "ground") => Some(("Floor", "LG", "Lower Ground")),
        ("upper", "ground") => Some(("Floor", "UG", "Upper Ground")),
        _ => None,
    };
    if let Some((ut, val, disp)) = two_tok_floor {
        if has_following_address(2) {
            return Some(SubPremise {
                unit_type: ut.to_string(),
                value: val.to_string(),
                display: disp.to_string(),
                is_po_box: false,
                token_mask: bit(0) | bit(1),
            });
        }
    }

    // 1-token leading floor qualifiers (`"ground 226 swanston st"`, `"basement ..."`, `"mezzanine ..."`).
    let one_tok_floor = match t0 {
        "ground" => Some(("Floor", "G", "Ground")),
        "basement" | "bsmt" => Some(("Bsmt", "", "Bsmt")),
        "mezzanine" => Some(("Floor", "M", "Mezzanine")),
        _ => None,
    };
    if let Some((ut, val, disp)) = one_tok_floor {
        if has_following_address(1) {
            return Some(SubPremise {
                unit_type: ut.to_string(),
                value: val.to_string(),
                display: disp.to_string(),
                is_po_box: false,
                token_mask: bit(0),
            });
        }
    }

    // Leading `<designator> <value> <hn> <street...>` (`"Level 5, 100 George St"`, `"Shop 4, 50 Queen St"`,
    // `"Flat 3B, 10 Downing St"`, `"Suite 400, 350 5th Ave"`, `"Unit 12, 88 Market St"`).
    let lead_canon = canonical_unambiguous_designator(t0).or(match t0 {
        "office" => Some("Office"),
        "tenancy" => Some("Tenancy"),
        "kiosk" => Some("Kiosk"),
        "room" => Some("Room"),
        _ => None,
    });
    if let Some(canon) = lead_canon {
        if n >= 4 && is_valid_unit_value(t1, true) && has_following_address(2) {
            let val = t1.to_ascii_uppercase();
            return Some(SubPremise {
                unit_type: canon.to_string(),
                display: format!("{canon} {val}"),
                value: val,
                is_po_box: false,
                token_mask: bit(0) | bit(1),
            });
        }
    }

    None
}

fn canonical_contextual_designator(tok: &str) -> Option<&'static str> {
    match tok {
        "building" => Some("Bldg"),
        "room" => Some("Room"),
        "lot" => Some("Lot"),
        "space" => Some("Space"),
        "gate" => Some("Gate"),
        "terminal" | "term" => Some("Terminal"),
        _ => None,
    }
}

fn has_preceding_address_context(tokens: &[String], idx: usize) -> bool {
    tokens[..idx].iter().any(|t| {
        t.bytes().any(|b| b.is_ascii_digit())
            || matches!(
                t.as_str(),
                "st" | "ave" | "blvd" | "rd" | "dr" | "ln" | "ct" | "pl" | "way" | "pkwy" | "hwy"
            )
    })
}

fn is_likely_trailing_postal(tokens: &[String], val_idx: usize) -> bool {
    let val = &tokens[val_idx];
    if val.len() == 5 && val.bytes().all(|b| b.is_ascii_digit()) {
        // Never steal a 5-digit ZIP at the end of a query (`"Empire State Building 10118"`)
        // or followed by a country / ZIP+4 tail (`"Plantation FL 33317 US"`, `"Miami FL 33131-1234 USA"`).
        if val_idx + 1 == tokens.len() {
            return true;
        }
        let tail = &tokens[val_idx + 1..];
        if tail.len() <= 3
            && tail.iter().all(|t| {
                matches!(
                    t.as_str(),
                    "us" | "usa"
                        | "united"
                        | "states"
                        | "america"
                        | "de"
                        | "germany"
                        | "deutschland"
                        | "fr"
                        | "france"
                        | "it"
                        | "italy"
                        | "italia"
                        | "es"
                        | "spain"
                        | "espana"
                        | "mx"
                        | "mexico"
                        | "fi"
                        | "finland"
                        | "se"
                        | "sweden"
                        | "tr"
                        | "turkey"
                ) || (t.len() == 4 && t.bytes().all(|b| b.is_ascii_digit()))
            })
        {
            return true;
        }
    }
    false
}

fn is_valid_floor_value(tok: &str) -> bool {
    if tok.is_empty() || tok.len() > 3 || !tok.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return false;
    }
    if tok.bytes().all(|b| b.is_ascii_digit()) {
        return tok.parse::<u32>().is_ok_and(|n| (1..=200).contains(&n));
    }
    if tok.len() == 1 {
        return matches!(tok, "g" | "m" | "b");
    }
    tok.bytes().any(|b| b.is_ascii_digit())
}

fn is_valid_unit_value(tok: &str, allow_single_letter: bool) -> bool {
    let len = tok.len();
    if len == 0 || len > 8 || !tok.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return false;
    }
    let has_digit = tok.bytes().any(|b| b.is_ascii_digit());
    if has_digit {
        // Numeric (`4`, `300`, `12b`, `b12`, `a100`) — reject 6+ pure digits (postal codes).
        if len >= 6 && tok.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        return true;
    }
    // Single letter unit (`Apt B`, `Bldg C`, `Suite A`, `Gate D`).
    allow_single_letter && len == 1 && tok.as_bytes()[0].is_ascii_alphabetic()
}

fn parse_ordinal_floor(tok: &str) -> Option<String> {
    let stripped = tok
        .strip_suffix("st")
        .or_else(|| tok.strip_suffix("nd"))
        .or_else(|| tok.strip_suffix("rd"))
        .or_else(|| tok.strip_suffix("th"))?;
    let num: u32 = stripped.parse().ok()?;
    if (1..=160).contains(&num) {
        Some(num.to_string())
    } else {
        None
    }
}

fn detect_designator_unit(tokens: &[String]) -> Option<SubPremise> {
    let n = tokens.len();
    let mut primary: Option<SubPremise> = None;
    let mut i = 1;
    while i < n {
        let t = tokens[i].as_str();

        // Reversed ordinal floor (`"3rd floor"`, `"2nd fl"`) and Russian reversed floor (`"4 этаж"`).
        if matches!(t, "fl" | "floor" | "etazh") && i >= 2 {
            let rev_floor = if t == "etazh" {
                is_valid_floor_value(&tokens[i - 1]).then(|| tokens[i - 1].to_ascii_uppercase())
            } else {
                parse_ordinal_floor(&tokens[i - 1])
            };
            if let Some(fl_num) = rev_floor {
                // Ensure the ordinal isn't a numbered street like `"5th Ave"` (here next is `floor`,
                // so `"100 Main St 3rd Floor"` / `"ул. Комсомольская, д. 1, 4 этаж"` has address context before `i - 1`).
                if has_preceding_address_context(tokens, i - 1) {
                    let mask = bit(i - 1) | bit(i);
                    match &mut primary {
                        None => {
                            primary = Some(SubPremise {
                                unit_type: "Floor".to_string(),
                                display: format!("Floor {fl_num}"),
                                value: fl_num,
                                is_po_box: false,
                                token_mask: mask,
                            });
                        }
                        Some(p) => p.token_mask |= mask,
                    }
                    i += 1;
                    continue;
                }
            }
        }

        // Standard `<designator> <value>` (require `i + 1 < n`).
        if i + 1 >= n {
            i += 1;
            continue;
        }
        let next = &tokens[i + 1];
        if is_likely_trailing_postal(tokens, i + 1) {
            i += 1;
            continue;
        }

        if let Some(canon) = canonical_unambiguous_designator(t) {
            let valid_val = if canon == "Floor" {
                is_valid_floor_value(next)
            } else {
                is_valid_unit_value(next, true)
            };
            if valid_val {
                let mask = bit(i) | bit(i + 1);
                match &mut primary {
                    None => {
                        let val = next.to_ascii_uppercase();
                        primary = Some(SubPremise {
                            unit_type: canon.to_string(),
                            display: format!("{canon} {val}"),
                            value: val,
                            is_po_box: false,
                            token_mask: mask,
                        });
                    }
                    Some(p) => p.token_mask |= mask,
                }
                i += 2;
                continue;
            }
        } else if let Some(canon) = canonical_contextual_designator(t) {
            // Protect landmark names (`"Golden Gate Bridge"`, `"Empire State Building"`,
            // `"Grand Central Terminal"`, `"Space Needle"`, `"Rainbow Room"`).
            let prev = tokens[i - 1].as_str();
            let landmark_prefix = matches!(
                prev,
                "golden" | "state" | "central" | "empire" | "rainbow" | "world" | "trade" | "chrysler"
            );
            if !landmark_prefix
                && has_preceding_address_context(tokens, i)
                && is_valid_unit_value(next, matches!(canon, "Bldg" | "Gate" | "Terminal"))
            {
                let mask = bit(i) | bit(i + 1);
                match &mut primary {
                    None => {
                        let val = next.to_ascii_uppercase();
                        primary = Some(SubPremise {
                            unit_type: canon.to_string(),
                            display: format!("{canon} {val}"),
                            value: val,
                            is_po_box: false,
                            token_mask: mask,
                        });
                    }
                    Some(p) => p.token_mask |= mask,
                }
                i += 2;
                continue;
            }
        }
        i += 1;
    }
    primary
}

fn detect_leading_slash_unit(raw_query: &str, tokens: &[String]) -> Option<SubPremise> {
    if !raw_query.contains('/') || tokens.len() < 4 {
        return None;
    }
    let bytes = raw_query.as_bytes();
    let n = bytes.len();
    let mut pos = 0usize;
    while let Some(rel) = raw_query[pos..].find('/') {
        let slash = pos + rel;
        pos = slash + 1;
        if slash == 0 || slash + 1 >= n {
            continue;
        }
        // Extract contiguous alphanumeric token immediately before and after `/`.
        let mut u_start = slash;
        while u_start > 0 && bytes[u_start - 1].is_ascii_alphanumeric() {
            u_start -= 1;
        }
        let mut h_end = slash + 1;
        while h_end < n && bytes[h_end].is_ascii_alphanumeric() {
            h_end += 1;
        }
        let u_raw = &raw_query[u_start..slash];
        let h_raw = &raw_query[slash + 1..h_end];
        // Never match dates (`12/05/2024`) or trailing slashes.
        if h_end < n && bytes[h_end] == b'/' {
            continue;
        }
        // Only match at query start or immediately after a clause separator (`,`, `;`, `\n`) —
        // never after a house number (`123 1/2 Main St`) or after a street name (`Via Roma 12/4`).
        let before_trimmed = raw_query[..u_start].trim_end();
        let at_clause_start = before_trimmed.is_empty()
            || before_trimmed
                .as_bytes()
                .last()
                .is_some_and(|&b| matches!(b, b',' | b';' | b'\n'));
        if !at_clause_start {
            continue;
        }
        if u_raw.is_empty()
            || u_raw.len() > 4
            || h_raw.is_empty()
            || h_raw.len() > 5
            || !h_raw.bytes().all(|b| b.is_ascii_digit())
            || !(u_raw.bytes().any(|b| b.is_ascii_digit())
                || u_raw.eq_ignore_ascii_case("g")
                || u_raw.eq_ignore_ascii_case("b"))
        {
            continue;
        }
        // Preserve consecutive same-parity street ranges written with a slash (`12/14 High St`).
        if let (Ok(n1), Ok(n2)) = (u_raw.parse::<u32>(), h_raw.parse::<u32>()) {
            if n1 >= 2 && n2 > n1 && (n2 - n1) <= 4 && (n1 % 2 == n2 % 2) {
                continue;
            }
        }
        let u_norm = u_raw.to_ascii_lowercase();
        let h_norm = h_raw.to_ascii_lowercase();
        let before_toks = crate::tokenize(before_trimmed);
        let idx = before_toks.len();
        if idx + 2 < tokens.len()
            && tokens[idx] == u_norm
            && tokens[idx + 1] == h_norm
            && tokens[idx + 2]
                .as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_alphabetic())
            && !is_likely_trailing_postal(tokens, idx + 1)
        {
            let val = u_raw.to_ascii_uppercase();
            return Some(SubPremise {
                unit_type: "Unit".to_string(),
                display: format!("Unit {val}"),
                value: val,
                is_po_box: false,
                token_mask: bit(idx),
            });
        }
    }
    None
}

fn detect_hash_unit(raw_query: &str, tokens: &[String]) -> Option<SubPremise> {
    let bytes = raw_query.as_bytes();
    for (pos, &b) in bytes.iter().enumerate() {
        if b != b'#' || pos == 0 {
            continue;
        }
        let rest = raw_query[pos + 1..].trim_start();
        let raw_val: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect();
        let norm_val = normalize_attribute(&raw_val);
        if norm_val.is_empty() || norm_val.contains(' ') {
            continue;
        }
        if !is_valid_unit_value(&norm_val, true) {
            continue;
        }
        // Match the normalized `#val` token at position >= 2 ONLY when a preceding digit token
        // (primary house number) already exists — never stripping the primary house number on
        // Latin American / European addresses like `"Av. Reforma #250, Mexico"` or `"Main St #45"`.
        if let Some((idx, _)) = tokens
            .iter()
            .enumerate()
            .skip(2)
            .find(|&(ti, tok)| *tok == norm_val && !is_likely_trailing_postal(tokens, ti))
        {
            let has_preceding_digit = tokens[..idx]
                .iter()
                .any(|t| t.bytes().any(|b| b.is_ascii_digit()));
            if has_preceding_digit && has_preceding_address_context(tokens, idx) {
                let val = norm_val.to_ascii_uppercase();
                return Some(SubPremise {
                    unit_type: "Unit".to_string(),
                    display: format!("Unit {val}"),
                    value: val,
                    is_po_box: false,
                    token_mask: bit(idx),
                });
            }
        }
    }
    None
}

fn detect_standalone_suffix_unit(tokens: &[String]) -> Option<SubPremise> {
    let n = tokens.len();
    for i in 2..n {
        let canon = match tokens[i].as_str() {
            "bsmt" | "basement" => "Bsmt",
            "penthouse" | "ph" => "PH",
            _ => continue,
        };
        if has_preceding_address_context(tokens, i) {
            return Some(SubPremise {
                unit_type: canon.to_string(),
                value: String::new(),
                display: canon.to_string(),
                is_po_box: false,
                token_mask: bit(i),
            });
        }
    }
    None
}

/// Compute a bitmask of non-geographic web-address noise tokens that should NOT generate entity
/// spans, hijack house-number extraction, or inflate conflicting-token penalties — without
/// polluting structured `components.unit`:
/// - French postal routing markers (`CEDEX`, `CEDEX 01`, `BP 123`, `CS 456`)
/// - Explicit telephone/fax suffixes (`Tel: 512-555-1234`, `Phone ...`, trailing `(512) 555-0199`)
/// - Spanish post-address floor/door/local qualifiers (`Local 2`, `Planta 3`, `Piso 2`, `Puerta A`,
///   `Bajo`, `Entresuelo`, `Izq`, `Dcha`)
pub fn compute_web_noise_mask(raw_query: &str, tokens: &[String]) -> u64 {
    let n = tokens.len();
    if n < 3 {
        return 0;
    }
    let mut mask = 0u64;
    // 0. Descriptive parenthetical notes after an address (`"123 Main St, Austin, TX 78701 (Near Downtown)"`,
    //    `"123 Main St (Corner of 2nd Ave), Austin TX"`, `"Calle Mayor 12 (Edificio Norte), Madrid"`),
    //    masked BEFORE span building so they never generate spurious neighbourhood/POI AMRs or false
    //    house numbers. Short 1-token disambiguators (`Paris (TX)`), multi-word country/state names
    //    (`San Jose (United States)`), and transit lines (`Hammersmith (H&C Line) Underground Station`)
    //    are preserved.
    if raw_query.contains('(') && raw_query.contains(')') {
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
            let is_trailing_paren = !after.chars().any(|c| c.is_alphanumeric());
            if before.chars().any(|c| c.is_alphanumeric()) {
                let before_toks = crate::tokenize(before);
                let inside_toks = crate::tokenize(inside);
                if before_toks.len() >= 2 && inside_toks.len() >= 2 {
                    let inside_joined = inside_toks.join(" ");
                    let is_multiword_admin = matches!(
                        inside_joined.as_str(),
                        "united states"
                            | "united states of america"
                            | "united kingdom"
                            | "new zealand"
                            | "south africa"
                            | "czech republic"
                            | "saudi arabia"
                            | "costa rica"
                            | "puerto rico"
                            | "hong kong"
                            | "south korea"
                            | "united arab emirates"
                            | "dominican republic"
                            | "el salvador"
                            | "sri lanka"
                            | "new york"
                            | "new jersey"
                            | "new mexico"
                            | "new hampshire"
                            | "north carolina"
                            | "south carolina"
                            | "north dakota"
                            | "south dakota"
                            | "west virginia"
                            | "rhode island"
                            | "british columbia"
                            | "nova scotia"
                            | "new brunswick"
                            | "new south wales"
                            | "western australia"
                            | "south australia"
                            | "northern territory"
                            | "sao paulo"
                            | "rio de janeiro"
                            | "minas gerais"
                            | "ile de france"
                            | "pais vasco"
                            | "comunidad de madrid"
                    );
                    let is_strict_note_cue = matches!(
                        inside_toks[0].as_str(),
                        "near" | "next" | "behind" | "opposite" | "across" | "adjacent"
                            | "formerly" | "aka" | "see" | "attn" | "entrance" | "corner"
                            | "esquina" | "esq" | "frente" | "junto" | "entre" | "face"
                            | "angle" | "edificio" | "edif" | "acceso" | "entrada"
                    );
                    let before_has_digit = before_toks
                        .iter()
                        .any(|t| t.bytes().any(|b| b.is_ascii_digit()));
                    let before_has_affix = before_toks
                        .iter()
                        .any(|t| crate::is_bare_street_affix(t));
                    let before_has_addr = before_toks.len() >= 3
                        && if is_trailing_paren {
                            before_has_digit || before_has_affix
                        } else {
                            before_has_digit && before_has_affix
                        };
                    if !is_multiword_admin
                        && (is_strict_note_cue || before_has_addr)
                        && before_toks.len() + inside_toks.len() <= tokens.len()
                    {
                        let start = before_toks.len();
                        if tokens[start..start + inside_toks.len()] == inside_toks[..] {
                            for idx in start..(start + inside_toks.len()) {
                                mask |= bit(idx);
                            }
                        }
                    }
                }
            }
            search_start = close + 1;
        }
    }
    let mut i = 0usize;
    while i < n {
        let t = tokens[i].as_str();
        // 1. French `CEDEX` (+ optional 1-2 digit delivery bureau number, e.g. `75001 Paris Cedex 01`).
        if t == "cedex" && i >= 2 {
            mask |= bit(i);
            if i + 1 < n
                && (1..=2).contains(&tokens[i + 1].len())
                && tokens[i + 1].bytes().all(|b| b.is_ascii_digit())
            {
                mask |= bit(i + 1);
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        // 2. French `BP <digits>` postal box prefix/suffix (never mask 2-letter Italian/Spanish
        //    province code `"CS"` before a 5-digit postcode like `"Cosenza, CS 87100"`!).
        if ((t == "bp"
            && i + 1 < n
            && (1..=4).contains(&tokens[i + 1].len())
            && tokens[i + 1].bytes().all(|b| b.is_ascii_digit())
            && !is_likely_trailing_postal(tokens, i + 1))
            || (t == "cs"
                && i + 1 < n
                && (1..=5).contains(&tokens[i + 1].len())
                && tokens[i + 1].bytes().all(|b| b.is_ascii_digit())
                && tokens.iter().any(|tk| tk == "cedex")))
            && n >= 5
        {
            mask |= bit(i) | bit(i + 1);
            i += 2;
            continue;
        }
        // 3. Explicit phone/fax label (`tel`, `phone`, `fax`) followed by >= 2 numeric groups.
        if matches!(t, "tel" | "phone" | "fax") && i >= 2 && i + 2 < n {
            let mut j = i + 1;
            let mut num_groups = 0usize;
            while j < n
                && tokens[j].len() <= 11
                && tokens[j].bytes().all(|b| b.is_ascii_digit())
            {
                num_groups += 1;
                j += 1;
            }
            if num_groups >= 2 || (num_groups == 1 && tokens[i + 1].len() >= 7) {
                for k in i..j {
                    mask |= bit(k);
                }
                i = j;
                continue;
            }
        }
        // 4. Trailing North American 10-digit phone sequence (`512 555 0199`) at end of query
        //    after preceding address context (never triggers on 3-digit + 3-digit + 4-digit unless
        //    strictly 3-3-4 at the end of a >= 6-token address query!).
        if i >= 4
            && i + 3 == n
            && tokens[i].len() == 3
            && tokens[i + 1].len() == 3
            && tokens[i + 2].len() == 4
            && tokens[i].bytes().all(|b| b.is_ascii_digit())
            && tokens[i + 1].bytes().all(|b| b.is_ascii_digit())
            && tokens[i + 2].bytes().all(|b| b.is_ascii_digit())
            && has_preceding_address_context(tokens, i)
        {
            mask |= bit(i) | bit(i + 1) | bit(i + 2);
            i += 3;
            continue;
        }
        // 5. Spanish post-address sub-premise markers (`Local 2`, `Planta 3`, `Piso 2`, `Puerta B`,
        //    `Bajo`, `Entresuelo`, `2º Izq`, `3º Dcha`) strictly after a street+number.
        if i >= 2 && has_preceding_address_context(tokens, i) {
            if matches!(t, "bajo" | "entresuelo" | "izq" | "izda" | "dcha" | "drcha") {
                mask |= bit(i);
                if matches!(t, "izq" | "izda" | "dcha" | "drcha")
                    && i >= 3
                    && (1..=2).contains(&tokens[i - 1].len())
                    && tokens[i - 1].bytes().all(|b| b.is_ascii_digit())
                    && tokens[i - 1].parse::<u32>().is_ok_and(|f| (1..=30).contains(&f))
                    && has_preceding_address_context(tokens, i - 1)
                {
                    mask |= bit(i - 1);
                }
                i += 1;
                continue;
            }
            if matches!(t, "local" | "planta" | "piso" | "puerta")
                && i + 1 < n
                && !is_likely_trailing_postal(tokens, i + 1)
                && is_valid_unit_value(&tokens[i + 1], true)
                && tokens[i + 1].len() <= 3
            {
                mask |= bit(i) | bit(i + 1);
                i += 2;
                continue;
            }
        }
        i += 1;
    }
    mask
}

/// Canonicalize an explicitly provided structured `unit` field (`"apt 4b"` -> `"Apt 4B"`,
/// `"#300"` -> `"Unit 300"`, `"ste 12"` -> `"Suite 12"`).
pub fn canonicalize_structured_unit(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let clean = trimmed.trim_start_matches('#').trim();
    let toks = crate::tokenize(clean);
    if toks.is_empty() {
        return None;
    }
    if let Some(pob) = detect_po_box(&toks) {
        return Some(pob.display);
    }
    if toks.len() >= 2 {
        if let Some(canon) = canonical_unambiguous_designator(&toks[0])
            .or_else(|| canonical_contextual_designator(&toks[0]))
        {
            let rest = toks[1..].join(" ").to_ascii_uppercase();
            return Some(format!("{canon} {rest}"));
        }
    }
    if toks.len() == 1 {
        let t = toks[0].as_str();
        if matches!(t, "bsmt" | "basement") {
            return Some("Bsmt".to_string());
        }
        if matches!(t, "ph" | "penthouse") {
            return Some("PH".to_string());
        }
        return Some(format!("Unit {}", t.to_ascii_uppercase()));
    }
    Some(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokenize;

    #[test]
    fn extracts_standard_units_po_boxes_and_hash_markers() {
        let q1 = "4865 Mission St Apt 4B, San Francisco, CA 94112";
        let u1 = extract_sub_premise(q1, &tokenize(q1)).unwrap();
        assert_eq!(u1.unit_type, "Apt");
        assert_eq!(u1.value, "4B");
        assert_eq!(u1.display, "Apt 4B");
        assert!(!u1.is_po_box);

        let q2 = "100 Main St Suite 300, Austin, TX 78701";
        let u2 = extract_sub_premise(q2, &tokenize(q2)).unwrap();
        assert_eq!(u2.display, "Suite 300");

        let q3 = "4865 Mission St #2B, San Francisco, CA 94112";
        let u3 = extract_sub_premise(q3, &tokenize(q3)).unwrap();
        assert_eq!(u3.display, "Unit 2B");

        let q4 = "P.O. Box 1234, San Francisco, CA 94112";
        let u4 = extract_sub_premise(q4, &tokenize(q4)).unwrap();
        assert!(u4.is_po_box);
        assert_eq!(u4.unit_type, "PO Box");
        assert_eq!(u4.value, "1234");
        assert_eq!(u4.display, "PO Box 1234");

        let q5 = "200 Park Ave 3rd Floor, New York, NY 10166";
        let u5 = extract_sub_premise(q5, &tokenize(q5)).unwrap();
        assert_eq!(u5.display, "Floor 3");

        let q6 = "500 Airport Blvd Terminal 2 Gate B12, San Francisco, CA";
        let u6 = extract_sub_premise(q6, &tokenize(q6)).unwrap();
        assert_eq!(u6.display, "Terminal 2");

        let q7 = "123 Main St Bsmt, Chicago, IL 60601";
        let u7 = extract_sub_premise(q7, &tokenize(q7)).unwrap();
        assert_eq!(u7.display, "Bsmt");
    }

    #[test]
    fn protects_famous_landmarks_and_zip_codes() {
        for landmark in [
            "Golden Gate Bridge, San Francisco",
            "Empire State Building, New York 10118",
            "Grand Central Terminal, New York",
            "Space Needle, Seattle",
            "350 5th Ave, New York, NY 10118",
            "Pier 39, San Francisco, CA",
        ] {
            let toks = tokenize(landmark);
            assert_eq!(
                extract_sub_premise(landmark, &toks),
                None,
                "should not misclassify landmark {landmark:?}"
            );
        }
    }

    #[test]
    fn extracts_multi_unit_masks_and_cjk_floors() {
        // Multiple unit designators in a single address must all be absorbed into `token_mask`.
        let q1 = "4545 S Lamar Blvd Unit 750 Bldg 7, Austin, TX 78745";
        let toks1 = tokenize(q1);
        let u1 = extract_sub_premise(q1, &toks1).unwrap();
        assert_eq!(u1.display, "Unit 750");
        assert_eq!(u1.token_mask.count_ones(), 4, "expected Unit+750+Bldg+7 masked, got {:b}", u1.token_mask);

        let q2 = "500 Airport Blvd Terminal 2 Gate B12, San Francisco, CA";
        let toks2 = tokenize(q2);
        let u2 = extract_sub_premise(q2, &toks2).unwrap();
        assert_eq!(u2.display, "Terminal 2");
        assert_eq!(u2.token_mask.count_ones(), 4, "expected Terminal+2+Gate+B12 masked");

        // CJK floor/room suffixes (Taiwan/Japan/China)
        let q3 = "台北市內湖區內湖路1段607號4樓";
        let toks3 = tokenize(q3);
        let u3 = extract_sub_premise(q3, &toks3).unwrap();
        assert_eq!(u3.unit_type, "Floor");
        assert_eq!(u3.value, "4");
        assert!(u3.token_mask != 0);

        let q4 = "台北市內湖區陽光街360號6樓之1";
        let toks4 = tokenize(q4);
        let u4 = extract_sub_premise(q4, &toks4).unwrap();
        assert_eq!(u4.unit_type, "Floor");
        assert!(u4.token_mask.count_ones() >= 2, "expected floor+sub-unit tokens masked");

        // Leading commercial sub-premises (Australia/UK/Singapore/US)
        let q5 = "Part Ground , 226 Swanston Street MELBOURNE 3000, VIC, Australia";
        let u5 = extract_sub_premise(q5, &tokenize(q5)).unwrap();
        assert_eq!(u5.display, "Part Ground");
        assert_eq!(u5.token_mask, 0b11);

        let q6 = "Level 5, 100 George Street, Sydney NSW 2000";
        let u6 = extract_sub_premise(q6, &tokenize(q6)).unwrap();
        assert_eq!(u6.display, "Level 5");
        assert_eq!(u6.token_mask, 0b11);

        let q7 = "Shop 4, 50 Queen Street, Auckland";
        let u7 = extract_sub_premise(q7, &tokenize(q7)).unwrap();
        assert_eq!(u7.display, "Shop 4");

        let q8 = "Flat 3B, 10 Downing Street, London SW1A 2AA";
        let u8 = extract_sub_premise(q8, &tokenize(q8)).unwrap();
        assert_eq!(u8.display, "Flat 3B");

        // Guard against stripping standalone landmark / place names
        assert_eq!(extract_sub_premise("Ground Zero, New York", &tokenize("Ground Zero, New York")), None);
        assert_eq!(extract_sub_premise("Flat Rock, Michigan", &tokenize("Flat Rock, Michigan")), None);
    }

    #[test]
    fn protects_florida_state_and_zip_before_country() {
        // `"FL <5-digit ZIP> US"` must NEVER be parsed as `"Floor <ZIP>"`.
        let q1 = "114 Lake Emerald Dr #310 Oakland Park FL 33309 US";
        let toks1 = tokenize(q1);
        let u1 = extract_sub_premise(q1, &toks1).unwrap();
        assert_eq!(u1.display, "Unit 310");
        let fl_idx = toks1.iter().position(|t| t == "fl").unwrap();
        let zip_idx = toks1.iter().position(|t| t == "33309").unwrap();
        assert_eq!(u1.token_mask & (1u64 << fl_idx), 0, "FL must remain unmasked");
        assert_eq!(u1.token_mask & (1u64 << zip_idx), 0, "33309 must remain unmasked");

        let q2 = "6800 Cypress Rd 209 Plantation FL 33317 US";
        let toks2 = tokenize(q2);
        assert_eq!(extract_sub_premise(q2, &toks2), None);

        let q3 = "200 Brickell Ave Fl 12, Miami FL 33131-1234 USA";
        let toks3 = tokenize(q3);
        let u3 = extract_sub_premise(q3, &toks3).unwrap();
        assert_eq!(u3.display, "Floor 12");
        let zip3_idx = toks3.iter().position(|t| t == "33131").unwrap();
        assert_eq!(u3.token_mask & (1u64 << zip3_idx), 0);

        // Russian forward and reversed floor markers (`этаж 1`, `4 этаж`).
        let q4 = "Электросталь, ул. Комсомольская, д. 1, 4 этаж Россия";
        let u4 = extract_sub_premise(q4, &tokenize(q4)).unwrap();
        assert_eq!(u4.display, "Floor 4");

        let q5 = "Россия, г Москва, ш Варшавское, д 36, этаж 1 г Москва";
        let u5 = extract_sub_premise(q5, &tokenize(q5)).unwrap();
        assert_eq!(u5.display, "Floor 1");
    }

    #[test]
    fn masks_mid_address_parentheticals_and_preserves_disambiguators() {
        let q1 = "123 Main St (Corner of 2nd Ave), Austin, TX 78701";
        let t1 = tokenize(q1);
        let m1 = compute_web_noise_mask(q1, &t1);
        let corner_i = t1.iter().position(|t| t == "corner").unwrap();
        let ave_i = t1.iter().position(|t| t == "ave").unwrap();
        assert_ne!(m1 & (1u64 << corner_i), 0);
        assert_ne!(m1 & (1u64 << ave_i), 0);

        let q2 = "Calle Mayor 12 (Edificio Norte), 28013 Madrid";
        let t2 = tokenize(q2);
        let m2 = compute_web_noise_mask(q2, &t2);
        let edif_i = t2.iter().position(|t| t == "edificio").unwrap();
        assert_ne!(m2 & (1u64 << edif_i), 0);

        // Preserve 1-token disambiguators and transit-line parentheticals.
        let q3 = "Paris (TX) USA";
        assert_eq!(compute_web_noise_mask(q3, &tokenize(q3)), 0);
        let q4 = "Hammersmith (H&C Line) Underground Station, London";
        assert_eq!(compute_web_noise_mask(q4, &tokenize(q4)), 0);

        // Bidirectional trailing house range parsing must NOT fuse across a comma.
        let q5 = "Calle Mayor 12-14, 28013 Madrid";
        let t5 = tokenize(q5);
        let cb5 = crate::query_parse::compute_clause_break_mask(q5, &t5);
        let r5 = crate::query_parse::parse_adjacent_house_range_span(&t5, 2, 0, 2, 200, cb5, 0);
        assert_eq!(r5, Some(("12-14".to_string(), "14".to_string(), 3)));

        let q6 = "Via Roma 12, 20121 Milano";
        let t6 = tokenize(q6);
        let cb6 = crate::query_parse::compute_clause_break_mask(q6, &t6);
        let r6 = crate::query_parse::parse_adjacent_house_range_span(&t6, 2, 0, 2, 200, cb6, 0);
        assert_eq!(r6, None);

        // Latin American / European `#<hn>` must NOT be stripped as a secondary unit when no prior HN exists.
        let q7 = "Av. Reforma #250, Ciudad de Mexico";
        assert_eq!(extract_sub_premise(q7, &tokenize(q7)), None);
    }
}
