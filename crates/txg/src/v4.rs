//! TXG v4 (`TXGR\x04` / `TXGS\x04`) columnar block codecs, variable-width `ShardSet`,
//! contiguous `ADMIN_NAMES`, lazy bbox-fenced `MACRO_POLY`, popularity-tiered `HOT_PLACES`,
//! lazy global `ADMIN_TRIGRAM`, bucketed `POST` pages, 5-slot parent hierarchy,
//! category-tagged Hilbert `POIS`, Hilbert `RGEO` spatial reverse tiles, and lossless codec repacking.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;

use anyhow::{Result, bail};
use geo::Geometry;
use texspace_spatial::S2Footprint;
use texspace_text::normalize_attribute;

use crate::codec::*;
use crate::format::{
    ADDR_FLAG_CUSTOM_LOCALITY, ADDR_FLAG_HAS_RANGE, ADDR_FLAG_IS_PARCEL, ADDR_FLAG_RANGE_ANCHOR,
    AttrPostings, AttrRow,
    AttrShardRow, ENT_FLAG_HAS_ADDRS, ENT_FLAG_HAS_POLYLINE, ENT_FLAG_SAME_PARENTS,
    RouterAdminRow, RouterHeader, ShardHeader, SpilledPostPageRef, TxgAddr, TxgEntity,
};

// ---------------------------------------------------------------------------
// POI Category Bitmask (`u16` natively stored in TXS4 `POIS` blocks)
// ---------------------------------------------------------------------------

pub const POI_CAT_TRANSIT: u16 = 1 << 0;
pub const POI_CAT_HOSPITAL: u16 = 1 << 1;
pub const POI_CAT_PARK: u16 = 1 << 2;
pub const POI_CAT_MUSEUM: u16 = 1 << 3;
pub const POI_CAT_LIBRARY: u16 = 1 << 4;
pub const POI_CAT_SCHOOL: u16 = 1 << 5;
pub const POI_CAT_HOTEL: u16 = 1 << 6;
pub const POI_CAT_AIRPORT: u16 = 1 << 7;
pub const POI_CAT_COFFEE: u16 = 1 << 8;
pub const POI_CAT_RESTAURANT: u16 = 1 << 9;
pub const POI_CAT_GROCERY: u16 = 1 << 10;
pub const POI_CAT_PHARMACY: u16 = 1 << 11;
pub const POI_CAT_BANK: u16 = 1 << 12;
pub const POI_CAT_STADIUM: u16 = 1 << 13;
pub const POI_CAT_CIVIC: u16 = 1 << 14;
pub const POI_CAT_ATTRACTION: u16 = 1 << 15;

fn has_word_or_phrase(hay: &str, needle: &str) -> bool {
    if needle.contains(' ') {
        return hay.contains(needle);
    }
    hay.split(|c: char| !c.is_alphanumeric())
        .any(|w| w == needle)
}

pub(crate) const POI_EXCL_TRANSIT: &[&str] = &[
    "fire station", "police station", "gas station", "petrol", "fuel", "food station",
    "radio station", "tv station", "bus station", "ferry terminal", "car wash", "hotel",
    "inn", "zedwell", "apartments", "supermarket", "sandwich",
];

pub(crate) const POI_EXCL_HOSPITAL: &[&str] = &[
    "library", "university center", "graduate school", "psychology", "parking", "garage",
    "hotel", "inn", "veterinary", "vet", "animal", "pet", "fund", "plumbing", "heating",
    "hvac", "locksmith", "towing", "hospitality", "piercing", "mental health", "office",
];

pub(crate) const POI_EXCL_PARK: &[&str] = &[
    "hotel", "inn", "motel", "suites", "dental", "smile", "design", "day care", "daycare",
    "nursery", "preschool", "school", "high school", "university", "college", "library",
    "academy", "studio", "salon", "parking", "car park", "carpark", "business park",
    "industrial park", "office park", "retail park", "holiday park", "trailer park", "rv park",
    "park and ride", "park & ride", "garage", "apartments", "condo", "residences",
    "tower", "lofts", " at ", "clinic", "medical", "hospital", "restaurant", "grill", "cafe",
    "coffee", "bar", "pub", "tavern", "bakery", "pizza", "bistro", "kitchen", "supermarket",
    "shopping", "market", "pharmacy", "store", "shop", "boutique", "bank", "fitness", "gym",
    "club", "theater", "theatre", "cinema", "museum", "church", "station", "fm", "inc", "llc",
    "corp", "plumbing", "auto", "repair",
];

pub(crate) const POI_EXCL_MUSEUM: &[&str] = &[
    "shop", "shops", "store", "gift", "souvenir", "tienda", "boutique", "cafe", "cafeteria",
    "cafetería", "hotel", "hostal", "hostel", "parking", "car park", "apartments", "jamon",
    "jamón", "tapas", "bar", "pub", "restaurante", "restaurant", "bistro",
];

/// Pack-time language-agnostic POI category classifier (`u16` bitmask stored directly in TXS4 `POIS`).
pub fn classify_poi_categories(layer: u8, name: &str) -> u16 {
    let low = name.to_lowercase();
    let norm = normalize_attribute(name);
    let mut bits = 0u16;
    let check = |terms: &[&str]| -> bool {
        terms
            .iter()
            .any(|t| has_word_or_phrase(&low, t) || has_word_or_phrase(&norm, t))
    };

    if check(&[
        "station",
        "tube station",
        "underground",
        "metro",
        "subway station",
        "train",
        "terminal",
        "bart",
        "caltrain",
        "gare",
        "bahnhof",
        "u-bahn",
        "s-bahn",
        "eki",
        "rail",
    ]) && !check(POI_EXCL_TRANSIT)
    {
        bits |= POI_CAT_TRANSIT;
    }
    if check(&[
        "hospital",
        "medical center",
        "health center",
        "clinic",
        "emergency room",
        "emergency center",
        "infirmary",
        "urgent care",
        "krankenhaus",
        "hopital",
        "hôpital",
        "ospedale",
        "clinica",
        "clínica",
    ]) && !check(POI_EXCL_HOSPITAL)
    {
        bits |= POI_CAT_HOSPITAL;
    }
    let is_park_venue_ok = layer != 11
        || check(&["botanical", "arboretum", "playground", "national park", "state park"]);
    if is_park_venue_ok
        && check(&[
            "park",
            "playground",
            "garden",
            "gardens",
            "reserve",
            "arboretum",
            "parque",
            "jardin",
            "jardín",
            "botanical",
            "parc",
            "giardino",
            "parkland",
        ])
        && !check(POI_EXCL_PARK)
    {
        bits |= POI_CAT_PARK;
    }
    if check(&[
        "museum",
        "museo",
        "musée",
        "musee",
        "galerie",
        "gallery",
        "pinacoteca",
        "memorial",
    ]) && !check(POI_EXCL_MUSEUM)
    {
        bits |= POI_CAT_MUSEUM;
    }
    if check(&[
        "library",
        "biblioteca",
        "bibliothèque",
        "bibliotheque",
        "bibliothek",
        "mediathek",
    ]) {
        bits |= POI_CAT_LIBRARY;
    }
    if check(&[
        "school",
        "academy",
        "college",
        "university",
        "campus",
        "institute",
        "école",
        "ecole",
        "lycée",
        "lycee",
        "universidad",
        "universität",
        "universitat",
        "schule",
        "colegio",
        "escola",
    ]) {
        bits |= POI_CAT_SCHOOL;
    }
    if check(&["hotel", "inn", "resort", "hostel", "suites", "motel", "lodge"]) {
        bits |= POI_CAT_HOTEL;
    }
    if check(&[
        "airport",
        "aeroport",
        "aéroport",
        "aeropuerto",
        "flughafen",
        "aeroporto",
        "airfield",
    ]) {
        bits |= POI_CAT_AIRPORT;
    }
    if check(&[
        "coffee",
        "cafe",
        "café",
        "espresso",
        "roasters",
        "starbucks",
        "peet",
        "bakery",
    ]) {
        bits |= POI_CAT_COFFEE;
    }
    if check(&[
        "restaurant",
        "bistro",
        "diner",
        "grill",
        "pizza",
        "pizzeria",
        "sushi",
        "ramen",
        "taqueria",
        "trattoria",
        "brasserie",
        "steakhouse",
        "mcdonald",
        "burger",
    ]) {
        bits |= POI_CAT_RESTAURANT;
    }
    if check(&[
        "grocery",
        "supermarket",
        "market",
        "trader joe",
        "whole foods",
        "safeway",
        "tesco",
        "carrefour",
        "aldi",
        "lidl",
        "kroger",
        "walmart",
        "target",
        "costco",
    ]) {
        bits |= POI_CAT_GROCERY;
    }
    if check(&[
        "pharmacy",
        "chemist",
        "apotheke",
        "pharmacie",
        "farmacia",
        "drugstore",
        "cvs",
        "walgreens",
    ]) {
        bits |= POI_CAT_PHARMACY;
    }
    if check(&["bank", "credit union", "chase", "wells fargo", "hsbc", "barclays"]) {
        bits |= POI_CAT_BANK;
    }
    if check(&[
        "stadium",
        "arena",
        "ballpark",
        "coliseum",
        "amphitheatre",
        "amphitheater",
        "theatre",
        "theater",
        "opera house",
        "concert hall",
    ]) {
        bits |= POI_CAT_STADIUM;
    }
    if check(&[
        "city hall",
        "town hall",
        "courthouse",
        "post office",
        "police",
        "fire station",
        "embassy",
        "consulate",
        "capitol",
        "parliament",
        "ministry",
    ]) {
        bits |= POI_CAT_CIVIC;
    }
    if layer == 10
        || check(&[
            "monument",
            "castle",
            "palace",
            "cathedral",
            "basilica",
            "tower",
            "bridge",
            "zoo",
            "aquarium",
            "shrine",
            "temple",
        ])
    {
        bits |= POI_CAT_ATTRACTION;
    }
    bits
}

