//! Direct WGS84 coordinate parsing (`"37.7749, -122.4194"`, `"35.6812N 139.7671E"`)
//! and pure-Rust Open Location Code (**Plus Code**) decoding (`"849VQHF7+5W"` -> `(37.7749, -122.4194)`).

const OLC_ALPHABET: &[u8; 20] = b"23456789CFGHJMPQRVWX";
const PAIR_RESOLUTIONS: [f64; 5] = [20.0, 1.0, 0.05, 0.0025, 0.000125];

/// Attempt to parse a raw query as either a direct WGS84 `(lat, lon)` coordinate pair
/// or a full Open Location Code (Plus Code).
/// Returns `Some((lat, lon, match_level))` where `match_level` is `"coordinate"` or `"plus_code"`.
pub fn parse_direct_coordinate(raw: &str) -> Option<(f64, f64, &'static str)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return None;
    }
    if let Some((lat, lon)) = decode_full_plus_code(trimmed) {
        return Some((lat, lon, "plus_code"));
    }
    if let Some((lat, lon)) = parse_lat_lon_pair(trimmed) {
        return Some((lat, lon, "coordinate"));
    }
    None
}

/// Parse `"37.7749, -122.4194"`, `"37.7749 -122.4194"`, `"(35.6812, 139.7671)"`,
/// or `"37.7749°N, 122.4194°W"`. Requires explicit decimal points (so normal street addresses
/// like `"4865 18th St"` or `"98-1234"` are never mistaken for coordinates).
fn parse_lat_lon_pair(raw: &str) -> Option<(f64, f64)> {
    let cleaned = raw.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ' '));
    let parts: Vec<&str> = if cleaned.contains(',') {
        cleaned
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect()
    } else {
        cleaned.split_whitespace().collect()
    };
    if parts.len() != 2 {
        return None;
    }
    // Require decimal precision on at least one coordinate so integer pairs never match.
    if !parts[0].contains('.') && !parts[1].contains('.') {
        return None;
    }
    let (lat, lat_hemi) = parse_signed_deg(parts[0])?;
    let (lon, lon_hemi) = parse_signed_deg(parts[1])?;
    if matches!(lat_hemi, Some('E' | 'W')) || matches!(lon_hemi, Some('N' | 'S')) {
        return None;
    }
    if (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon) {
        Some((lat, lon))
    } else {
        None
    }
}

fn parse_signed_deg(tok: &str) -> Option<(f64, Option<char>)> {
    let s = tok.trim().replace('°', "");
    if s.is_empty() {
        return None;
    }
    let bytes = s.as_bytes();
    let (num_str, hemi) = match bytes[bytes.len() - 1].to_ascii_uppercase() as char {
        h @ ('N' | 'S' | 'E' | 'W') => (s[..s.len() - 1].trim(), Some(h)),
        _ => match bytes[0].to_ascii_uppercase() as char {
            h @ ('N' | 'S' | 'E' | 'W') => (s[1..].trim(), Some(h)),
            _ => (s.as_str(), None),
        },
    };
    let mut val: f64 = num_str.parse().ok()?;
    if !val.is_finite() {
        return None;
    }
    if matches!(hemi, Some('S' | 'W')) && val > 0.0 {
        val = -val;
    }
    Some((val, hemi))
}

/// Decode a full Open Location Code (Plus Code) such as `"849VQHF7+5W"` or `"8Q7XMQJ9+X7"`
/// into its center `(lat, lon)`.
pub fn decode_full_plus_code(raw: &str) -> Option<(f64, f64)> {
    decode_full_plus_code_bounds(raw).map(|(lat, lon, _, _, _, _)| (lat, lon))
}

