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
    detect_standalone_suffix_unit(tokens)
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
        "fl" | "floor" => Some("Floor"),
        "bldg" => Some("Bldg"),
        "rm" => Some("Room"),
        "spc" => Some("Space"),
        "trlr" | "trailer" => Some("Trlr"),
        "ph" | "penthouse" => Some("PH"),
        _ => None,
    }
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
        // or right after a 2-letter state code!
        if val_idx + 1 == tokens.len() {
            return true;
        }
    }
    false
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
    for i in 1..n {
        let t = tokens[i].as_str();

        // Reversed ordinal floor (`"3rd floor"`, `"2nd fl"`).
        if matches!(t, "fl" | "floor") && i >= 2 {
            if let Some(fl_num) = parse_ordinal_floor(&tokens[i - 1]) {
                // Ensure the ordinal isn't a numbered street like `"5th Ave"` (here next is `floor`,
                // so `"100 Main St 3rd Floor"` has address context before `i - 1`).
                if has_preceding_address_context(tokens, i - 1) {
                    return Some(SubPremise {
                        unit_type: "Floor".to_string(),
                        display: format!("Floor {fl_num}"),
                        value: fl_num,
                        is_po_box: false,
                        token_mask: bit(i - 1) | bit(i),
                    });
                }
            }
        }

        // Standard `<designator> <value>` (require `i + 1 < n`).
        if i + 1 >= n {
            continue;
        }
        let next = &tokens[i + 1];
        if is_likely_trailing_postal(tokens, i + 1) {
            continue;
        }

        if let Some(canon) = canonical_unambiguous_designator(t) {
            if is_valid_unit_value(next, true) {
                let val = next.to_ascii_uppercase();
                return Some(SubPremise {
                    unit_type: canon.to_string(),
                    display: format!("{canon} {val}"),
                    value: val,
                    is_po_box: false,
                    token_mask: bit(i) | bit(i + 1),
                });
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
                let val = next.to_ascii_uppercase();
                return Some(SubPremise {
                    unit_type: canon.to_string(),
                    display: format!("{canon} {val}"),
                    value: val,
                    is_po_box: false,
                    token_mask: bit(i) | bit(i + 1),
                });
            }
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
        // Match the normalized `#val` token at position >= 2 (after house# + street).
        if let Some((idx, _)) = tokens
            .iter()
            .enumerate()
            .skip(2)
            .find(|&(ti, tok)| *tok == norm_val && !is_likely_trailing_postal(tokens, ti))
        {
            if has_preceding_address_context(tokens, idx) {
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
}