// ---------------------------------------------------------------------------
// Variable-width ShardSet (up to 65,535 shards)
// ---------------------------------------------------------------------------

/// Compact shard-membership set with zero heap allocation for shards `0..128`
/// and seamless sorted `u16` spillover up to `65,535` shards.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShardSet {
    pub lo: u128,
    pub extra: Vec<u16>,
}

impl ShardSet {
    #[inline]
    pub const fn empty() -> Self {
        Self {
            lo: 0,
            extra: Vec::new(),
        }
    }

    #[inline]
    pub const fn from_u128(lo: u128) -> Self {
        Self {
            lo,
            extra: Vec::new(),
        }
    }

    #[inline]
    pub const fn from_mask(lo: u128) -> Self {
        Self::from_u128(lo)
    }

    #[inline]
    pub fn iter(&self) -> ShardSetIter<'_> {
        ShardSetIter {
            lo: self.lo,
            extra: &self.extra,
            extra_pos: 0,
        }
    }

    #[inline]
    pub fn insert(&mut self, sid: u16) {
        if sid < 128 {
            self.lo |= 1u128 << (sid as u32);
        } else if let Err(pos) = self.extra.binary_search(&sid) {
            self.extra.insert(pos, sid);
        }
    }

    #[inline]
    pub fn contains(&self, sid: u16) -> bool {
        if sid < 128 {
            (self.lo & (1u128 << (sid as u32))) != 0
        } else {
            self.extra.binary_search(&sid).is_ok()
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.lo.count_ones() as usize + self.extra.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.lo == 0 && self.extra.is_empty()
    }

    pub fn union_with(&mut self, other: &Self) {
        self.lo |= other.lo;
        if !other.extra.is_empty() {
            for &sid in &other.extra {
                self.insert(sid);
            }
        }
    }

    pub fn to_vec(&self) -> Vec<u16> {
        let mut out = Vec::with_capacity(self.len());
        let mut m = self.lo;
        while m != 0 {
            let b = m.trailing_zeros() as u16;
            out.push(b);
            m &= m - 1;
        }
        out.extend_from_slice(&self.extra);
        out
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        let ids = self.to_vec();
        if (1..=15).contains(&ids.len()) {
            out.push(ids.len() as u8);
            for id in ids {
                out.extend_from_slice(&id.to_le_bytes());
            }
        } else {
            out.push(0xFF);
            write_uvarint(out, ids.len() as u64);
            let mut prev = 0u16;
            for id in ids {
                write_uvarint(out, (id - prev) as u64);
                prev = id;
            }
        }
    }

    pub fn decode(r: &mut BinReader<'_>) -> Result<Self> {
        let tag = r.read_u8()?;
        let mut set = Self::empty();
        if tag == 0xFF {
            let n = r.read_uvarint()? as usize;
            let mut prev = 0u16;
            for _ in 0..n {
                let id = prev.wrapping_add(r.read_uvarint()? as u16);
                set.insert(id);
                prev = id;
            }
        } else {
            for _ in 0..tag {
                let id = r.read_u16()?;
                set.insert(id);
            }
        }
        Ok(set)
    }
}

pub struct ShardSetIter<'a> {
    lo: u128,
    extra: &'a [u16],
    extra_pos: usize,
}

impl Iterator for ShardSetIter<'_> {
    type Item = u16;

    #[inline]
    fn next(&mut self) -> Option<u16> {
        if self.lo != 0 {
            let b = self.lo.trailing_zeros() as u16;
            self.lo &= self.lo - 1;
            Some(b)
        } else if self.extra_pos < self.extra.len() {
            let v = self.extra[self.extra_pos];
            self.extra_pos += 1;
            Some(v)
        } else {
            None
        }
    }
}

// ---------------------------------------------------------------------------
// TXR4 Router Leaf Blocks (`ATTR_SHARDS`, `ADMIN`/`HOT_PLACES`, `ADMIN_TRIGRAM`)
// ---------------------------------------------------------------------------

pub fn encode_attr_shard_block(rows: &[AttrShardRow]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rows.len() * 18);
    write_uvarint(&mut out, rows.len() as u64);
    let mut prev = "";
    for row in rows {
        write_front_coded(&mut out, prev, &row.attr_norm);
        row.shard_set.encode(&mut out);
        let n_top = row.top_shards.len().min(3);
        out.push(n_top as u8);
        for &(sid, pop) in &row.top_shards[..n_top] {
            out.extend_from_slice(&sid.to_le_bytes());
            out.push(pop);
        }
        prev = &row.attr_norm;
    }
    out
}

pub fn decode_attr_shard_block(raw: &[u8]) -> Result<Vec<AttrShardRow>> {
    let mut r = BinReader::new(raw);
    let n = r.read_uvarint()? as usize;
    let mut out = Vec::with_capacity(n);
    let mut prev = String::new();
    for _ in 0..n {
        let key = r.read_front_coded(&prev)?;
        let shard_set = ShardSet::decode(&mut r)?;
        let shard_mask = shard_set.lo;
        let n_top = r.read_u8()? as usize;
        let mut top_shards = Vec::with_capacity(n_top);
        for _ in 0..n_top {
            let sid = r.read_u16()?;
            let pop = r.read_u8()?;
            top_shards.push((sid, pop));
        }
        prev = key.clone();
        out.push(AttrShardRow {
            attr_norm: key,
            shard_mask,
            shard_set,
            top_shards,
        });
    }
    Ok(out)
}

pub fn encode_router_admin_block(rows: &[RouterAdminRow]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rows.len() * 25);
    write_uvarint(&mut out, rows.len() as u64);
    let mut prev = "";
    for row in rows {
        write_front_coded(&mut out, prev, &row.name_norm);
        if row.display_name == row.name_norm {
            write_str(&mut out, "");
        } else {
            write_str(&mut out, &row.display_name);
        }
        out.push(row.layer);
        out.push(row.pop_q8);
        out.extend_from_slice(&row.shard_idx.to_le_bytes());
        out.extend_from_slice(&deg_to_e7(row.lat).to_le_bytes());
        out.extend_from_slice(&deg_to_e7(row.lon).to_le_bytes());
        prev = &row.name_norm;
    }
    out
}

pub fn decode_router_admin_block(raw: &[u8]) -> Result<Vec<RouterAdminRow>> {
    let mut r = BinReader::new(raw);
    let n = r.read_uvarint()? as usize;
    let mut out = Vec::with_capacity(n);
    let mut prev = String::new();
    for _ in 0..n {
        let name_norm = r.read_front_coded(&prev)?;
        let disp = r.read_str()?;
        let display_name = if disp.is_empty() {
            name_norm.clone()
        } else {
            disp
        };
        let layer = r.read_u8()?;
        let pop_q8 = r.read_u8()?;
        let shard_idx = r.read_u16()?;
        let lat = e7_to_deg(r.read_i32()?);
        let lon = e7_to_deg(r.read_i32()?);
        prev = name_norm.clone();
        out.push(RouterAdminRow {
            name_norm,
            display_name,
            layer,
            pop_q8,
            shard_idx,
            lat,
            lon,
        });
    }
    Ok(out)
}

/// Extract unique 3-char trigrams (sliding character window) from a normalized place name.
pub fn extract_trigrams(norm: &str) -> Vec<String> {
    let chars: Vec<char> = norm.chars().collect();
    if chars.len() < 3 {
        return Vec::new();
    }
    let mut seen: HashSet<String> = HashSet::with_capacity(chars.len());
    let mut out = Vec::with_capacity(chars.len());
    for w in chars.windows(3) {
        if w.iter().all(|c| c.is_whitespace()) {
            continue;
        }
        let tg: String = w.iter().collect();
        if seen.insert(tg.clone()) {
            out.push(tg);
        }
    }
    out
}

