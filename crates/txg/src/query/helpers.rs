//! Shared, single-source-of-truth query classification, verified-mask, and entity helpers.

use s2rst::s2::CellId;
use texspace_spatial::{Footprint, haversine_meters};
use texspace_text::normalize_attribute;
use texspace_text::query_parse::{
    attr_has_street_suffix, expand_metro_and_territory_code, is_airport_keyword,
    is_airport_qualifier,
};

use crate::format::{AttrPostings, AttrRow, TxgEntity};
use super::house::{Interp, MatchedAmr};
use super::rank::SOURCE_OVERTURE;
use super::types::{LAYER_COUNTRY, LAYER_LOCALITY, LAYER_REGION, LAYER_VENUE, is_macro_admin_layer};

pub(super) const SOURCE_CANONICAL: u8 = 3;

#[inline]
pub(super) fn is_commercial_or_overture_poi(e: &TxgEntity) -> bool {
    e.source == SOURCE_OVERTURE || (e.source == 1 && e.layer == LAYER_VENUE)
}

/// Token index immediately following the first comma/clause break, or `0` if none.
#[inline]
pub(super) fn first_clause_break(clause_break_mask: u64) -> usize {
    if clause_break_mask != 0 {
        (clause_break_mask.trailing_zeros() as usize) + 1
    } else {
        0
    }
}

/// True if a multi-token span `[start .. start + len)` crosses an explicit comma/clause break.
#[inline]
pub(super) fn span_crosses_clause_break(start: usize, len: usize, clause_break_mask: u64) -> bool {
    len >= 2
        && (start..(start + len - 1))
            .any(|i| i < 64 && (clause_break_mask & (1u64 << i)) != 0)
}

/// True for standalone 3-letter IATA airport queries (`"lhr"`, `"bio airport"`).
#[inline]
pub(super) fn is_iata_query(tokens: &[String]) -> bool {
    let first_is_iata = tokens
        .first()
        .is_some_and(|t| t.len() == 3 && t.bytes().all(|b| b.is_ascii_alphabetic()));
    first_is_iata && (tokens.len() == 1 || (tokens.len() == 2 && tokens[1] == "airport"))
}

/// True if `e` is an authoritative country, major region, or major city matched via its
/// canonical name, a descriptive alias (`len >= 4`, or `len >= 3` for countries), or an explicit
/// metro/territory code expansion of `q_norm`.
#[inline]
pub(super) fn is_authoritative_major_macro_match(
    e: &TxgEntity,
    amr_norm: &str,
    q_norm: &str,
) -> bool {
    let pop = e.popularity();
    is_macro_admin_layer(e.layer)
        && (e.layer == LAYER_COUNTRY
            || (e.layer == LAYER_REGION && pop >= 0.72)
            || (e.layer == LAYER_LOCALITY && pop >= 0.78))
        && (normalize_attribute(&e.name) == amr_norm
            || amr_norm.contains(' ')
            || (e.layer == LAYER_COUNTRY && amr_norm.len() >= 3)
            || expand_metro_and_territory_code(q_norm).contains(&amr_norm))
}

/// True if any query token is an aviation facility keyword (`"airport"`, `"flughafen"`, ...).
#[inline]
pub(super) fn query_mentions_airport(tokens: &[String]) -> bool {
    tokens.iter().any(|t| is_airport_keyword(t))
}

/// Long 4+ token spans starting with a house number or containing a 5-digit ZIP never exist as
/// monolithic `ATTR` keys (`"10 downing street london"`).
#[inline]
pub(super) fn should_skip_long_span(tokens: &[String], start: usize, len: usize) -> bool {
    if len < 4 {
        return false;
    }
    let first_is_hn = tokens
        .get(start)
        .is_some_and(|t| !t.is_empty() && t.len() <= 5 && t.bytes().all(|b| b.is_ascii_digit()));
    let has_zip = (start..(start + len).min(tokens.len())).any(|idx| {
        let t = &tokens[idx];
        t.len() == 5 && t.bytes().all(|b| b.is_ascii_digit())
    });
    first_is_hn || has_zip
}

/// True if `interp` contains at least one narrow AMR alongside a broad macro container.
#[inline]
pub(super) fn interp_has_narrow_amr(interp: &Interp, amrs: &[MatchedAmr]) -> bool {
    interp.amr_indices.len() >= 2
        && interp.amr_indices.iter().any(|&ai| {
            let row = &amrs[ai].row;
            row.entity_count <= 4_000 || row.footprint.area_steradians() < 1.0e-3
        })
}

/// True if a spilled broad non-street macro-admin (`"us"`, `"ca"`) was intentionally skipped during
/// posting materialization because a narrow AMR already anchors `interp`.
#[inline]
pub(super) fn is_skipped_broad_admin(row: &AttrRow, has_narrow_amr: bool) -> bool {
    has_narrow_amr
        && !matches!(row.postings, AttrPostings::Inline(_))
        && !attr_has_street_suffix(&row.norm)
        && row.entity_count > 4_000
        && row.footprint.area_steradians() > 1.0e-3
}