/// Decode a full Open Location Code (Plus Code) into `(lat, lon, min_lat, min_lon, max_lat, max_lon)`.
pub fn decode_full_plus_code_bounds(raw: &str) -> Option<(f64, f64, f64, f64, f64, f64)> {
    let s = raw.trim().to_ascii_uppercase();
    let plus_pos = s.find('+')?;
    // Full OLC codes have 8 characters before `+` (padding `0` allowed in positions 2..8)
    // and 0..=7 characters after `+`.
    if plus_pos != 8 {
        return None;
    }
    if s.len() < 9 || s.len() > 16 || s[plus_pos + 1..].contains('+') {
        return None;
    }

    let mut clean: Vec<u8> = Vec::with_capacity(s.len() - 1);
    for (idx, b) in s.bytes().enumerate() {
        if idx == plus_pos {
            continue;
        }
        if b == b'0' {
            if !(2..=7).contains(&idx) {
                return None;
            }
            continue;
        }
        olc_digit(b)?;
        clean.push(b);
    }
    if clean.len() < 2 {
        return None;
    }
    // Validate first pair lies within WGS84 latitude/longitude grid bounds.
    let first_lat = olc_digit(clean[0])?;
    let first_lon = olc_digit(clean[1])?;
    if first_lat >= 9 || first_lon >= 18 {
        return None;
    }

    let mut lat_lo = -90.0f64;
    let mut lon_lo = -180.0f64;
    let mut lat_res = 20.0f64;
    let mut lon_res = 20.0f64;

    let pair_len = clean.len().min(10);
    let mut i = 0;
    while i + 1 < pair_len {
        let res = PAIR_RESOLUTIONS[i / 2];
        lat_lo += (olc_digit(clean[i])? as f64) * res;
        lon_lo += (olc_digit(clean[i + 1])? as f64) * res;
        lat_res = res;
        lon_res = res;
        i += 2;
    }

    // Optional grid refinement beyond 10 chars (4x5 subgrid per char)
    for &b in clean.iter().skip(10).take(5) {
        let d = olc_digit(b)?;
        let row = d / 4;
        let col = d % 4;
        lat_res /= 5.0;
        lon_res /= 4.0;
        lat_lo += (row as f64) * lat_res;
        lon_lo += (col as f64) * lon_res;
    }

    let min_lat = lat_lo.clamp(-90.0, 90.0);
    let min_lon = lon_lo.clamp(-180.0, 180.0);
    let max_lat = (lat_lo + lat_res).clamp(-90.0, 90.0);
    let max_lon = (lon_lo + lon_res).clamp(-180.0, 180.0);
    let lat = ((min_lat + max_lat) * 0.5).clamp(-90.0, 90.0);
    let lon = ((min_lon + max_lon) * 0.5).clamp(-180.0, 180.0);
    Some((lat, lon, min_lat, min_lon, max_lat, max_lon))
}

fn olc_digit(b: u8) -> Option<usize> {
    OLC_ALPHABET.iter().position(|&c| c == b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_direct_coordinates_and_ignores_addresses() {
        let (la, lo, kind) = parse_direct_coordinate("37.7749, -122.4194").unwrap();
        assert_eq!(kind, "coordinate");
        assert!((la - 37.7749).abs() < 1e-6);
        assert!((lo - (-122.4194)).abs() < 1e-6);

        let (la2, lo2, _) = parse_direct_coordinate("35.6812°N, 139.7671°E").unwrap();
        assert!((la2 - 35.6812).abs() < 1e-6);
        assert!((lo2 - 139.7671).abs() < 1e-6);

        let (la3, lo3, _) = parse_direct_coordinate("37.7204N 122.4376W").unwrap();
        assert!((la3 - 37.7204).abs() < 1e-6);
        assert!((lo3 - (-122.4376)).abs() < 1e-6);

        assert!(parse_direct_coordinate("4865 Mission St").is_none());
        assert!(parse_direct_coordinate("98 1234").is_none());
    }

    #[test]
    fn decodes_full_plus_codes_accurately() {
        // Googleplex Mountain View: 849VCWC8+R9 (~37.4220, -122.0841)
        let (la, lo, kind) = parse_direct_coordinate("849VCWC8+R9").unwrap();
        assert_eq!(kind, "plus_code");
        assert!((la - 37.4220).abs() < 0.001, "lat={la}");
        assert!((lo - (-122.0841)).abs() < 0.001, "lon={lo}");

        // Tokyo Station: 8Q7XMQJ9+X7 (~35.6812, 139.7671)
        let (tla, tlo, _) = parse_direct_coordinate("8Q7XMQJ9+X7").unwrap();
        assert!((tla - 35.6812).abs() < 0.005, "tla={tla}");
        assert!((tlo - 139.7671).abs() < 0.005, "tlo={tlo}");
    }
}
