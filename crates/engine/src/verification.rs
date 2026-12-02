use serde::{Deserialize, Serialize};
use texspace_ingest::Layer;
use texspace_text::{normalize_attribute, tokenize};

use crate::{SearchResponse, SearchResult};

/// Structured address components parsed deterministically from a resolved `SearchResult`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AddressComponents {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub housenumber: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub street: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locality: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub postcode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
}

/// Address verification, deliverability, and standardization diagnostics (Smarty/PostGrid/Radar parity).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct VerificationSummary {
    /// Deliverability/verification grade:
    /// `verified_parcel`, `verified_rooftop`, `verified_building`, `interpolated`,
    /// `po_box`, `intersection`, `poi`, `street_only`, `postcode_only`, `locality_only`, or `unverified`.
    pub status: String,
    /// True when the query resolved to a delivery-grade pinpoint (parcel, rooftop, building-snapped,
    /// interpolated address, or PO Box) with strong confidence and no unmapped house number conflict.
    pub deliverable: bool,
    /// Spatial precision tier (`parcel`, `rooftop`, `building`, `interpolated`, `po_box`,
    /// `intersection`, `poi`, `street`, `postcode`, `locality`, `region`, `unknown`).
    pub precision: String,
    /// Standardized multi-line postal address formatting.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub formatted_lines: Vec<String>,
    /// Structured address components parsed from the canonical matched record.
    pub components: AddressComponents,
    /// Machine-readable correction and normalization flags (e.g. `extracted_unit`,
    /// `corrected_postcode`, `corrected_city`, `corrected_street_typo`,
    /// `ignored_conflicting_tokens`, `interpolated_housenumber`, `romanized_script`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub corrections: Vec<String>,
}

fn is_postcode_segment(seg: &str) -> bool {
    let t = seg.trim();
    if t.is_empty() || t.len() > 14 {
        return false;
    }
    let compact: String = t.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.len() == 5 && compact.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    // US ZIP+4 (`94022-3630`), PL (`33-100`), BR (`01310-100`), JP (`100-0001`), CZ/SK/SE (`110 00`)
    if let Some((a, b)) = t.split_once('-') {
        if a.bytes().all(|c| c.is_ascii_digit())
            && b.bytes().all(|c| c.is_ascii_digit())
            && ((a.len() == 5 && b.len() == 4)
                || (a.len() == 2 && b.len() == 3)
                || (a.len() == 5 && b.len() == 3)
                || (a.len() == 3 && b.len() == 4))
        {
            return true;
        }
    }
    if compact.len() == 4 && compact.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    texspace_text::is_international_postal_token(&compact)
}

fn is_known_country(seg: &str) -> bool {
    matches!(
        seg.trim().to_ascii_lowercase().as_str(),
        "us" | "usa"
            | "united states"
            | "united states of america"
            | "uk"
            | "gb"
            | "united kingdom"
            | "great britain"
            | "ca"
            | "canada"
            | "au"
            | "australia"
            | "nz"
            | "new zealand"
            | "fr"
            | "france"
            | "de"
            | "germany"
            | "deutschland"
            | "nl"
            | "netherlands"
            | "nederland"
            | "es"
            | "spain"
            | "espana"
            | "españa"
            | "it"
            | "italy"
            | "italia"
            | "ch"
            | "switzerland"
            | "at"
            | "austria"
            | "be"
            | "belgium"
            | "pl"
            | "poland"
            | "se"
            | "sweden"
            | "no"
            | "norway"
            | "dk"
            | "denmark"
            | "fi"
            | "finland"
            | "ie"
            | "ireland"
            | "pt"
            | "portugal"
            | "cz"
            | "czechia"
            | "czech republic"
            | "sk"
            | "slovakia"
            | "hu"
            | "hungary"
            | "jp"
            | "japan"
            | "kr"
            | "south korea"
            | "tw"
            | "taiwan"
            | "sg"
            | "singapore"
            | "br"
            | "brazil"
            | "brasil"
            | "mx"
            | "mexico"
            | "méxico"
            | "in"
            | "india"
            | "cn"
            | "china"
    )
}