/// One row in TXR4's lazy global `ADMIN_TRIGRAM` table (fetched ONLY on char-0/1 typo misses!).
#[derive(Clone, Debug)]
pub struct TrigramRow {
    pub trigram: String,
    /// Up to 48 top prominent `(shard_idx, pop_q8, name_norm)` entries sharing this trigram.
    pub entries: Vec<(u16, u8, String)>,
}

/// Inverted distinctive-token -> sorted POI `hilbert_id`s row in TXS4 `POI_TOK` blocks.
#[derive(Clone, Debug)]
pub struct PoiTokRow {
    pub token: String,
    pub hids: Vec<u32>,
}

/// Extract normalized distinctive index tokens from a POI name (plus Latin romanization for
/// non-Latin scripts) for the TXS4 per-shard `POI_TOK` inverted index.
pub fn extract_poi_index_tokens(name: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push_tok = |tok: &str| {
        if !out.iter().any(|x| x == tok) {
            out.push(tok.to_string());
        }
    };
    let mut push_from = |s: &str| {
        for tok in s.split_whitespace() {
            let is_cjk = texspace_text::contains_cjk(tok);
            let char_len = tok.chars().count();
            if (!is_cjk && char_len < 3) || (is_cjk && char_len < 2) {
                continue;
            }
            if tok.bytes().all(|b| b.is_ascii_digit())
                || texspace_text::is_stopword(tok)
                || texspace_text::is_bare_street_affix(tok)
            {
                continue;
            }
            push_tok(tok);
            // For unspaced CJK POI titles (`"國立故宮博物院"`, `"東京タワー"`), also emit
            // up to 6 2-char CJK bigrams so partial CJK queries hit `POI_TOK` cleanly!
            if is_cjk && char_len >= 4 {
                let chars: Vec<char> = tok.chars().collect();
                for w in chars.windows(2).take(6) {
                    if w.iter().all(|c| !c.is_ascii_alphanumeric()) {
                        let bg: String = w.iter().collect();
                        push_tok(&bg);
                    }
                }
            }
        }
    };
    let norm = texspace_text::normalize_attribute(name);
    push_from(&norm);
    if !name.is_ascii() {
        for rom in texspace_text::romanize_to_latin_variants(name) {
            let rn = texspace_text::normalize_attribute(&rom);
            push_from(&rn);
        }
    }
    out
}

/// Extract distinctive non-stopword, non-affix street-name tokens (plus Germanic/Nordic/Dutch
/// compound street stems and CJK bigrams) for the per-shard `ST_TOK` inverted index.
pub fn extract_street_index_tokens(name: &str) -> Vec<String> {
    const COMPOUND_SFX: &[&str] = &[
        "bulevardi", "chaussee", "strasse", "strase", "straat", "gracht", "stigen", "torget",
        "backen", "singel", "brucke", "raitti", "stigur", "platz", "allee", "gasse", "plein",
        "gatan", "vagen", "veien", "korut", "steig", "dreef", "steeg", "markt", "polku", "braut",
        "laan", "kade", "gata", "gade", "utca", "damm", "ring", "ufer", "pfad", "katu", "kuja",
        "weg", "vej", "str", "hof", "tie", "ter", "koz",
    ];
    let mut out: Vec<String> = Vec::new();
    let mut push_tok = |tok: &str| {
        if !out.iter().any(|x| x == tok) {
            out.push(tok.to_string());
        }
    };
    let mut push_from = |s: &str| {
        for tok in s.split_whitespace() {
            let is_cjk = texspace_text::contains_cjk(tok);
            let char_len = tok.chars().count();
            if (!is_cjk && char_len < 3) || (is_cjk && char_len < 2) {
                continue;
            }
            if tok.bytes().all(|b| b.is_ascii_digit())
                || texspace_text::is_stopword(tok)
                || texspace_text::is_bare_street_affix(tok)
                || texspace_text::is_directional(tok)
            {
                continue;
            }
            push_tok(tok);
            if tok.is_ascii() && tok.len() >= 6 {
                for &sfx in COMPOUND_SFX {
                    if let Some(stem) = tok.strip_suffix(sfx) {
                        let min_stem = if sfx.len() >= 5 { 3 } else { 4 };
                        if stem.len() >= min_stem {
                            push_tok(stem);
                        }
                        break;
                    }
                }
            }
            if is_cjk && char_len >= 4 {
                let chars: Vec<char> = tok.chars().collect();
                for w in chars.windows(2).take(4) {
                    if w.iter().all(|c| !c.is_ascii_alphanumeric()) {
                        let bg: String = w.iter().collect();
                        push_tok(&bg);
                    }
                }
            }
        }
    };
    let norm = texspace_text::normalize_attribute(name);
    push_from(&norm);
    if !name.is_ascii() {
        for rom in texspace_text::romanize_to_latin_variants(name) {
            let rn = texspace_text::normalize_attribute(&rom);
            push_from(&rn);
        }
    }
    out
}

pub fn encode_poi_tok_block(rows: &[PoiTokRow]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rows.len() * 48);
    write_uvarint(&mut out, rows.len() as u64);
    let mut prev = "";
    for row in rows {
        write_front_coded(&mut out, prev, &row.token);
        write_uvarint(&mut out, row.hids.len() as u64);
        let mut prev_hid = 0u32;
        for &hid in &row.hids {
            write_uvarint(&mut out, (hid - prev_hid) as u64);
            prev_hid = hid;
        }
        prev = &row.token;
    }
    out
}

pub fn decode_poi_tok_block(raw: &[u8]) -> Result<Vec<PoiTokRow>> {
    let mut r = BinReader::new(raw);
    let n = r.read_uvarint()? as usize;
    let mut out = Vec::with_capacity(n);
    let mut prev = String::new();
    for _ in 0..n {
        let token = r.read_front_coded(&prev)?;
        let nh = r.read_uvarint()? as usize;
        let mut hids = Vec::with_capacity(nh);
        let mut prev_hid = 0u32;
        for _ in 0..nh {
            prev_hid += r.read_uvarint()? as u32;
            hids.push(prev_hid);
        }
        prev = token.clone();
        out.push(PoiTokRow { token, hids });
    }
    Ok(out)
}

pub fn encode_trigram_block(rows: &[TrigramRow]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rows.len() * 128);
    write_uvarint(&mut out, rows.len() as u64);
    let mut prev = "";
    for row in rows {
        write_front_coded(&mut out, prev, &row.trigram);
        write_uvarint(&mut out, row.entries.len() as u64);
        for (sid, pop, name) in &row.entries {
            out.extend_from_slice(&sid.to_le_bytes());
            out.push(*pop);
            write_str(&mut out, name);
        }
        prev = &row.trigram;
    }
    out
}