/// Compute the verified covered-token bitmask for an interpretation: an AMR counts ONLY if it
/// materialized `>= 1` entity inside `interp.focus` (or was an intentionally skipped broad macro).
pub(super) fn verified_interp_mask(
    interp: &Interp,
    per_amr: &[Vec<u32>],
    amrs: &[MatchedAmr],
    exact_streets_only: bool,
) -> u64 {
    let has_narrow = interp_has_narrow_amr(interp, amrs);
    let mut vm = 0u64;
    for (&ai, hids) in interp.amr_indices.iter().zip(per_amr.iter()) {
        let row = &amrs[ai].row;
        if exact_streets_only && !amrs[ai].exact && attr_has_street_suffix(&row.norm) {
            continue;
        }
        if !hids.is_empty() || is_skipped_broad_admin(row, has_narrow) {
            vm |= amrs[ai].mask;
        }
    }
    vm
}

/// True when a non-canonical airport campus duplicates a canonical airport within `1.5..75 km`
/// sharing a distinctive word (`> 3` chars, non-qualifier).
pub(super) fn is_canonical_airport_duplicate(
    name_norm: &str,
    lat: f64,
    lon: f64,
    shard_canonical_airports: &[(String, f64, f64)],
) -> bool {
    shard_canonical_airports.iter().any(|(cn, cla, clo)| {
        let d = haversine_meters(lat, lon, *cla, *clo);
        d > 1_500.0
            && d <= 75_000.0
            && (cn == name_norm
                || name_norm.split_whitespace().any(|w| {
                    w.len() >= 4
                        && !is_airport_keyword(w)
                        && !is_airport_qualifier(w)
                        && cn.split_whitespace().any(|cw| cw == w)
                }))
    })
}

/// Append `fence` to `out` if under `cap` and its byte offset is not already present.
#[inline]
pub(super) fn push_unique_fence<F: Copy>(
    out: &mut Vec<F>,
    fence: F,
    cap: usize,
    offset_of: impl Fn(&F) -> u64,
) {
    let off = offset_of(&fence);
    if out.len() < cap && !out.iter().any(|x| offset_of(x) == off) {
        out.push(fence);
    }
}

/// Collect deduplicated S2 fences overlapping every cell in `cells`, capped at `cap` total fences.
pub(super) fn collect_s2_fences_for_cells<F: Copy>(
    out: &mut Vec<F>,
    cells: &[u64],
    per_cell: usize,
    cap: usize,
    find_range: impl Fn(u64, u64, usize) -> Vec<F>,
    offset_of: impl Fn(&F) -> u64,
) {
    for &c in cells {
        if out.len() >= cap {
            break;
        }
        let cid = CellId(c);
        for f in find_range(cid.range_min().0, cid.range_max().0, per_cell) {
            push_unique_fence(out, f, cap, &offset_of);
        }
    }
}

/// True for transit/hospitality sub-facility words paired with an airport name (`"Heathrow Terminal 5"`,
/// `"Airport Station"`, `"Airport Hotel"`).
#[inline]
pub(super) fn is_airport_sub_facility_tok(tok: &str) -> bool {
    matches!(
        tok,
        "station"
            | "terminal"
            | "hotel"
            | "park"
            | "museum"
            | "metro"
            | "subway"
            | "underground"
            | "rail"
            | "train"
            | "bus"
            | "bahnhof"
            | "gare"
    )
}

/// True when a campus name under an IATA query refers to an ancillary airport facility (parking,
/// terminal, cargo, heliport, hangar) rather than the primary international/commercial airport.
#[inline]
pub(super) fn is_airport_ancillary_name(en: &str) -> bool {
    const ANCILLARY: &[&str] = &[
        "terminal", "parking", "hotel", "station", "heliport", "helipad", "cargo", "municipal",
        "executive", "airfield", "airpark", "airbase", "rental", "lounge", "shuttle", "concourse",
        "hangar",
    ];
    ANCILLARY.iter().any(|k| en.contains(k))
}

/// Short Romance/Germanic prepositions/articles that should not win as standalone low-pop admins.
#[inline]
pub(super) fn is_short_name_particle(tok: &str) -> bool {
    matches!(
        tok,
        "del" | "de" | "da" | "do" | "das" | "dos" | "el" | "la" | "le" | "les" | "los" | "las"
            | "du" | "des" | "di" | "van" | "von" | "der" | "die"
    )
}

/// Generic transit/civic descriptor tokens that don't justify elevating a sub-admin to container
/// during focus-scoped POI expansion.
#[inline]
pub(super) fn is_generic_poi_descriptor(tok: &str) -> bool {
    matches!(
        tok,
        "tube" | "metro" | "subway" | "rail" | "train" | "bus" | "tram" | "dlr" | "overground"
            | "line" | "hall" | "museum" | "library" | "hospital" | "airport" | "center"
            | "centre" | "square" | "sq" | "gardens" | "garden" | "bridge" | "tower" | "palace"
            | "cathedral" | "church"
    )
}