fn is_us_ca_au_region(seg: &str) -> bool {
    let low = seg.trim().to_ascii_lowercase();
    matches!(
        low.as_str(),
        "al" | "ak"
            | "az"
            | "ar"
            | "ca"
            | "co"
            | "ct"
            | "de"
            | "dc"
            | "fl"
            | "ga"
            | "hi"
            | "id"
            | "il"
            | "in"
            | "ia"
            | "ks"
            | "ky"
            | "la"
            | "me"
            | "md"
            | "ma"
            | "mi"
            | "mn"
            | "ms"
            | "mo"
            | "mt"
            | "ne"
            | "nv"
            | "nh"
            | "nj"
            | "nm"
            | "ny"
            | "nc"
            | "nd"
            | "oh"
            | "ok"
            | "or"
            | "pa"
            | "pr"
            | "ri"
            | "sc"
            | "sd"
            | "tn"
            | "tx"
            | "ut"
            | "vt"
            | "va"
            | "wa"
            | "wv"
            | "wi"
            | "wy"
            | "alabama"
            | "alaska"
            | "arizona"
            | "arkansas"
            | "california"
            | "colorado"
            | "connecticut"
            | "delaware"
            | "district of columbia"
            | "florida"
            | "georgia"
            | "hawaii"
            | "idaho"
            | "illinois"
            | "indiana"
            | "iowa"
            | "kansas"
            | "kentucky"
            | "louisiana"
            | "maine"
            | "maryland"
            | "massachusetts"
            | "michigan"
            | "minnesota"
            | "mississippi"
            | "missouri"
            | "montana"
            | "nebraska"
            | "nevada"
            | "new hampshire"
            | "new jersey"
            | "new mexico"
            | "new york"
            | "north carolina"
            | "north dakota"
            | "ohio"
            | "oklahoma"
            | "oregon"
            | "pennsylvania"
            | "puerto rico"
            | "rhode island"
            | "south carolina"
            | "south dakota"
            | "tennessee"
            | "texas"
            | "utah"
            | "vermont"
            | "virginia"
            | "washington"
            | "west virginia"
            | "wisconsin"
            | "wyoming"
            | "ontario"
            | "quebec"
            | "québec"
            | "british columbia"
            | "alberta"
            | "manitoba"
            | "saskatchewan"
            | "nova scotia"
            | "new brunswick"
            | "new south wales"
            | "victoria"
            | "queensland"
            | "western australia"
            | "south australia"
            | "tasmania"
            | "nsw"
            | "vic"
            | "qld"
            | "bc"
            | "on"
            | "qc"
            | "ab"
    )
}

fn strip_leading_hn(segment: &str, hn: &str) -> String {
    let trimmed = segment.trim();
    if let Some(rest) = trimmed.strip_prefix(hn) {
        let rest = rest.trim_start_matches([' ', ',', '-']);
        if !rest.is_empty() {
            return rest.to_string();
        }
    }
    let low_seg = trimmed.to_ascii_lowercase();
    let low_hn = hn.to_ascii_lowercase();
    if low_seg.starts_with(&low_hn) && trimmed.is_char_boundary(hn.len()) {
        let rest = trimmed[hn.len()..].trim_start_matches([' ', ',', '-']);
        if !rest.is_empty() {
            return rest.to_string();
        }
    }
    trimmed.to_string()
}