pub fn decode_trigram_block(raw: &[u8]) -> Result<Vec<TrigramRow>> {
    let mut r = BinReader::new(raw);
    let n = r.read_uvarint()? as usize;
    let mut out = Vec::with_capacity(n);
    let mut prev = String::new();
    for _ in 0..n {
        let trigram = r.read_front_coded(&prev)?;
        let ne = r.read_uvarint()? as usize;
        let mut entries = Vec::with_capacity(ne);
        for _ in 0..ne {
            let sid = r.read_u16()?;
            let pop = r.read_u8()?;
            let name = r.read_str()?;
            entries.push((sid, pop, name));
        }
        prev = trigram.clone();
        out.push(TrigramRow { trigram, entries });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// TXS4 Contiguous `ADMIN_NAMES` + Lazy Partitioned `MACRO_POLY` Fences
// ---------------------------------------------------------------------------

/// Ultra-compact macro admin table loaded in the `0..shard_root_end` boot window.
#[derive(Clone, Debug)]
pub struct AdminNameEntry {
    pub layer: u8,
    pub pop_q8: u8,
    pub name: String,
}

pub fn encode_admin_names_block(rows: &[AdminNameEntry]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rows.len() * 14);
    write_uvarint(&mut out, rows.len() as u64);
    for r in rows {
        out.push(r.layer);
    }
    for r in rows {
        out.push(r.pop_q8);
    }
    let mut prev = "";
    for r in rows {
        write_front_coded(&mut out, prev, &r.name);
        prev = &r.name;
    }
    out
}

pub fn decode_admin_names_block(raw: &[u8]) -> Result<Vec<AdminNameEntry>> {
    let mut r = BinReader::new(raw);
    let n = r.read_uvarint()? as usize;
    let layers = r.read_exact(n)?.to_vec();
    let pops = r.read_exact(n)?.to_vec();
    let mut out = Vec::with_capacity(n);
    let mut prev = String::new();
    for i in 0..n {
        let name = r.read_front_coded(&prev)?;
        prev = name.clone();
        out.push(AdminNameEntry {
            layer: layers[i],
            pop_q8: pops[i],
            name,
        });
    }
    Ok(out)
}

/// Partitioned 24 KiB `MACRO_POLY` fence replacing TXG v2/v3's monolithic `macro_admin_block`.
/// Supports BOTH O(log B) lookup by `admin_idx` (1 Range for bare-place coords/bbox/GeoJSON)
/// AND union-bbox point filtering (1–2 Ranges for ocean/wilderness reverse PIP instead of 9.9 MB!).
#[derive(Clone, Copy, Debug)]
pub struct MacroPolyFence {
    pub first_admin_idx: u32,
    pub last_admin_idx: u32,
    pub min_lat: f64,
    pub min_lon: f64,
    pub max_lat: f64,
    pub max_lon: f64,
    pub block: BlockRef,
}

// ---------------------------------------------------------------------------
// TXS4 Bucketed `POST` Pages + Direct `SpilledPages` `ATTR` Blocks
// ---------------------------------------------------------------------------

pub fn encode_post_page(lists: &[Vec<(u64, u32)>]) -> Vec<u8> {
    let mut out = Vec::with_capacity(lists.len() * 256);
    write_uvarint(&mut out, lists.len() as u64);
    for pairs in lists {
        write_uvarint(&mut out, pairs.len() as u64);
        let mut pc = 0u64;
        for (i, &(c, hid)) in pairs.iter().enumerate() {
            if i == 0 {
                out.extend_from_slice(&c.to_le_bytes());
            } else {
                write_uvarint(&mut out, c.wrapping_sub(pc));
            }
            write_uvarint(&mut out, hid as u64);
            pc = c;
        }
    }
    out
}

pub fn decode_post_page(raw: &[u8]) -> Result<Vec<Vec<(u64, u32)>>> {
    let mut r = BinReader::new(raw);
    let n_lists = r.read_uvarint()? as usize;
    let mut out = Vec::with_capacity(n_lists);
    for _ in 0..n_lists {
        let np = r.read_uvarint()? as usize;
        let mut pairs = Vec::with_capacity(np);
        let mut pc = 0u64;
        for i in 0..np {
            let c = if i == 0 {
                r.read_u64()?
            } else {
                pc.wrapping_add(r.read_uvarint()?)
            };
            let hid = r.read_uvarint()? as u32;
            pairs.push((c, hid));
            pc = c;
        }
        out.push(pairs);
    }
    Ok(out)
}

pub fn encode_attr_block(rows: &[AttrRow], data_base: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(rows.len() * 52);
    write_uvarint(&mut out, rows.len() as u64);
    let mut prev = "";
    for row in rows {
        write_front_coded(&mut out, prev, &row.norm);
        out.push(row.idf_q8);
        write_uvarint(&mut out, row.entity_count as u64);
        let cells = row.footprint.cells();
        write_uvarint(&mut out, cells.len() as u64);
        let mut prev_c = 0u64;
        for (i, &c) in cells.iter().enumerate() {
            if i == 0 {
                out.extend_from_slice(&c.to_le_bytes());
            } else {
                write_uvarint(&mut out, c.wrapping_sub(prev_c));
            }
            prev_c = c;
        }
        match &row.postings {
            AttrPostings::Inline(pairs) => {
                out.push(0);
                write_uvarint(&mut out, pairs.len() as u64);
                let mut pc = 0u64;
                for (i, &(c, hid)) in pairs.iter().enumerate() {
                    if i == 0 {
                        out.extend_from_slice(&c.to_le_bytes());
                    } else {
                        write_uvarint(&mut out, c.wrapping_sub(pc));
                    }
                    write_uvarint(&mut out, hid as u64);
                    pc = c;
                }
            }
            AttrPostings::SpilledPages(pages) => {
                out.push(1);
                write_uvarint(&mut out, pages.len() as u64);
                for p in pages {
                    out.extend_from_slice(&p.first_s2_cell.to_le_bytes());
                    out.extend_from_slice(&p.last_s2_cell.to_le_bytes());
                    write_uvarint(&mut out, p.page.offset.saturating_sub(data_base));
                    write_uvarint(&mut out, p.page.comp_len as u64);
                    write_uvarint(&mut out, p.page.raw_len as u64);
                    write_uvarint(&mut out, p.sub_idx as u64);
                }
            }
        }
        prev = &row.norm;
    }
    out
}

pub fn decode_attr_block(raw: &[u8], data_base: u64) -> Result<Vec<AttrRow>> {
    let mut r = BinReader::new(raw);
    let n = r.read_uvarint()? as usize;
    let mut out = Vec::with_capacity(n);
    let mut prev = String::new();
    for _ in 0..n {
        let norm = r.read_front_coded(&prev)?;
        let idf_q8 = r.read_u8()?;
        let entity_count = r.read_uvarint()? as u32;
        let n_cells = r.read_uvarint()? as usize;
        let mut cells = Vec::with_capacity(n_cells);
        let mut prev_c = 0u64;
        for i in 0..n_cells {
            let c = if i == 0 {
                r.read_u64()?
            } else {
                prev_c.wrapping_add(r.read_uvarint()?)
            };
            cells.push(c);
            prev_c = c;
        }
        let mode = r.read_u8()?;
        let postings = match mode {
            0 => {
                let np = r.read_uvarint()? as usize;
                let mut pairs = Vec::with_capacity(np);
                let mut pc = 0u64;
                for i in 0..np {
                    let c = if i == 0 {
                        r.read_u64()?
                    } else {
                        pc.wrapping_add(r.read_uvarint()?)
                    };
                    let hid = r.read_uvarint()? as u32;
                    pairs.push((c, hid));
                    pc = c;
                }
                AttrPostings::Inline(pairs)
            }
            1 => {
                let np = r.read_uvarint()? as usize;
                let mut pages = Vec::with_capacity(np);
                for _ in 0..np {
                    let first_s2_cell = r.read_u64()?;
                    let last_s2_cell = r.read_u64()?;
                    let offset = data_base + r.read_uvarint()?;
                    let comp_len = r.read_uvarint()? as u32;
                    let raw_len = r.read_uvarint()? as u32;
                    let sub_idx = r.read_uvarint()? as u16;
                    pages.push(SpilledPostPageRef {
                        first_s2_cell,
                        last_s2_cell,
                        page: BlockRef {
                            offset,
                            comp_len,
                            raw_len,
                        },
                        sub_idx,
                    });
                }
                AttrPostings::SpilledPages(pages)
            }
            other => bail!("unsupported TXG v4 attr posting mode: {other}"),
        };
        prev = norm.clone();
        out.push(AttrRow {
            norm,
            idf_q8,
            entity_count,
            footprint: S2Footprint::from_normalized(cells),
            postings,
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// TXS4 SoA Columnar `ENTS` & `ADDR` Blocks (5-slot parents + ranged parcels)
// ---------------------------------------------------------------------------

pub fn encode_ent_block(rows: &[TxgEntity], raw_geoms: &[Option<&Geometry<f64>>]) -> Vec<u8> {
    let n = rows.len();
    let mut out = Vec::with_capacity(n * 44);
    write_uvarint(&mut out, n as u64);
    if n == 0 {
        return out;
    }

    let mut prev_cell = 0u64;
    for (i, e) in rows.iter().enumerate() {
        if i == 0 {
            out.extend_from_slice(&e.s2_cell.to_le_bytes());
        } else {
            write_uvarint(&mut out, e.s2_cell.wrapping_sub(prev_cell));
        }
        prev_cell = e.s2_cell;
    }
    for e in rows {
        out.push(e.layer);
    }
    for e in rows {
        out.push(e.source);
    }
    for e in rows {
        out.push(e.pop_q8);
    }
    let mut flags_vec = Vec::with_capacity(n);
    let mut prev_parents = [NO_ADMIN; 5];
    for (i, e) in rows.iter().enumerate() {
        let has_line = raw_geoms
            .get(i)
            .and_then(|g| *g)
            .is_some_and(|g| matches!(g, Geometry::LineString(_) | Geometry::MultiLineString(_)))
            || !e.polyline.is_empty();
        let same_parents = i > 0 && e.parent_admins == prev_parents;
        let mut fl = e.flags & ENT_FLAG_HAS_ADDRS;
        if has_line {
            fl |= ENT_FLAG_HAS_POLYLINE;
        }
        if same_parents {
            fl |= ENT_FLAG_SAME_PARENTS;
        }
        flags_vec.push(fl);
        out.push(fl);
        prev_parents = e.parent_admins;
    }
    let mut prev_la = 0i64;
    for e in rows {
        let la = deg_to_e7(e.lat) as i64;
        write_svarint(&mut out, la - prev_la);
        prev_la = la;
    }
    let mut prev_lo = 0i64;
    for e in rows {
        let lo = deg_to_e7(e.lon) as i64;
        write_svarint(&mut out, lo - prev_lo);
        prev_lo = lo;
    }
    for (i, e) in rows.iter().enumerate() {
        if flags_vec[i] & ENT_FLAG_SAME_PARENTS != 0 {
            continue;
        }
        let mut pmask = 0u8;
        for (slot, &idx) in e.parent_admins.iter().enumerate() {
            if idx != NO_ADMIN {
                pmask |= 1u8 << slot;
            }
        }
        out.push(pmask);
        for &idx in &e.parent_admins {
            if idx != NO_ADMIN {
                write_uvarint(&mut out, idx as u64);
            }
        }
    }
    for e in rows {
        write_str(&mut out, &e.name);
    }
    for (i, e) in rows.iter().enumerate() {
        if flags_vec[i] & ENT_FLAG_HAS_POLYLINE == 0 {
            continue;
        }
        if let Some(Some(g)) = raw_geoms.get(i) {
            write_compact_polylines_v3(&mut out, g, 8, 24);
        } else {
            let segs: Vec<&[(f64, f64)]> = e.polyline_segments().collect();
            write_uvarint(&mut out, segs.len() as u64);
            let mut pla = 0i64;
            let mut plo = 0i64;
            for seg in segs {
                write_uvarint(&mut out, seg.len() as u64);
                for &(lat, lon) in seg {
                    let vla = deg_to_e7(lat) as i64;
                    let vlo = deg_to_e7(lon) as i64;
                    write_svarint(&mut out, vla - pla);
                    write_svarint(&mut out, vlo - plo);
                    pla = vla;
                    plo = vlo;
                }
            }
        }
    }
    out
}

pub fn decode_ent_block(raw: &[u8], first_hilbert_id: u32) -> Result<Vec<TxgEntity>> {
    let mut r = BinReader::new(raw);
    let n = r.read_uvarint()? as usize;
    if n == 0 {
        return Ok(Vec::new());
    }
    let mut cells = Vec::with_capacity(n);
    let mut prev_cell = 0u64;
    for i in 0..n {
        let c = if i == 0 {
            r.read_u64()?
        } else {
            prev_cell.wrapping_add(r.read_uvarint()?)
        };
        cells.push(c);
        prev_cell = c;
    }
    let layers = r.read_exact(n)?.to_vec();
    let sources = r.read_exact(n)?.to_vec();
    let pops = r.read_exact(n)?.to_vec();
    let flags = r.read_exact(n)?.to_vec();

    let mut lats = Vec::with_capacity(n);
    let mut la = 0i64;
    for _ in 0..n {
        la += r.read_svarint()?;
        lats.push(e7_to_deg(la as i32));
    }
    let mut lons = Vec::with_capacity(n);
    let mut lo = 0i64;
    for _ in 0..n {
        lo += r.read_svarint()?;
        lons.push(e7_to_deg(lo as i32));
    }

    let mut parents = Vec::with_capacity(n);
    let mut prev_p = [NO_ADMIN; 5];
    for &fl in &flags {
        if fl & ENT_FLAG_SAME_PARENTS != 0 {
            parents.push(prev_p);
        } else {
            let pmask = r.read_u8()?;
            let mut p = [NO_ADMIN; 5];
            for (slot, item) in p.iter_mut().enumerate() {
                if (pmask & (1u8 << slot)) != 0 {
                    *item = r.read_uvarint()? as u32;
                }
            }
            prev_p = p;
            parents.push(p);
        }
    }

    let mut names = Vec::with_capacity(n);
    for _ in 0..n {
        names.push(r.read_str()?);
    }

    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let (polyline, polyline_breaks) = if flags[i] & ENT_FLAG_HAS_POLYLINE != 0 {
            read_compact_polylines_v3(&mut r)?
        } else {
            (Vec::new(), Vec::new())
        };
        out.push(TxgEntity {
            hilbert_id: first_hilbert_id + i as u32,
            s2_cell: cells[i],
            layer: layers[i],
            source: sources[i],
            pop_q8: pops[i],
            flags: flags[i],
            lat: lats[i],
            lon: lons[i],
            name: std::mem::take(&mut names[i]),
            polyline,
            polyline_breaks,
            parent_admins: parents[i],
            category_bits: 0,
        });
    }
    Ok(out)
}

pub fn encode_addr_block(rows: &[TxgAddr]) -> Vec<u8> {
    let mut pc_dict: Vec<&str> = Vec::new();
    let mut pc_map: HashMap<&str, usize> = HashMap::new();
    for r in rows {
        if !r.postcode.is_empty() && !pc_map.contains_key(r.postcode.as_str()) {
            let idx = pc_dict.len() + 1;
            pc_dict.push(r.postcode.as_str());
            pc_map.insert(r.postcode.as_str(), idx);
        }
    }
    let n = rows.len();
    let mut out = Vec::with_capacity(n * 14);
    write_uvarint(&mut out, pc_dict.len() as u64);
    for pc in &pc_dict {
        write_str(&mut out, pc);
    }
    write_uvarint(&mut out, n as u64);
    if n == 0 {
        return out;
    }

    let mut prev_sid = 0u32;
    for r in rows {
        write_uvarint(&mut out, (r.street_hilbert_id - prev_sid) as u64);
        prev_sid = r.street_hilbert_id;
    }
    for r in rows {
        let mut kind = 0u8;
        if r.is_parcel {
            kind |= ADDR_FLAG_IS_PARCEL;
        }
        if r.locality_override != NO_ADMIN {
            kind |= ADDR_FLAG_CUSTOM_LOCALITY;
        }
        if r.to_hn > 0 {
            kind |= ADDR_FLAG_HAS_RANGE;
        }
        if r.is_range_anchor {
            kind |= ADDR_FLAG_RANGE_ANCHOR;
        }
        out.push(kind);
    }
    for r in rows {
        let pc_idx = if r.postcode.is_empty() {
            0
        } else {
            *pc_map.get(r.postcode.as_str()).unwrap_or(&0)
        };
        write_uvarint(&mut out, pc_idx as u64);
    }
    let mut prev_la = 0i64;
    for r in rows {
        let la = deg_to_e7(r.lat) as i64;
        write_svarint(&mut out, la - prev_la);
        prev_la = la;
    }
    let mut prev_lo = 0i64;
    for r in rows {
        let lo = deg_to_e7(r.lon) as i64;
        write_svarint(&mut out, lo - prev_lo);
        prev_lo = lo;
    }
    let mut prev_hn = "";
    for r in rows {
        write_front_coded(&mut out, prev_hn, &r.housenumber);
        prev_hn = &r.housenumber;
    }
    for r in rows {
        if r.is_parcel {
            write_str(&mut out, &r.apn);
        }
    }
    for r in rows {
        if r.locality_override != NO_ADMIN {
            write_uvarint(&mut out, r.locality_override as u64);
        }
    }
    for r in rows {
        if r.to_hn > 0 {
            write_uvarint(&mut out, r.to_hn as u64);
        }
    }
    out
}

pub fn decode_addr_block(raw: &[u8]) -> Result<Vec<TxgAddr>> {
    let mut r = BinReader::new(raw);
    let n_pc = r.read_uvarint()? as usize;
    let mut pc_dict = Vec::with_capacity(n_pc);
    for _ in 0..n_pc {
        pc_dict.push(r.read_str()?);
    }
    let n = r.read_uvarint()? as usize;
    if n == 0 {
        return Ok(Vec::new());
    }

    let mut sids = Vec::with_capacity(n);
    let mut sid = 0u32;
    for _ in 0..n {
        sid += r.read_uvarint()? as u32;
        sids.push(sid);
    }
    let kinds = r.read_exact(n)?.to_vec();
    let mut pc_idxs = Vec::with_capacity(n);
    for _ in 0..n {
        pc_idxs.push(r.read_uvarint()? as usize);
    }
    let mut lats = Vec::with_capacity(n);
    let mut la = 0i64;
    for _ in 0..n {
        la += r.read_svarint()?;
        lats.push(e7_to_deg(la as i32));
    }
    let mut lons = Vec::with_capacity(n);
    let mut lo = 0i64;
    for _ in 0..n {
        lo += r.read_svarint()?;
        lons.push(e7_to_deg(lo as i32));
    }
    let mut hns = Vec::with_capacity(n);
    let mut prev_hn = String::new();
    for _ in 0..n {
        let hn = r.read_front_coded(&prev_hn)?;
        prev_hn = hn.clone();
        hns.push(hn);
    }
    let mut apns = Vec::with_capacity(n);
    for &k in &kinds {
        if k & ADDR_FLAG_IS_PARCEL != 0 {
            apns.push(r.read_str()?);
        } else {
            apns.push(String::new());
        }
    }
    let mut overrides = Vec::with_capacity(n);
    for &k in &kinds {
        if k & ADDR_FLAG_CUSTOM_LOCALITY != 0 {
            overrides.push(r.read_uvarint()? as u32);
        } else {
            overrides.push(NO_ADMIN);
        }
    }
    let mut to_hns = Vec::with_capacity(n);
    for &k in &kinds {
        if k & ADDR_FLAG_HAS_RANGE != 0 {
            to_hns.push(r.read_uvarint()? as u32);
        } else {
            to_hns.push(0);
        }
    }

    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let pc_idx = pc_idxs[i];
        let postcode = if pc_idx == 0 || pc_idx > pc_dict.len() {
            String::new()
        } else {
            pc_dict[pc_idx - 1].clone()
        };
        let housenumber = std::mem::take(&mut hns[i]);
        let hn_key = hn_sort_key(&housenumber);
        out.push(TxgAddr {
            street_hilbert_id: sids[i],
            hn_key,
            housenumber,
            lat: lats[i],
            lon: lons[i],
            postcode,
            is_parcel: (kinds[i] & ADDR_FLAG_IS_PARCEL) != 0,
            is_range_anchor: (kinds[i] & ADDR_FLAG_RANGE_ANCHOR) != 0,
            apn: std::mem::take(&mut apns[i]),
            locality_override: overrides[i],
            to_hn: to_hns[i],
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// TXS4 Hilbert `POIS` Spatial POI Blocks (5-slot parents + `category_bits: u16`)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub struct PoiFence {
    pub first_s2_cell: u64,
    pub last_s2_cell: u64,
    pub block: BlockRef,
}

pub fn encode_poi_block(rows: &[TxgEntity]) -> Vec<u8> {
    let n = rows.len();
    let mut out = Vec::with_capacity(n * 26);
    write_uvarint(&mut out, n as u64);
    if n == 0 {
        return out;
    }

    let mut prev_hid = 0u32;
    for e in rows {
        write_uvarint(&mut out, (e.hilbert_id - prev_hid) as u64);
        prev_hid = e.hilbert_id;
    }
    let mut prev_cell = 0u64;
    for (i, e) in rows.iter().enumerate() {
        if i == 0 {
            out.extend_from_slice(&e.s2_cell.to_le_bytes());
        } else {
            write_uvarint(&mut out, e.s2_cell.wrapping_sub(prev_cell));
        }
        prev_cell = e.s2_cell;
    }
    for e in rows {
        out.push(e.layer);
    }
    for e in rows {
        out.push(e.source);
    }
    for e in rows {
        out.push(e.pop_q8);
    }
    for e in rows {
        out.extend_from_slice(&e.category_bits.to_le_bytes());
    }
    let mut flags_vec = Vec::with_capacity(n);
    let mut prev_parents = [NO_ADMIN; 5];
    for (i, e) in rows.iter().enumerate() {
        let mut fl = 0u8;
        if i > 0 && e.parent_admins == prev_parents {
            fl |= ENT_FLAG_SAME_PARENTS;
        }
        prev_parents = e.parent_admins;
        flags_vec.push(fl);
        out.push(fl);
    }
    let mut prev_la = 0i64;
    for e in rows {
        let la = deg_to_e7(e.lat) as i64;
        write_svarint(&mut out, la - prev_la);
        prev_la = la;
    }
    let mut prev_lo = 0i64;
    for e in rows {
        let lo = deg_to_e7(e.lon) as i64;
        write_svarint(&mut out, lo - prev_lo);
        prev_lo = lo;
    }
    for (i, e) in rows.iter().enumerate() {
        if flags_vec[i] & ENT_FLAG_SAME_PARENTS != 0 {
            continue;
        }
        let mut pmask = 0u8;
        for (slot, &idx) in e.parent_admins.iter().enumerate() {
            if idx != NO_ADMIN {
                pmask |= 1u8 << slot;
            }
        }
        out.push(pmask);
        for &idx in &e.parent_admins {
            if idx != NO_ADMIN {
                write_uvarint(&mut out, idx as u64);
            }
        }
    }
    for e in rows {
        write_str(&mut out, &e.name);
    }
    out
}

pub fn decode_poi_block(raw: &[u8]) -> Result<Vec<TxgEntity>> {
    let mut r = BinReader::new(raw);
    let n = r.read_uvarint()? as usize;
    if n == 0 {
        return Ok(Vec::new());
    }
    let mut hids = Vec::with_capacity(n);
    let mut prev_hid = 0u32;
    for _ in 0..n {
        prev_hid += r.read_uvarint()? as u32;
        hids.push(prev_hid);
    }
    let mut cells = Vec::with_capacity(n);
    let mut prev_cell = 0u64;
    for i in 0..n {
        let c = if i == 0 {
            r.read_u64()?
        } else {
            prev_cell.wrapping_add(r.read_uvarint()?)
        };
        cells.push(c);
        prev_cell = c;
    }
    let layers = r.read_exact(n)?.to_vec();
    let sources = r.read_exact(n)?.to_vec();
    let pops = r.read_exact(n)?.to_vec();
    let mut cats = Vec::with_capacity(n);
    for _ in 0..n {
        cats.push(r.read_u16()?);
    }
    let flags = r.read_exact(n)?.to_vec();

    let mut lats = Vec::with_capacity(n);
    let mut la = 0i64;
    for _ in 0..n {
        la += r.read_svarint()?;
        lats.push(e7_to_deg(la as i32));
    }
    let mut lons = Vec::with_capacity(n);
    let mut lo = 0i64;
    for _ in 0..n {
        lo += r.read_svarint()?;
        lons.push(e7_to_deg(lo as i32));
    }
    let mut parents = Vec::with_capacity(n);
    let mut prev_p = [NO_ADMIN; 5];
    for &fl in &flags {
        if fl & ENT_FLAG_SAME_PARENTS != 0 {
            parents.push(prev_p);
        } else {
            let pmask = r.read_u8()?;
            let mut p = [NO_ADMIN; 5];
            for (slot, item) in p.iter_mut().enumerate() {
                if (pmask & (1u8 << slot)) != 0 {
                    *item = r.read_uvarint()? as u32;
                }
            }
            prev_p = p;
            parents.push(p);
        }
    }
    let mut names = Vec::with_capacity(n);
    for _ in 0..n {
        names.push(r.read_str()?);
    }
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        out.push(TxgEntity {
            hilbert_id: hids[i],
            s2_cell: cells[i],
            layer: layers[i],
            source: sources[i],
            pop_q8: pops[i],
            flags: 0,
            lat: lats[i],
            lon: lons[i],
            name: std::mem::take(&mut names[i]),
            polyline: Vec::new(),
            polyline_breaks: Vec::new(),
            parent_admins: parents[i],
            category_bits: cats[i],
        });
    }
    Ok(out)
}

/// Backfill missing `country` (slot 0) and `region` (slot 1) parent indices inside a decoded
/// Hilbert block from sibling rows sharing the exact same unambiguous finer admin (`region`,
/// `county`, or `locality`). Recovers coastal/riverfront points that fell just outside a
/// simplified country or region polygon without risking cross-border leakage.
fn repair_block_parents(parents: &mut [[u32; 5]]) {
    if !parents
        .iter()
        .any(|p| p[0] == NO_ADMIN || p[1] == NO_ADMIN)
    {
        return;
    }
    let mut reg_to_ctry: HashMap<u32, Option<u32>> = HashMap::new();
    let mut cnty_to_ctry: HashMap<u32, Option<u32>> = HashMap::new();
    let mut loc_to_ctry: HashMap<u32, Option<u32>> = HashMap::new();
    let mut cnty_to_reg: HashMap<u32, Option<u32>> = HashMap::new();
    let mut loc_to_reg: HashMap<u32, Option<u32>> = HashMap::new();

    let record = |map: &mut HashMap<u32, Option<u32>>, k: u32, v: u32| {
        if k == NO_ADMIN || v == NO_ADMIN {
            return;
        }
        map.entry(k)
            .and_modify(|cur| {
                if *cur != Some(v) {
                    *cur = None;
                }
            })
            .or_insert(Some(v));
    };

    for p in parents.iter() {
        record(&mut reg_to_ctry, p[1], p[0]);
        record(&mut cnty_to_ctry, p[2], p[0]);
        record(&mut loc_to_ctry, p[3], p[0]);
        record(&mut cnty_to_reg, p[2], p[1]);
        record(&mut loc_to_reg, p[3], p[1]);
    }

    for p in parents.iter_mut() {
        if p[1] == NO_ADMIN {
            if let Some(r) = cnty_to_reg
                .get(&p[2])
                .and_then(|v| *v)
                .or_else(|| loc_to_reg.get(&p[3]).and_then(|v| *v))
            {
                p[1] = r;
            }
        }
        if p[0] == NO_ADMIN {
            if let Some(c) = reg_to_ctry
                .get(&p[1])
                .and_then(|v| *v)
                .or_else(|| cnty_to_ctry.get(&p[2]).and_then(|v| *v))
                .or_else(|| loc_to_ctry.get(&p[3]).and_then(|v| *v))
            {
                p[0] = c;
            }
        }
    }
}

fn repair_rgeo_street_parents(streets: &mut [RgeoStreet]) {
    if !streets
        .iter()
        .any(|s| s.parent_admins[0] == NO_ADMIN || s.parent_admins[1] == NO_ADMIN)
    {
        return;
    }
    let mut parents: Vec<[u32; 5]> = streets.iter().map(|s| s.parent_admins).collect();
    repair_block_parents(&mut parents);
    for (s, p) in streets.iter_mut().zip(parents.into_iter()) {
        s.parent_admins = p;
    }
}

// ---------------------------------------------------------------------------
// TXS4 Hilbert `RGEO` Spatial Reverse Tiles (5-slot parents)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub struct RgeoFence {
    pub first_s2_cell: u64,
    pub last_s2_cell: u64,
    pub block: BlockRef,
}

#[derive(Clone, Debug)]
pub struct RgeoAddr {
    pub s2_cell: u64,
    pub street_idx: u16,
    pub lat: f64,
    pub lon: f64,
    pub housenumber: String,
    pub postcode: String,
    pub is_parcel: bool,
    pub apn: String,
    pub locality_override: u32,
}

#[derive(Clone, Debug)]
pub struct RgeoStreet {
    pub hilbert_id: u32,
    pub pop_q8: u8,
    pub name: String,
    pub parent_admins: [u32; 5],
}

#[derive(Clone, Debug, Default)]
pub struct RgeoTile {
    pub streets: Vec<RgeoStreet>,
    pub addrs: Vec<RgeoAddr>,
}

pub fn encode_rgeo_tile(tile: &RgeoTile) -> Vec<u8> {
    let mut pc_dict: Vec<&str> = Vec::new();
    let mut pc_map: HashMap<&str, usize> = HashMap::new();
    for a in &tile.addrs {
        if !a.postcode.is_empty() && !pc_map.contains_key(a.postcode.as_str()) {
            let idx = pc_dict.len() + 1;
            pc_dict.push(a.postcode.as_str());
            pc_map.insert(a.postcode.as_str(), idx);
        }
    }
    let mut out = Vec::with_capacity(tile.addrs.len() * 14 + tile.streets.len() * 24);
    write_uvarint(&mut out, tile.streets.len() as u64);
    for s in &tile.streets {
        write_uvarint(&mut out, s.hilbert_id as u64);
        out.push(s.pop_q8);
        write_str(&mut out, &s.name);
        let mut pmask = 0u8;
        for (slot, &idx) in s.parent_admins.iter().enumerate() {
            if idx != NO_ADMIN {
                pmask |= 1u8 << slot;
            }
        }
        out.push(pmask);
        for &idx in &s.parent_admins {
            if idx != NO_ADMIN {
                write_uvarint(&mut out, idx as u64);
            }
        }
    }
    write_uvarint(&mut out, pc_dict.len() as u64);
    for pc in &pc_dict {
        write_str(&mut out, pc);
    }
    let n = tile.addrs.len();
    write_uvarint(&mut out, n as u64);
    if n == 0 {
        return out;
    }
    let mut prev_c = 0u64;
    for (i, a) in tile.addrs.iter().enumerate() {
        if i == 0 {
            out.extend_from_slice(&a.s2_cell.to_le_bytes());
        } else {
            write_uvarint(&mut out, a.s2_cell.wrapping_sub(prev_c));
        }
        prev_c = a.s2_cell;
    }
    for a in &tile.addrs {
        write_uvarint(&mut out, a.street_idx as u64);
    }
    let mut prev_la = 0i64;
    for a in &tile.addrs {
        let la = deg_to_e7(a.lat) as i64;
        write_svarint(&mut out, la - prev_la);
        prev_la = la;
    }
    let mut prev_lo = 0i64;
    for a in &tile.addrs {
        let lo = deg_to_e7(a.lon) as i64;
        write_svarint(&mut out, lo - prev_lo);
        prev_lo = lo;
    }
    for a in &tile.addrs {
        let pc_idx = if a.postcode.is_empty() {
            0
        } else {
            *pc_map.get(a.postcode.as_str()).unwrap_or(&0)
        };
        write_uvarint(&mut out, pc_idx as u64);
    }
    for a in &tile.addrs {
        let mut kind = 0u8;
        if a.is_parcel {
            kind |= ADDR_FLAG_IS_PARCEL;
        }
        if a.locality_override != NO_ADMIN {
            kind |= ADDR_FLAG_CUSTOM_LOCALITY;
        }
        out.push(kind);
    }
    for a in &tile.addrs {
        write_str(&mut out, &a.housenumber);
    }
    for a in &tile.addrs {
        if a.is_parcel {
            write_str(&mut out, &a.apn);
        }
    }
    for a in &tile.addrs {
        if a.locality_override != NO_ADMIN {
            write_uvarint(&mut out, a.locality_override as u64);
        }
    }
    out
}

pub fn decode_rgeo_tile(raw: &[u8]) -> Result<RgeoTile> {
    let mut r = BinReader::new(raw);
    let ns = r.read_uvarint()? as usize;
    let mut streets = Vec::with_capacity(ns);
    for _ in 0..ns {
        let hilbert_id = r.read_uvarint()? as u32;
        let pop_q8 = r.read_u8()?;
        let name = r.read_str()?;
        let pmask = r.read_u8()?;
        let mut p = [NO_ADMIN; 5];
        for (slot, item) in p.iter_mut().enumerate() {
            if (pmask & (1u8 << slot)) != 0 {
                *item = r.read_uvarint()? as u32;
            }
        }
        streets.push(RgeoStreet {
            hilbert_id,
            pop_q8,
            name,
            parent_admins: p,
        });
    }
    repair_rgeo_street_parents(&mut streets);
    let n_pc = r.read_uvarint()? as usize;
    let mut pc_dict = Vec::with_capacity(n_pc);
    for _ in 0..n_pc {
        pc_dict.push(r.read_str()?);
    }
    let n = r.read_uvarint()? as usize;
    if n == 0 {
        return Ok(RgeoTile {
            streets,
            addrs: Vec::new(),
        });
    }
    let mut cells = Vec::with_capacity(n);
    let mut prev_c = 0u64;
    for i in 0..n {
        let c = if i == 0 {
            r.read_u64()?
        } else {
            prev_c.wrapping_add(r.read_uvarint()?)
        };
        cells.push(c);
        prev_c = c;
    }
    let mut street_idxs = Vec::with_capacity(n);
    for _ in 0..n {
        street_idxs.push(r.read_uvarint()? as u16);
    }
    let mut lats = Vec::with_capacity(n);
    let mut la = 0i64;
    for _ in 0..n {
        la += r.read_svarint()?;
        lats.push(e7_to_deg(la as i32));
    }
    let mut lons = Vec::with_capacity(n);
    let mut lo = 0i64;
    for _ in 0..n {
        lo += r.read_svarint()?;
        lons.push(e7_to_deg(lo as i32));
    }
    let mut pc_idxs = Vec::with_capacity(n);
    for _ in 0..n {
        pc_idxs.push(r.read_uvarint()? as usize);
    }
    let kinds = r.read_exact(n)?.to_vec();
    let mut hns = Vec::with_capacity(n);
    for _ in 0..n {
        hns.push(r.read_str()?);
    }
    let mut apns = Vec::with_capacity(n);
    for &k in &kinds {
        if k & ADDR_FLAG_IS_PARCEL != 0 {
            apns.push(r.read_str()?);
        } else {
            apns.push(String::new());
        }
    }
    let mut overrides = Vec::with_capacity(n);
    for &k in &kinds {
        if k & ADDR_FLAG_CUSTOM_LOCALITY != 0 {
            overrides.push(r.read_uvarint()? as u32);
        } else {
            overrides.push(NO_ADMIN);
        }
    }
    let mut addrs = Vec::with_capacity(n);
    for i in 0..n {
        let pc_idx = pc_idxs[i];
        let postcode = if pc_idx == 0 || pc_idx > pc_dict.len() {
            String::new()
        } else {
            pc_dict[pc_idx - 1].clone()
        };
        addrs.push(RgeoAddr {
            s2_cell: cells[i],
            street_idx: street_idxs[i],
            lat: lats[i],
            lon: lons[i],
            housenumber: std::mem::take(&mut hns[i]),
            postcode,
            is_parcel: (kinds[i] & ADDR_FLAG_IS_PARCEL) != 0,
            apn: std::mem::take(&mut apns[i]),
            locality_override: overrides[i],
        });
    }
    Ok(RgeoTile { streets, addrs })
}

// ---------------------------------------------------------------------------
// Lossless TXG v4 Codec Repacker (`Deflate <-> Lz4 <-> None`)
// ---------------------------------------------------------------------------

pub fn repack_shard_codec(
    in_path: &Path,
    out_path: &Path,
    target_codec: Compression,
) -> Result<(u64, u64, u32)> {
    let mut buf = Vec::new();
    File::open(in_path)?.read_to_end(&mut buf)?;
    let hdr = ShardHeader::from_bytes(&buf)?;
    let old_data_base = hdr.root_offset + hdr.root_comp_len;
    let raw_root = decompress_block(
        &buf[hdr.root_offset as usize..old_data_base as usize],
        hdr.compression,
        hdr.root_raw_len as usize,
    )?;
    let mut root = crate::format::ShardRoot::decode(&raw_root, hdr.compression, old_data_base)?;

    let mut data_out: Vec<u8> = Vec::with_capacity(buf.len());
    let mut remap: HashMap<u64, BlockRef> = HashMap::new();
    let copy_one = |bref: &mut BlockRef,
                    data_out: &mut Vec<u8>,
                    remap: &mut HashMap<u64, BlockRef>|
     -> Result<()> {
        if bref.is_empty() {
            return Ok(());
        }
        if let Some(&existing) = remap.get(&bref.offset) {
            *bref = existing;
            return Ok(());
        }
        let s = bref.offset as usize;
        let e = s + bref.comp_len as usize;
        let raw = decompress_block(&buf[s..e], hdr.compression, bref.raw_len as usize)?;
        let comp = compress_block(&raw, target_codec)?;
        let new_ref = BlockRef {
            offset: data_out.len() as u64,
            comp_len: comp.len() as u32,
            raw_len: raw.len() as u32,
        };
        data_out.extend_from_slice(&comp);
        remap.insert(bref.offset, new_ref);
        *bref = new_ref;
        Ok(())
    };

    copy_one(&mut root.admin_names_block, &mut data_out, &mut remap)?;
    for f in &mut root.attr_fences {
        let s = f.block.offset as usize;
        let e = s + f.block.comp_len as usize;
        let raw = decompress_block(&buf[s..e], hdr.compression, f.block.raw_len as usize)?;
        let mut rows = decode_attr_block(&raw, old_data_base)?;
        for row in &mut rows {
            if let AttrPostings::SpilledPages(pages) = &mut row.postings {
                for p in pages {
                    copy_one(&mut p.page, &mut data_out, &mut remap)?;
                }
            }
        }
        let new_raw = encode_attr_block(&rows, 0);
        let new_comp = compress_block(&new_raw, target_codec)?;
        let new_ref = BlockRef {
            offset: data_out.len() as u64,
            comp_len: new_comp.len() as u32,
            raw_len: new_raw.len() as u32,
        };
        data_out.extend_from_slice(&new_comp);
        f.block = new_ref;
    }
    for ef in &mut root.ent_fences {
        copy_one(&mut ef.block, &mut data_out, &mut remap)?;
    }
    for af in &mut root.addr_fences {
        copy_one(&mut af.block, &mut data_out, &mut remap)?;
    }
    for ad in &mut root.admin_fences {
        copy_one(&mut ad.block, &mut data_out, &mut remap)?;
    }
    for rg in &mut root.rgeo_fences {
        copy_one(&mut rg.block, &mut data_out, &mut remap)?;
    }
    for pf in &mut root.poi_fences {
        copy_one(&mut pf.block, &mut data_out, &mut remap)?;
    }
    for ptf in &mut root.poi_tok_fences {
        copy_one(&mut ptf.block, &mut data_out, &mut remap)?;
    }
    for stf in &mut root.st_tok_fences {
        copy_one(&mut stf.block, &mut data_out, &mut remap)?;
    }
    for mp in &mut root.macro_poly_fences {
        copy_one(&mut mp.block, &mut data_out, &mut remap)?;
    }

    root.compression = target_codec;
    let final_root_raw = root.encode(0);
    let final_root_raw_len = final_root_raw.len() as u64;
    let final_root_comp = compress_block(&final_root_raw, target_codec)?;

    let out_hdr = ShardHeader {
        version: TXG_VERSION,
        compression: target_codec,
        flags: hdr.flags,
        entity_count: hdr.entity_count,
        root_offset: HEADER_SIZE as u64,
        root_comp_len: final_root_comp.len() as u64,
        root_raw_len: final_root_raw_len,
        address_count: hdr.address_count,
        attr_count: hdr.attr_count,
        created_unix: hdr.created_unix,
    };
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = out_path.with_extension("txg.tmp");
    {
        let mut f = File::create(&tmp)?;
        f.write_all(&out_hdr.to_bytes())?;
        f.write_all(&final_root_comp)?;
        f.write_all(&data_out)?;
    }
    std::fs::rename(&tmp, out_path)?;
    let out_size = HEADER_SIZE as u64 + final_root_comp.len() as u64 + data_out.len() as u64;
    let new_root_end = (HEADER_SIZE as u64
        + final_root_comp.len() as u64
        + root.admin_names_block.comp_len as u64) as u32;
    Ok((buf.len() as u64, out_size, new_root_end))
}

pub fn repack_router_codec(
    in_path: &Path,
    out_path: &Path,
    target_codec: Compression,
    updated_root_ends: &HashMap<String, u32>,
) -> Result<(u64, u64)> {
    let mut buf = Vec::new();
    File::open(in_path)?.read_to_end(&mut buf)?;
    let hdr = RouterHeader::from_bytes(&buf)?;
    let root_end = (hdr.root_offset + hdr.root_comp_len) as usize;
    let raw_root = decompress_block(
        &buf[hdr.root_offset as usize..root_end],
        hdr.compression,
        hdr.root_raw_len as usize,
    )?;
    let mut root = crate::format::RouterRoot::decode(
        &raw_root,
        hdr.compression,
        hdr.root_offset + hdr.root_comp_len,
    )?;
    for s in &mut root.shards {
        if let Some(&new_end) = updated_root_ends.get(&s.rel_path) {
            s.shard_root_end = new_end;
        }
    }
    let mut data_out: Vec<u8> = Vec::with_capacity(buf.len());
    let mut copy_blk = |bref: &mut BlockRef| -> Result<()> {
        if bref.is_empty() {
            return Ok(());
        }
        let s = bref.offset as usize;
        let e = s + bref.comp_len as usize;
        let raw = decompress_block(&buf[s..e], hdr.compression, bref.raw_len as usize)?;
        let comp = compress_block(&raw, target_codec)?;
        *bref = BlockRef {
            offset: data_out.len() as u64,
            comp_len: comp.len() as u32,
            raw_len: raw.len() as u32,
        };
        data_out.extend_from_slice(&comp);
        Ok(())
    };
    for f in &mut root.attr_fences {
        copy_blk(&mut f.block)?;
    }
    for f in &mut root.admin_fences {
        copy_blk(&mut f.block)?;
    }
    for f in &mut root.hot_place_fences {
        copy_blk(&mut f.block)?;
    }
    for f in &mut root.trigram_fences {
        copy_blk(&mut f.block)?;
    }
    root.compression = target_codec;

    let final_root_raw = root.encode(0);
    let final_root_raw_len = final_root_raw.len() as u64;
    let final_root_comp = compress_block(&final_root_raw, target_codec)?;

    let out_hdr = RouterHeader {
        version: TXG_VERSION,
        compression: target_codec,
        flags: hdr.flags,
        shard_count: hdr.shard_count,
        root_offset: HEADER_SIZE as u64,
        root_comp_len: final_root_comp.len() as u64,
        root_raw_len: final_root_raw_len,
        total_attrs: hdr.total_attrs,
        total_admins: hdr.total_admins,
        created_unix: hdr.created_unix,
    };
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = out_path.with_extension("txg.tmp");
    {
        let mut f = File::create(&tmp)?;
        f.write_all(&out_hdr.to_bytes())?;
        f.write_all(&final_root_comp)?;
        f.write_all(&data_out)?;
    }
    std::fs::rename(&tmp, out_path)?;
    let out_size = HEADER_SIZE as u64 + final_root_comp.len() as u64 + data_out.len() as u64;
    Ok((buf.len() as u64, out_size))
}

#[cfg(test)]
mod parent_repair_tests {
    use super::*;

    #[test]
    fn repair_block_parents_backfills_country_and_region_without_cross_border_leak() {
        let mut parents = vec![
            // Inland Manhattan street with full hierarchy
            [0, 1, 2, 3, NO_ADMIN],
            // Coastal Manhattan venue missing country and region (same county=2, locality=3)
            [NO_ADMIN, NO_ADMIN, 2, 3, NO_ADMIN],
            // Cross-border venue (e.g. Geneva / Windsor) with distinct locality=9 and no country/region
            [NO_ADMIN, NO_ADMIN, NO_ADMIN, 9, NO_ADMIN],
        ];
        repair_block_parents(&mut parents);
        assert_eq!(parents[1], [0, 1, 2, 3, NO_ADMIN]);
        assert_eq!(parents[2], [NO_ADMIN, NO_ADMIN, NO_ADMIN, 9, NO_ADMIN]);
    }
}