/// Extract structured address components from a resolved `SearchResult` without extra DB queries.
pub fn extract_components(res: &SearchResult) -> AddressComponents {
    let mut comp = AddressComponents {
        housenumber: res.housenumber.clone(),
        unit: res.unit.clone(),
        ..AddressComponents::default()
    };

    let parts: Vec<&str> = res
        .label
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();

    if parts.is_empty() {
        return comp;
    }

    match res.layer {
        Layer::Country => {
            comp.country = Some(parts[0].to_string());
            return comp;
        }
        Layer::Region => {
            comp.region = Some(parts[0].to_string());
            if let Some(last) = parts.get(1) {
                if is_known_country(last) {
                    comp.country = Some((*last).to_string());
                }
            }
            return comp;
        }
        Layer::PostalCode => {
            comp.postcode = Some(parts[0].to_string());
            for seg in parts.iter().skip(1) {
                if is_known_country(seg) {
                    comp.country = Some((*seg).to_string());
                } else if is_us_ca_au_region(seg) && comp.region.is_none() {
                    comp.region = Some((*seg).to_string());
                } else if comp.locality.is_none() {
                    comp.locality = Some((*seg).to_string());
                } else if comp.region.is_none() {
                    comp.region = Some((*seg).to_string());
                }
            }
            return comp;
        }
        Layer::Locality | Layer::Macrohood | Layer::Neighbourhood => {
            comp.locality = Some(parts[0].to_string());
            for seg in parts.iter().skip(1) {
                if is_postcode_segment(seg) && comp.postcode.is_none() {
                    comp.postcode = Some((*seg).to_string());
                } else if is_known_country(seg) {
                    comp.country = Some((*seg).to_string());
                } else if comp.region.is_none() {
                    comp.region = Some((*seg).to_string());
                }
            }
            return comp;
        }
        Layer::Address | Layer::Parcel | Layer::Street => {
            let mut first = parts[0].to_string();
            // Strip APN suffix like `(APN 1234-567)` if present
            if let Some(idx) = first.find(" (APN ") {
                first.truncate(idx);
            }
            let street = if let Some(hn) = &res.housenumber {
                strip_leading_hn(&first, hn)
            } else {
                first
            };
            // Strip trailing unit if already appended onto segment 0
            let street = if let Some(u) = &res.unit {
                street
                    .strip_suffix(u.as_str())
                    .map(|s| s.trim_end_matches([' ', ',']).to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(street)
            } else {
                street
            };
            if !street.is_empty() {
                comp.street = Some(street);
            }
        }
        _ => {
            // POI / Venue / Landmark / Campus / County — first segment is place name, parse tail context.
        }
    }

    let mut admin_tail: Vec<&str> = Vec::new();
    for seg in parts.iter().skip(1) {
        if let Some(u) = &res.unit {
            if seg.eq_ignore_ascii_case(u) {
                continue;
            }
        }
        if is_postcode_segment(seg) && comp.postcode.is_none() {
            comp.postcode = Some((*seg).to_string());
        } else if is_known_country(seg) && comp.country.is_none() {
            comp.country = Some((*seg).to_string());
        } else if is_us_ca_au_region(seg) && comp.region.is_none() {
            // Avoid mistaking "New York" city for NY state when another region segment follows.
            let is_nyc_city_before_state = seg.eq_ignore_ascii_case("new york")
                && parts
                    .iter()
                    .skip(1)
                    .any(|other| other.eq_ignore_ascii_case("ny"));
            if is_nyc_city_before_state {
                admin_tail.push(seg);
            } else {
                comp.region = Some((*seg).to_string());
            }
        } else {
            admin_tail.push(seg);
        }
    }

    if let Some(first_admin) = admin_tail.first() {
        // When both a sub-locality/borough and a city appear (e.g. `Manhattan, New York`),
        // prefer the broader city (`admin_tail.last()`) for `locality` unless it looks like a region.
        if admin_tail.len() >= 2 && comp.region.is_some() {
            comp.locality = Some((*admin_tail.last().unwrap()).to_string());
        } else {
            comp.locality = Some((*first_admin).to_string());
            if admin_tail.len() >= 2 && comp.region.is_none() {
                comp.region = Some((*admin_tail.last().unwrap()).to_string());
            }
        }
    }

    comp
}

/// Format standardized 1–3 line postal address lines from structured components and display name.
pub fn format_postal_lines(res: &SearchResult, comp: &AddressComponents) -> Vec<String> {
    let mut lines = Vec::new();
    let line1 = match (&comp.housenumber, &comp.street) {
        (Some(hn), Some(st)) => {
            if let Some(u) = &comp.unit {
                format!("{hn} {st} {u}")
            } else {
                format!("{hn} {st}")
            }
        }
        (None, Some(st)) => {
            if let Some(u) = &comp.unit {
                format!("{st} {u}")
            } else {
                st.clone()
            }
        }
        _ => {
            if let Some(u) = &comp.unit {
                if u.to_ascii_lowercase().starts_with("po box") {
                    u.clone()
                } else {
                    res.name.clone()
                }
            } else {
                res.name.clone()
            }
        }
    };
    if !line1.is_empty() {
        lines.push(line1);
    }

    let is_north_america = comp
        .region
        .as_deref()
        .is_some_and(is_us_ca_au_region)
        || comp
            .country
            .as_deref()
            .is_some_and(|c| matches!(c.to_ascii_lowercase().as_str(), "us" | "usa" | "united states" | "canada" | "australia"));

    let mut line2 = String::new();
    if is_north_america {
        if let Some(loc) = &comp.locality {
            line2.push_str(loc);
        }
        if let Some(reg) = &comp.region {
            if !line2.is_empty() {
                line2.push_str(", ");
            }
            line2.push_str(reg);
        }
        if let Some(pc) = &comp.postcode {
            if !line2.is_empty() {
                line2.push(' ');
            }
            line2.push_str(pc);
        }
    } else {
        if let Some(pc) = &comp.postcode {
            line2.push_str(pc);
        }
        if let Some(loc) = &comp.locality {
            if !line2.is_empty() {
                line2.push(' ');
            }
            line2.push_str(loc);
        }
        if let Some(reg) = &comp.region {
            if !line2.is_empty() {
                line2.push_str(", ");
            }
            line2.push_str(reg);
        }
    }
    if !line2.is_empty() && !lines.first().is_some_and(|l1| l1.eq_ignore_ascii_case(&line2)) {
        lines.push(line2);
    }
    if let Some(country) = &comp.country {
        if !lines.iter().any(|l| l.eq_ignore_ascii_case(country)) {
            lines.push(country.clone());
        }
    }
    lines
}

fn contains_non_latin_script(s: &str) -> bool {
    s.chars().any(|c| {
        !c.is_ascii()
            && (texspace_text::is_cjk_char(c)
                || ('\u{0400}'..='\u{052F}').contains(&c) // Cyrillic
                || ('\u{0370}'..='\u{03FF}').contains(&c) // Greek
                || ('\u{0590}'..='\u{06FF}').contains(&c) // Hebrew / Arabic
                || ('\u{0E00}'..='\u{0E7F}').contains(&c)) // Thai
    })
}

/// Build address verification, deliverability, standardization, and correction flags for a result.
pub fn build_verification(
    raw_query: &str,
    res: &SearchResult,
    field_conflicts: &[String],
) -> VerificationSummary {
    let components = extract_components(res);
    let formatted_lines = format_postal_lines(res, &components);

    let (status, precision, base_deliverable) = match res.match_level.as_str() {
        "parcel_apn" | "parcel" => ("verified_parcel", "parcel", true),
        "rooftop" => ("verified_rooftop", "rooftop", true),
        "interpolated_building" => ("verified_building", "building", true),
        "interpolated" => ("interpolated", "interpolated", true),
        "po_box" => ("po_box", "po_box", true),
        "intersection" => ("intersection", "intersection", false),
        "poi" => ("poi", "poi", false),
        "street" => ("street_only", "street", false),
        "postalcode" | "fallback_postalcode" => ("postcode_only", "postcode", false),
        "neighbourhood" | "locality" | "fallback_locality" => ("locality_only", "locality", false),
        "region" | "fallback_region" => ("unverified", "region", false),
        _ => ("unverified", "unknown", false),
    };

    let deliverable = base_deliverable
        && res.confidence >= 0.60
        && !field_conflicts.iter().any(|f| f == "housenumber");

    let mut corrections: Vec<String> = Vec::new();
    let push_unique = |list: &mut Vec<String>, flag: &str| {
        if !list.iter().any(|x| x == flag) {
            list.push(flag.to_string());
        }
    };

    if res.unit.is_some() {
        push_unique(&mut corrections, "extracted_unit");
    }
    if matches!(res.match_level.as_str(), "interpolated" | "interpolated_building") {
        push_unique(&mut corrections, "interpolated_housenumber");
    }
    if res.match_type == "rescued" {
        push_unique(&mut corrections, "corrected_street_typo");
    }
    if !res.conflicting_tokens.is_empty() {
        push_unique(&mut corrections, "ignored_conflicting_tokens");
    }
    if field_conflicts.iter().any(|f| f == "postalcode")
        || res
            .conflicting_tokens
            .iter()
            .any(|t| is_postcode_segment(t))
    {
        push_unique(&mut corrections, "corrected_postcode");
    }
    if field_conflicts.iter().any(|f| f == "locality")
        || (components.locality.is_some()
            && res
                .conflicting_tokens
                .iter()
                .any(|t| t.len() >= 3 && t.chars().all(|c| c.is_alphabetic())))
    {
        push_unique(&mut corrections, "corrected_city");
    }
    if field_conflicts.iter().any(|f| f == "region") {
        push_unique(&mut corrections, "corrected_region");
    }
    if contains_non_latin_script(raw_query) != contains_non_latin_script(&res.label) {
        push_unique(&mut corrections, "romanized_script");
    }

    // Detect input postcode differing from canonical resolved postcode even when not flagged in conflicts.
    if let Some(resolved_pc) = components.postcode.as_deref() {
        let res_pc_norm = normalize_attribute(resolved_pc);
        let q_tokens = tokenize(raw_query);
        let has_diff_zip = q_tokens.iter().any(|t| {
            t.len() == 5
                && t.bytes().all(|b| b.is_ascii_digit())
                && res.housenumber.as_deref() != Some(t.as_str())
                && !res_pc_norm.contains(t.as_str())
        });
        if has_diff_zip {
            push_unique(&mut corrections, "corrected_postcode");
        }
    }

    VerificationSummary {
        status: status.to_string(),
        deliverable,
        precision: precision.to_string(),
        formatted_lines,
        components,
        corrections,
    }
}

/// Compute UTF-8 character offset highlight spans `[start_char, end_char]` inside `label`
/// matching the user's typed autocomplete query tokens (case- and diacritic-insensitive).
pub fn compute_autocomplete_highlights(query: &str, label: &str) -> Vec<[usize; 2]> {
    let q_tokens = tokenize(query);
    if q_tokens.is_empty() || label.is_empty() {
        return Vec::new();
    }

    // Split label into alphanumeric word runs with character indices.
    let chars: Vec<char> = label.chars().collect();
    let mut word_spans: Vec<(usize, usize, String)> = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i].is_alphanumeric() {
            let start = i;
            while i < chars.len() && chars[i].is_alphanumeric() {
                i += 1;
            }
            let raw_word: String = chars[start..i].iter().collect();
            let norm = normalize_attribute(&raw_word);
            if !norm.is_empty() {
                word_spans.push((start, i, norm));
            }
        } else {
            i += 1;
        }
    }

    let mut spans: Vec<[usize; 2]> = Vec::new();
    for (w_start, w_end, w_norm) in &word_spans {
        let w_char_len = w_end - w_start;
        for qt in &q_tokens {
            if qt.is_empty() {
                continue;
            }
            if w_norm == qt {
                spans.push([*w_start, *w_end]);
                break;
            } else if w_norm.starts_with(qt.as_str()) {
                let match_len = qt.chars().count().min(w_char_len);
                if match_len > 0 {
                    spans.push([*w_start, *w_start + match_len]);
                    break;
                }
            }
        }
    }

    if spans.is_empty() {
        return spans;
    }
    spans.sort_unstable_by_key(|s| (s[0], s[1]));

    // Merge overlapping or single-space-separated contiguous spans (e.g. `"San Fran"` -> `[0, 8]`).
    let mut merged: Vec<[usize; 2]> = Vec::with_capacity(spans.len());
    for sp in spans {
        if let Some(last) = merged.last_mut() {
            if sp[0] <= last[1] {
                last[1] = last[1].max(sp[1]);
                continue;
            }
            if sp[0] == last[1] + 1 && chars.get(last[1]).is_some_and(|c| *c == ' ') {
                last[1] = sp[1];
                continue;
            }
        }
        merged.push(sp);
    }
    merged
}

/// Build a dedicated Smarty/Radar/PostGrid-style verification JSON envelope from a `SearchResponse`.
pub fn to_verify_json(
    resp: &SearchResponse,
    field_conflicts: &[String],
) -> serde_json::Value {
    let ms = (resp.timings.total_ms * 100.0).round() / 100.0;
    let Some(top) = resp.results.first() else {
        return serde_json::json!({
            "query": resp.query,
            "verified": false,
            "deliverable": false,
            "status": "unverified",
            "precision": "unknown",
            "confidence": 0.0,
            "corrections": [],
            "field_conflicts": field_conflicts,
            "alternatives": [],
            "ms": ms,
        });
    };

    let ver = build_verification(&resp.query, top, field_conflicts);
    let alternatives: Vec<serde_json::Value> = resp
        .results
        .iter()
        .skip(1)
        .take(4)
        .map(|alt| {
            let av = build_verification(&resp.query, alt, &[]);
            serde_json::json!({
                "label": alt.label,
                "status": av.status,
                "deliverable": av.deliverable,
                "confidence": (alt.confidence * 1000.0).round() / 1000.0,
                "lat": (alt.lat * 1e6).round() / 1e6,
                "lon": (alt.lon * 1e6).round() / 1e6,
                "formatted_lines": av.formatted_lines,
                "components": av.components,
            })
        })
        .collect();

    serde_json::json!({
        "query": resp.query,
        "verified": ver.deliverable,
        "deliverable": ver.deliverable,
        "status": ver.status,
        "precision": ver.precision,
        "match_level": top.match_level,
        "confidence": (top.confidence * 1000.0).round() / 1000.0,
        "label": top.label,
        "formatted_lines": ver.formatted_lines,
        "components": ver.components,
        "coordinates": {
            "lat": (top.lat * 1e6).round() / 1e6,
            "lon": (top.lon * 1e6).round() / 1e6,
        },
        "apn": top.apn,
        "corrections": ver.corrections,
        "field_conflicts": field_conflicts,
        "unmatched_tokens": top.unmatched_tokens,
        "conflicting_tokens": top.conflicting_tokens,
        "alternatives": alternatives,
        "ms": ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use texspace_ingest::Source;

    fn sample_result() -> SearchResult {
        SearchResult {
            entity_id: 1,
            source: Source::OpenAddresses,
            layer: Layer::Address,
            source_id: "addr:1".into(),
            name: "1735 Market Street".into(),
            label: "1735 Market Street, Philadelphia, 19103, Pennsylvania".into(),
            lat: 39.95338,
            lon: -75.16954,
            score: 11.2,
            confidence: 0.988,
            match_type: "address".into(),
            match_level: "rooftop".into(),
            housenumber: Some("1735".into()),
            unit: Some("Floor 52".into()),
            apn: None,
            parcel_geometry: None,
            matched_attributes: vec!["market st".into(), "philadelphia".into(), "19103".into()],
            matched_tokens: vec!["1735".into(), "market".into(), "st".into(), "philadelphia".into(), "19103".into()],
            unmatched_tokens: vec![],
            conflicting_tokens: vec![],
            rank_features: None,
            bbox: None,
            polygon: None,
            geometry: None,
            zoom: None,
        }
    }

    #[test]
    fn extracts_components_and_postal_lines_and_corrections() {
        let res = sample_result();
        let ver = build_verification(
            "1735 Market Street, 52nd Floor Philadelphia PA 19104",
            &res,
            &[],
        );
        assert_eq!(ver.status, "verified_rooftop");
        assert!(ver.deliverable);
        assert_eq!(ver.components.housenumber.as_deref(), Some("1735"));
        assert_eq!(ver.components.street.as_deref(), Some("Market Street"));
        assert_eq!(ver.components.unit.as_deref(), Some("Floor 52"));
        assert_eq!(ver.components.locality.as_deref(), Some("Philadelphia"));
        assert_eq!(ver.components.region.as_deref(), Some("Pennsylvania"));
        assert_eq!(ver.components.postcode.as_deref(), Some("19103"));
        assert_eq!(
            ver.formatted_lines,
            vec![
                "1735 Market Street Floor 52".to_string(),
                "Philadelphia, Pennsylvania 19103".to_string()
            ]
        );
        assert!(ver.corrections.contains(&"extracted_unit".to_string()));
        assert!(ver.corrections.contains(&"corrected_postcode".to_string()));
    }

    #[test]
    fn computes_checkout_autocomplete_highlights() {
        let h1 = compute_autocomplete_highlights("4865 Miss", "4865 Mission Street, San Francisco, 94112");
        assert_eq!(h1, vec![[0, 9]]);
        let h2 = compute_autocomplete_highlights("Marien Münch", "8 Marienplatz, Altstadt-Lehel, München, 80331");
        assert_eq!(h2, vec![[2, 8], [31, 36]]);
    }
}
