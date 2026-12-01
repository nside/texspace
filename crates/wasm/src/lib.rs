//! Pure-Rust WebAssembly offline geocoding, autocomplete, reverse, and address verification engine.
//!
//! Runs compact `.txw` / `.txw.zst` city packs (`texspace pack-wasm`) directly inside browsers with
//! zero C/SQLite dependencies and built-in pure-Rust `ruzstd` decompression.

use std::collections::{HashMap, HashSet};
use std::io::Read;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use texspace_text::{
    extract_sub_premise, normalize_attribute, normalize_housenumber, parse_direct_coordinate,
    tokenize,
};
use wasm_bindgen::prelude::*;

#[inline]
fn haversine_meters(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    const R: f64 = 6_371_008.8;
    let dlat = (lat2 - lat1).to_radians();
    let dlon = (lon2 - lon1).to_radians();
    let a = (dlat * 0.5).sin().powi(2)
        + lat1.to_radians().cos() * lat2.to_radians().cos() * (dlon * 0.5).sin().powi(2);
    2.0 * R * a.sqrt().min(1.0).asin()
}

pub const TXW_MAGIC: &[u8; 4] = b"TXW1";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PackHeader {
    pub id: String,
    pub name: String,
    pub bbox: [f64; 4],
    pub entities: u32,
    pub addresses: u32,
}

#[derive(Clone, Debug)]
pub struct WasmEntity {
    pub layer: u8,
    pub lat: f32,
    pub lon: f32,
    pub pop_u8: u8,
    pub name: String,
    pub context: String,
    pub norm: String,
}

#[derive(Clone, Debug)]
pub struct WasmAddress {
    pub street_idx: u32,
    pub lat: f32,
    pub lon: f32,
    pub hn: String,
    pub hn_norm: String,
    pub hn_num: Option<i64>,
    pub postcode: String,
}

fn layer_name(layer: u8) -> &'static str {
    match layer {
        0 => "address",
        1 => "street",
        2 => "venue",
        3 => "landmark",
        4 => "campus",
        5 => "neighbourhood",
        6 => "postalcode",
        7 => "locality",
        8 => "region",
        _ => "place",
    }
}

fn layer_specificity(layer: u8) -> f64 {
    match layer {
        0 => 1.0,
        1 => 0.86,
        2 => 0.80,
        3 | 4 => 0.84,
        5 => 0.65,
        6 => 0.62,
        7 => 0.52,
        8 => 0.35,
        _ => 0.45,
    }
}

/// Encode a `PackHeader`, entities, and sorted addresses into the compact `.txw` v1 binary format.
pub fn encode_txw(
    header: &PackHeader,
    entities: &[WasmEntity],
    addresses: &[WasmAddress],
) -> Vec<u8> {
    let hdr_bytes = serde_json::to_vec(header).unwrap_or_default();
    let mut out = Vec::with_capacity(64 + hdr_bytes.len() + entities.len() * 48 + addresses.len() * 20);
    out.extend_from_slice(TXW_MAGIC);
    out.extend_from_slice(&(hdr_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&hdr_bytes);

    out.extend_from_slice(&(entities.len() as u32).to_le_bytes());
    for e in entities {
        out.push(e.layer);
        out.extend_from_slice(&e.lat.to_le_bytes());
        out.extend_from_slice(&e.lon.to_le_bytes());
        out.push(e.pop_u8);
        write_str_u16(&mut out, &e.name);
        write_str_u16(&mut out, &e.context);
        write_str_u16(&mut out, &e.norm);
    }

    out.extend_from_slice(&(addresses.len() as u32).to_le_bytes());
    for a in addresses {
        out.extend_from_slice(&a.street_idx.to_le_bytes());
        out.extend_from_slice(&a.lat.to_le_bytes());
        out.extend_from_slice(&a.lon.to_le_bytes());
        write_str_u8(&mut out, &a.hn);
        write_str_u8(&mut out, &a.postcode);
    }
    out
}

fn write_str_u16(buf: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    let len = b.len().min(u16::MAX as usize);
    buf.extend_from_slice(&(len as u16).to_le_bytes());
    buf.extend_from_slice(&b[..len]);
}

fn write_str_u8(buf: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    let len = b.len().min(u8::MAX as usize);
    buf.push(len as u8);
    buf.extend_from_slice(&b[..len]);
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn read_bytes(&mut self, n: usize) -> Result<&'a [u8], String> {
        if self.pos + n > self.data.len() {
            return Err("unexpected EOF while decoding .txw pack".into());
        }
        let s = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    fn read_u8(&mut self) -> Result<u8, String> {
        Ok(self.read_bytes(1)?[0])
    }

    fn read_u16(&mut self) -> Result<u16, String> {
        let b = self.read_bytes(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn read_u32(&mut self) -> Result<u32, String> {
        let b = self.read_bytes(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_f32(&mut self) -> Result<f32, String> {
        let b = self.read_bytes(4)?;
        Ok(f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_str_u16(&mut self) -> Result<String, String> {
        let n = self.read_u16()? as usize;
        let b = self.read_bytes(n)?;
        Ok(String::from_utf8_lossy(b).into_owned())
    }

    fn read_str_u8(&mut self) -> Result<String, String> {
        let n = self.read_u8()? as usize;
        let b = self.read_bytes(n)?;
        Ok(String::from_utf8_lossy(b).into_owned())
    }
}

fn parse_leading_int(s: &str) -> Option<i64> {
    let digits: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() || digits.len() > 9 {
        return None;
    }
    digits.parse::<i64>().ok()
}

fn grid_cell(lat: f64, lon: f64) -> (i32, i32) {
    ((lat * 100.0).floor() as i32, (lon * 100.0).floor() as i32)
}

/// Pure-Rust in-memory geocoding index for browser WASM execution.
pub struct WasmIndex {
    header: PackHeader,
    entities: Vec<WasmEntity>,
    addresses: Vec<WasmAddress>,
    /// Exact normalized attribute -> entity indices
    norm_to_entities: HashMap<String, Vec<u32>>,
    /// Individual token -> entity indices (for partial/multi-token recall & fuzzy fallback)
    token_to_entities: HashMap<String, Vec<u32>>,
    /// Sorted unique `(norm, entity_indices)` for binary-search prefix autocomplete
    sorted_norms: Vec<(String, Vec<u32>)>,
    /// Street entity index -> `(start, end)` slice inside `addresses`
    street_addr_ranges: HashMap<u32, (usize, usize)>,
    /// 0.01° (~1 km) grid cell -> address indices for sub-millisecond reverse geocoding
    addr_grid: HashMap<(i32, i32), Vec<u32>>,
    /// 0.01° (~1 km) grid cell -> entity indices for reverse fallback
    ent_grid: HashMap<(i32, i32), Vec<u32>>,
}

impl WasmIndex {
    pub fn from_zstd_bytes(zstd_bytes: &[u8]) -> Result<Self, String> {
        let mut decoder = ruzstd::decoding::StreamingDecoder::new(zstd_bytes)
            .map_err(|e| format!("zstd header error: {e}"))?;
        let mut raw = Vec::new();
        decoder
            .read_to_end(&mut raw)
            .map_err(|e| format!("zstd decode error: {e}"))?;
        Self::from_bytes(&raw)
    }

    pub fn from_bytes(data: &[u8]) -> Result<Self, String> {
        let mut c = Cursor::new(data);
        let magic = c.read_bytes(4)?;
        if magic != TXW_MAGIC {
            return Err("invalid .txw magic header (expected TXW1)".into());
        }
        let hdr_len = c.read_u32()? as usize;
        let hdr_bytes = c.read_bytes(hdr_len)?;
        let header: PackHeader =
            serde_json::from_slice(hdr_bytes).map_err(|e| format!("invalid pack header: {e}"))?;

        let ent_count = c.read_u32()? as usize;
        let mut entities = Vec::with_capacity(ent_count);
        let mut norm_to_entities: HashMap<String, Vec<u32>> = HashMap::with_capacity(ent_count);
        let mut token_to_entities: HashMap<String, Vec<u32>> = HashMap::with_capacity(ent_count);
        let mut ent_grid: HashMap<(i32, i32), Vec<u32>> = HashMap::new();

        for idx in 0..ent_count {
            let layer = c.read_u8()?;
            let lat = c.read_f32()?;
            let lon = c.read_f32()?;
            let pop_u8 = c.read_u8()?;
            let name = c.read_str_u16()?;
            let context = c.read_str_u16()?;
            let norm = c.read_str_u16()?;
            let eid = idx as u32;

            if !norm.is_empty() {
                norm_to_entities.entry(norm.clone()).or_default().push(eid);
                for tok in norm.split_whitespace() {
                    if tok.len() >= 2 {
                        let list = token_to_entities.entry(tok.to_string()).or_default();
                        if list.len() < 400 && list.last().copied() != Some(eid) {
                            list.push(eid);
                        }
                    }
                }
            }
            ent_grid
                .entry(grid_cell(lat as f64, lon as f64))
                .or_default()
                .push(eid);
            entities.push(WasmEntity {
                layer,
                lat,
                lon,
                pop_u8,
                name,
                context,
                norm,
            });
        }

        let addr_count = c.read_u32()? as usize;
        let mut addresses = Vec::with_capacity(addr_count);
        let mut street_addr_ranges: HashMap<u32, (usize, usize)> = HashMap::new();
        let mut addr_grid: HashMap<(i32, i32), Vec<u32>> = HashMap::new();

        for idx in 0..addr_count {
            let street_idx = c.read_u32()?;
            let lat = c.read_f32()?;
            let lon = c.read_f32()?;
            let hn = c.read_str_u8()?;
            let postcode = c.read_str_u8()?;
            let hn_norm = normalize_housenumber(&hn);
            let hn_num = parse_leading_int(&hn_norm);

            street_addr_ranges
                .entry(street_idx)
                .and_modify(|r| r.1 = idx + 1)
                .or_insert((idx, idx + 1));
            addr_grid
                .entry(grid_cell(lat as f64, lon as f64))
                .or_default()
                .push(idx as u32);
            addresses.push(WasmAddress {
                street_idx,
                lat,
                lon,
                hn,
                hn_norm,
                hn_num,
                postcode,
            });
        }

        let mut sorted_norms: Vec<(String, Vec<u32>)> = norm_to_entities
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        sorted_norms.sort_unstable_by(|a, b| a.0.cmp(&b.0));

        Ok(Self {
            header,
            entities,
            addresses,
            norm_to_entities,
            token_to_entities,
            sorted_norms,
            street_addr_ranges,
            addr_grid,
            ent_grid,
        })
    }

    pub fn stats(&self) -> Value {
        json!({
            "engine": "texspace-wasm",
            "version": env!("CARGO_PKG_VERSION"),
            "id": self.header.id,
            "name": self.header.name,
            "bbox": self.header.bbox,
            "entities": self.entities.len(),
            "addresses": self.addresses.len(),
        })
    }

    fn format_label(name: &str, context: &str, postcode: Option<&str>) -> String {
        if context.is_empty() {
            if let Some(pc) = postcode.filter(|p| !p.is_empty()) {
                format!("{name}, {pc}")
            } else {
                name.to_string()
            }
        } else if let Some(pc) = postcode.filter(|p| !p.is_empty() && !context.contains(*p)) {
            format!("{name}, {context}, {pc}")
        } else {
            format!("{name}, {context}")
        }
    }

    fn resolve_housenumber_on_streets(
        &self,
        street_ids: &[u32],
        hn_raw: &str,
        focus: Option<(f64, f64)>,
    ) -> Option<(u32, f64, f64, String, &'static str, String)> {
        let target_norm = normalize_housenumber(hn_raw);
        let target_num = parse_leading_int(&target_norm);
        let mut exact_best: Option<(f64, u32, f64, f64, String, String)> = None;
        let mut anchors: Vec<(i64, u32, f64, f64, String)> = Vec::new();

        for &sid in street_ids {
            let Some(&(start, end)) = self.street_addr_ranges.get(&sid) else {
                continue;
            };
            for a in &self.addresses[start..end] {
                if a.hn_norm == target_norm {
                    let dist = focus
                        .map(|(fla, flo)| haversine_meters(fla, flo, a.lat as f64, a.lon as f64))
                        .unwrap_or(0.0);
                    if exact_best.as_ref().is_none_or(|b| dist < b.0) {
                        exact_best = Some((
                            dist,
                            sid,
                            a.lat as f64,
                            a.lon as f64,
                            a.hn.clone(),
                            a.postcode.clone(),
                        ));
                    }
                }
                if let Some(n) = a.hn_num {
                    anchors.push((n, sid, a.lat as f64, a.lon as f64, a.postcode.clone()));
                }
            }
        }

        if let Some((_, sid, lat, lon, hn, pc)) = exact_best {
            return Some((sid, lat, lon, hn, "rooftop", pc));
        }

        let target = target_num?;
        if anchors.len() < 2 {
            return None;
        }
        anchors.sort_unstable_by_key(|a| a.0);
        // Prefer same-parity bracketing anchors for chord-thinned packs
        let same_parity: Vec<&(i64, u32, f64, f64, String)> = anchors
            .iter()
            .filter(|a| (a.0 & 1) == (target & 1))
            .collect();
        let pool: Vec<&(i64, u32, f64, f64, String)> = if same_parity.len() >= 2 {
            same_parity
        } else {
            anchors.iter().collect()
        };
        let pos = pool.partition_point(|a| a.0 < target);
        if pos > 0 && pos < pool.len() {
            let lo = pool[pos - 1];
            let hi = pool[pos];
            let span = (hi.0 - lo.0) as f64;
            if span > 0.0 && span <= 400.0 {
                let d_m = haversine_meters(lo.2, lo.3, hi.2, hi.3);
                if d_m <= 1_500.0 {
                    let t = ((target - lo.0) as f64 / span).clamp(0.0, 1.0);
                    let lat = lo.2 + t * (hi.2 - lo.2);
                    let lon = lo.3 + t * (hi.3 - lo.3);
                    let pc = if !lo.4.is_empty() {
                        lo.4.clone()
                    } else {
                        hi.4.clone()
                    };
                    return Some((lo.1, lat, lon, hn_raw.to_string(), "interpolated", pc));
                }
            }
        }
        None
    }

    pub fn search(&self, query: &str, limit: usize, focus: Option<(f64, f64)>) -> Value {
        let limit = limit.clamp(1, 25);
        if let Some((lat, lon, kind)) = parse_direct_coordinate(query) {
            return json!({
                "query": query,
                "count": 1,
                "results": [{
                    "label": format!("{lat:.6}, {lon:.6}"),
                    "lat": (lat * 1e6).round() / 1e6,
                    "lon": (lon * 1e6).round() / 1e6,
                    "layer": "coordinate",
                    "match_level": kind,
                    "verification_status": "verified_rooftop",
                    "deliverable": true,
                    "confidence": 0.99,
                }],
            });
        }

        let tokens = tokenize(query);
        if tokens.is_empty() {
            return json!({ "query": query, "count": 0, "results": [] });
        }
        let sub_premise = extract_sub_premise(query, &tokens);
        let unit_mask = sub_premise.as_ref().map(|u| u.token_mask).unwrap_or(0);
        let unit_disp = sub_premise.as_ref().map(|u| u.display.clone());

        let active_tokens: Vec<String> = tokens
            .iter()
            .enumerate()
            .filter(|(idx, _)| *idx >= 64 || (unit_mask & (1u64 << *idx)) == 0)
            .map(|(_, t)| t.clone())
            .collect();

        // Detect leading/candidate house number
        let hn_candidate: Option<(usize, String)> = active_tokens
            .iter()
            .enumerate()
            .find(|(idx, t)| {
                (*idx == 0 || *idx + 1 == active_tokens.len())
                    && t.len() <= 7
                    && t.as_bytes()[0].is_ascii_digit()
                    && !is_five_digit_zip(t)
            })
            .map(|(i, t)| (i, t.clone()));

        // Collect candidate entities from contiguous subsequences (longest first) + token fallback
        let mut cand_hits: HashMap<u32, (f64, usize)> = HashMap::new();
        let n = active_tokens.len();
        for len in (1..=n.min(5)).rev() {
            for start in 0..=(n - len) {
                if hn_candidate.as_ref().is_some_and(|(hi, _)| len == 1 && *hi == start) {
                    continue;
                }
                let phrase = active_tokens[start..start + len].join(" ");
                let norm = normalize_attribute(&phrase);
                if let Some(eids) = self.norm_to_entities.get(&norm) {
                    let bonus = (len as f64) * 3.0;
                    for &eid in eids {
                        let e = cand_hits.entry(eid).or_insert((0.0, 0));
                        if bonus > e.0 {
                            e.0 = bonus;
                            e.1 = len;
                        }
                    }
                }
            }
        }

        // Token-based & fuzzy recall when exact phrase missed
        if cand_hits.is_empty() {
            let non_hn: Vec<&str> = active_tokens
                .iter()
                .enumerate()
                .filter(|(i, _)| hn_candidate.as_ref().is_none_or(|(hi, _)| hi != i))
                .map(|(_, t)| t.as_str())
                .collect();
            let mut token_counts: HashMap<u32, usize> = HashMap::new();
            for tok in &non_hn {
                if let Some(eids) = self.token_to_entities.get(*tok) {
                    for &eid in eids {
                        *token_counts.entry(eid).or_insert(0) += 1;
                    }
                }
            }
            for (eid, cnt) in token_counts {
                cand_hits.insert(eid, (cnt as f64 * 1.8, cnt));
            }
        }

        // Fuzzy fallback over normalized street/place names when typos prevented exact token hit
        if cand_hits.is_empty() {
            let probe = active_tokens
                .iter()
                .enumerate()
                .filter(|(i, _)| hn_candidate.as_ref().is_none_or(|(hi, _)| hi != i))
                .map(|(_, t)| t.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            let probe_norm = normalize_attribute(&probe);
            if probe_norm.len() >= 3 {
                for (norm, eids) in &self.sorted_norms {
                    let sim = strsim::jaro_winkler(&probe_norm, norm);
                    if sim >= 0.84 {
                        for &eid in eids {
                            cand_hits
                                .entry(eid)
                                .and_modify(|v| v.0 = v.0.max(sim * 2.5))
                                .or_insert((sim * 2.5, 1));
                        }
                    }
                }
            }
        }

        // Group matching street entities by normalized name for pooled house-number resolution
        let mut results: Vec<(f64, Value)> = Vec::new();
        let mut handled_streets: HashSet<String> = HashSet::new();

        if let Some((_, ref hn)) = hn_candidate {
            let mut street_groups: HashMap<String, (f64, Vec<u32>)> = HashMap::new();
            for (&eid, &(base_sc, _)) in &cand_hits {
                let ent = &self.entities[eid as usize];
                if ent.layer == 1 {
                    let entry = street_groups
                        .entry(ent.norm.clone())
                        .or_insert_with(|| (base_sc, Vec::new()));
                    entry.0 = entry.0.max(base_sc);
                    entry.1.push(eid);
                }
            }
            for (snorm, (base_sc, sids)) in street_groups {
                if let Some((sid, lat, lon, resolved_hn, level, pc)) =
                    self.resolve_housenumber_on_streets(&sids, hn, focus)
                {
                    let ent = &self.entities[sid as usize];
                    let ctx_match = context_bonus(&active_tokens, &ent.context, &pc);
                    let prox = focus_bonus(focus, lat, lon);
                    let lvl_bonus = if level == "rooftop" { 4.2 } else { 3.3 };
                    let score = base_sc + lvl_bonus + ctx_match + prox + (ent.pop_u8 as f64 / 255.0) * 0.4;
                    let conf = (score / 11.5).clamp(0.45, 0.99);
                    let line1 = match &unit_disp {
                        Some(u) => format!("{resolved_hn} {} {u}", ent.name),
                        None => format!("{resolved_hn} {}", ent.name),
                    };
                    let label = Self::format_label(&line1, &ent.context, Some(&pc));
                    let ver_status = if level == "rooftop" {
                        "verified_rooftop"
                    } else {
                        "interpolated"
                    };
                    let mut comps = json!({
                        "housenumber": resolved_hn,
                        "street": ent.name,
                    });
                    if let Some(u) = &unit_disp {
                        comps["unit"] = json!(u);
                    }
                    if !pc.is_empty() {
                        comps["postcode"] = json!(pc);
                    }
                    if !ent.context.is_empty() {
                        comps["locality"] = json!(ent.context.split(',').next().unwrap_or("").trim());
                    }
                    let mut formatted = vec![line1];
                    if !ent.context.is_empty() {
                        formatted.push(if !pc.is_empty() && !ent.context.contains(&pc) {
                            format!("{} {pc}", ent.context)
                        } else {
                            ent.context.clone()
                        });
                    }
                    handled_streets.insert(snorm);
                    results.push((
                        score,
                        json!({
                            "label": label,
                            "lat": (lat * 1e6).round() / 1e6,
                            "lon": (lon * 1e6).round() / 1e6,
                            "layer": "address",
                            "match_level": level,
                            "verification_status": ver_status,
                            "deliverable": true,
                            "confidence": (conf * 1000.0).round() / 1000.0,
                            "housenumber": resolved_hn,
                            "unit": unit_disp,
                            "components": comps,
                            "formatted_lines": formatted,
                        }),
                    ));
                }
            }
        }

        for (&eid, &(base_sc, _)) in &cand_hits {
            let ent = &self.entities[eid as usize];
            if ent.layer == 1 && handled_streets.contains(&ent.norm) {
                continue;
            }
            let lat = ent.lat as f64;
            let lon = ent.lon as f64;
            let ctx_match = context_bonus(&active_tokens, &ent.context, "");
            let prox = focus_bonus(focus, lat, lon);
            let score = base_sc
                + layer_specificity(ent.layer) * 1.4
                + (ent.pop_u8 as f64 / 255.0) * 0.9
                + ctx_match
                + prox;
            let conf = (score / 9.5).clamp(0.25, 0.97);
            let label = Self::format_label(&ent.name, &ent.context, None);
            let lname = layer_name(ent.layer);
            let ver_status = match ent.layer {
                1 => "street_only",
                6 => "postcode_only",
                5 | 7 => "locality_only",
                2..=4 => "poi",
                _ => "unverified",
            };
            results.push((
                score,
                json!({
                    "label": label,
                    "lat": (lat * 1e6).round() / 1e6,
                    "lon": (lon * 1e6).round() / 1e6,
                    "layer": lname,
                    "match_level": lname,
                    "verification_status": ver_status,
                    "deliverable": false,
                    "confidence": (conf * 1000.0).round() / 1000.0,
                }),
            ));
        }

        results.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
        let mut deduped: Vec<Value> = Vec::with_capacity(limit);
        let mut seen_labels: HashSet<String> = HashSet::new();
        for (_, item) in results {
            let lbl = item["label"].as_str().unwrap_or("").to_ascii_lowercase();
            if seen_labels.insert(lbl) {
                deduped.push(item);
                if deduped.len() >= limit {
                    break;
                }
            }
        }

        json!({
            "query": query,
            "count": deduped.len(),
            "results": deduped,
        })
    }

    pub fn autocomplete(&self, prefix: &str, limit: usize, focus: Option<(f64, f64)>) -> Value {
        let limit = limit.clamp(1, 20);
        let tokens = tokenize(prefix);
        if tokens.is_empty() {
            return json!({ "query": prefix, "count": 0, "results": [] });
        }

        let mut scored: Vec<(f64, Value)> = Vec::new();
        let leading_hn = tokens[0].len() <= 7
            && tokens[0].as_bytes()[0].is_ascii_digit()
            && !is_five_digit_zip(&tokens[0]);

        if leading_hn && tokens.len() >= 2 {
            let hn = &tokens[0];
            let street_pref = normalize_attribute(&tokens[1..].join(" "));
            if street_pref.len() >= 2 {
                let start = self
                    .sorted_norms
                    .partition_point(|(k, _)| k.as_str() < street_pref.as_str());
                for (norm, eids) in self.sorted_norms[start..].iter().take(64) {
                    if !norm.starts_with(&street_pref) {
                        break;
                    }
                    let sids: Vec<u32> = eids
                        .iter()
                        .copied()
                        .filter(|&id| self.entities[id as usize].layer == 1)
                        .collect();
                    if sids.is_empty() {
                        continue;
                    }
                    if let Some((sid, lat, lon, resolved_hn, level, pc)) =
                        self.resolve_housenumber_on_streets(&sids, hn, focus)
                    {
                        let ent = &self.entities[sid as usize];
                        let name = format!("{resolved_hn} {}", ent.name);
                        let label = Self::format_label(&name, &ent.context, Some(&pc));
                        let highlights = compute_highlights(prefix, &label);
                        let completeness = (street_pref.len() as f64 / norm.len().max(1) as f64).min(1.0);
                        let sc = 5.0
                            + completeness * 2.0
                            + if level == "rooftop" { 1.5 } else { 0.8 }
                            + focus_bonus(focus, lat, lon);
                        scored.push((
                            sc,
                            json!({
                                "label": label,
                                "lat": (lat * 1e6).round() / 1e6,
                                "lon": (lon * 1e6).round() / 1e6,
                                "layer": "address",
                                "match_level": level,
                                "confidence": (sc / 10.0).clamp(0.4, 0.99),
                                "housenumber": resolved_hn,
                                "components": {
                                    "housenumber": resolved_hn,
                                    "street": ent.name,
                                    "postcode": if pc.is_empty() { Value::Null } else { json!(pc) },
                                },
                                "highlights": highlights,
                            }),
                        ));
                    }
                }
            }
        }

        // Prefix scan over normalized names (streets, POIs, localities, postcodes)
        let norm_pref = normalize_attribute(&tokens.join(" "));
        if !norm_pref.is_empty() {
            let start = self
                .sorted_norms
                .partition_point(|(k, _)| k.as_str() < norm_pref.as_str());
            for (norm, eids) in self.sorted_norms[start..].iter().take(64) {
                if !norm.starts_with(&norm_pref) {
                    break;
                }
                for &eid in eids.iter().take(2) {
                    let ent = &self.entities[eid as usize];
                    let lat = ent.lat as f64;
                    let lon = ent.lon as f64;
                    let label = Self::format_label(&ent.name, &ent.context, None);
                    let highlights = compute_highlights(prefix, &label);
                    let completeness = (norm_pref.len() as f64 / norm.len().max(1) as f64).min(1.0);
                    let sc = completeness * 2.4
                        + (ent.pop_u8 as f64 / 255.0) * 2.5
                        + layer_specificity(ent.layer)
                        + focus_bonus(focus, lat, lon);
                    scored.push((
                        sc,
                        json!({
                            "label": label,
                            "lat": (lat * 1e6).round() / 1e6,
                            "lon": (lon * 1e6).round() / 1e6,
                            "layer": layer_name(ent.layer),
                            "match_level": "autocomplete",
                            "confidence": (sc / 8.5).clamp(0.3, 0.98),
                            "highlights": highlights,
                        }),
                    ));
                }
            }
        }

        scored.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
        let mut out = Vec::with_capacity(limit);
        let mut seen = HashSet::new();
        for (_, item) in scored {
            let key = item["label"].as_str().unwrap_or("").to_ascii_lowercase();
            if seen.insert(key) {
                out.push(item);
                if out.len() >= limit {
                    break;
                }
            }
        }
        json!({
            "query": prefix,
            "count": out.len(),
            "results": out,
        })
    }

    pub fn reverse(&self, lat: f64, lon: f64, limit: usize) -> Value {
        let limit = limit.clamp(1, 20);
        let (gx, gy) = grid_cell(lat, lon);
        let mut hits: Vec<(f64, Value)> = Vec::new();

        for dx in -1..=1 {
            for dy in -1..=1 {
                if let Some(aids) = self.addr_grid.get(&(gx + dx, gy + dy)) {
                    for &aid in aids {
                        let a = &self.addresses[aid as usize];
                        let d = haversine_meters(lat, lon, a.lat as f64, a.lon as f64);
                        if d <= 500.0 {
                            let st = &self.entities[a.street_idx as usize];
                            let name = format!("{} {}", a.hn, st.name);
                            let label = Self::format_label(&name, &st.context, Some(&a.postcode));
                            hits.push((
                                d,
                                json!({
                                    "label": label,
                                    "lat": (a.lat as f64 * 1e6).round() / 1e6,
                                    "lon": (a.lon as f64 * 1e6).round() / 1e6,
                                    "distance_m": (d * 10.0).round() / 10.0,
                                    "layer": "address",
                                    "match_level": "rooftop",
                                    "housenumber": a.hn,
                                    "street": st.name,
                                    "postcode": a.postcode,
                                }),
                            ));
                        }
                    }
                }
            }
        }

        if hits.is_empty() {
            for dx in -2..=2 {
                for dy in -2..=2 {
                    if let Some(eids) = self.ent_grid.get(&(gx + dx, gy + dy)) {
                        for &eid in eids {
                            let e = &self.entities[eid as usize];
                            let d = haversine_meters(lat, lon, e.lat as f64, e.lon as f64);
                            if d <= 2_500.0 {
                                let label = Self::format_label(&e.name, &e.context, None);
                                hits.push((
                                    d,
                                    json!({
                                        "label": label,
                                        "lat": (e.lat as f64 * 1e6).round() / 1e6,
                                        "lon": (e.lon as f64 * 1e6).round() / 1e6,
                                        "distance_m": (d * 10.0).round() / 10.0,
                                        "layer": layer_name(e.layer),
                                        "match_level": layer_name(e.layer),
                                    }),
                                ));
                            }
                        }
                    }
                }
            }
        }

        hits.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        let results: Vec<Value> = hits.into_iter().take(limit).map(|(_, v)| v).collect();
        json!({
            "point": { "lat": lat, "lon": lon },
            "count": results.len(),
            "results": results,
        })
    }

    pub fn verify(&self, query: &str) -> Value {
        let res = self.search(query, 3, None);
        let Some(top) = res["results"].as_array().and_then(|a| a.first()) else {
            return json!({
                "query": query,
                "verified": false,
                "deliverable": false,
                "status": "unverified",
                "confidence": 0.0,
            });
        };
        json!({
            "query": query,
            "verified": top["deliverable"].as_bool().unwrap_or(false),
            "deliverable": top["deliverable"].as_bool().unwrap_or(false),
            "status": top["verification_status"],
            "match_level": top["match_level"],
            "confidence": top["confidence"],
            "label": top["label"],
            "formatted_lines": top["formatted_lines"],
            "components": top["components"],
            "coordinates": { "lat": top["lat"], "lon": top["lon"] },
        })
    }
}

fn is_five_digit_zip(s: &str) -> bool {
    s.len() == 5 && s.bytes().all(|b| b.is_ascii_digit())
}

fn focus_bonus(focus: Option<(f64, f64)>, lat: f64, lon: f64) -> f64 {
    match focus {
        Some((fla, flo)) => {
            let d_km = haversine_meters(fla, flo, lat, lon) / 1000.0;
            1.4 / (1.0 + d_km / 10.0)
        }
        None => 0.0,
    }
}

fn context_bonus(tokens: &[String], context: &str, postcode: &str) -> f64 {
    let ctx_norm = normalize_attribute(context);
    let mut b = 0.0;
    for t in tokens {
        if !postcode.is_empty() && postcode.eq_ignore_ascii_case(t) {
            b += 1.2;
        } else if t.len() >= 3 && ctx_norm.contains(t.as_str()) {
            b += 0.45;
        }
    }
    b
}

fn compute_highlights(query: &str, label: &str) -> Vec<[usize; 2]> {
    let q_tokens = tokenize(query);
    if q_tokens.is_empty() || label.is_empty() {
        return Vec::new();
    }
    let chars: Vec<char> = label.chars().collect();
    let mut spans = Vec::new();
    let mut i = 0;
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

/// JavaScript / TypeScript WebAssembly handle for offline browser geocoding.
#[wasm_bindgen]
pub struct TexspaceWasm {
    inner: WasmIndex,
}

#[wasm_bindgen]
impl TexspaceWasm {
    /// Load a compressed `.txw.zst` browser pack directly in memory (pure-Rust `ruzstd`).
    #[wasm_bindgen(js_name = fromZstdBytes)]
    pub fn from_zstd_bytes(bytes: &[u8]) -> Result<TexspaceWasm, JsValue> {
        let inner = WasmIndex::from_zstd_bytes(bytes).map_err(|e| JsValue::from_str(&e))?;
        Ok(Self { inner })
    }

    /// Load an uncompressed `.txw` browser pack.
    #[wasm_bindgen(js_name = fromBytes)]
    pub fn from_bytes(bytes: &[u8]) -> Result<TexspaceWasm, JsValue> {
        let inner = WasmIndex::from_bytes(bytes).map_err(|e| JsValue::from_str(&e))?;
        Ok(Self { inner })
    }

    /// Return pack metadata & entity/rooftop counts as JSON.
    #[wasm_bindgen(js_name = statsJson)]
    pub fn stats_json(&self) -> String {
        self.inner.stats().to_string()
    }

    /// Forward geocode an address, street, POI, or coordinate offline; returns JSON string.
    #[wasm_bindgen(js_name = searchJson)]
    pub fn search_json(
        &self,
        query: &str,
        limit: usize,
        focus_lat: Option<f64>,
        focus_lon: Option<f64>,
    ) -> String {
        self.inner
            .search(query, limit, focus_lat.zip(focus_lon))
            .to_string()
    }

    /// Incremental typeahead autocomplete with UTF-8 `highlights` spans and `components`.
    #[wasm_bindgen(js_name = autocompleteJson)]
    pub fn autocomplete_json(
        &self,
        prefix: &str,
        limit: usize,
        focus_lat: Option<f64>,
        focus_lon: Option<f64>,
    ) -> String {
        self.inner
            .autocomplete(prefix, limit, focus_lat.zip(focus_lon))
            .to_string()
    }

    /// Offline reverse geocoding (`(lat, lon)` -> nearest rooftop/street/POI).
    #[wasm_bindgen(js_name = reverseJson)]
    pub fn reverse_json(&self, lat: f64, lon: f64, limit: usize) -> String {
        self.inner.reverse(lat, lon, limit).to_string()
    }

    /// Offline address verification & standardization.
    #[wasm_bindgen(js_name = verifyJson)]
    pub fn verify_json(&self, query: &str) -> String {
        self.inner.verify(query).to_string()
    }
}

/// Sans-I/O HTTP-Range client for cloud-native `.txg` archives (`router.txg` + 128 `shards/*.txg`).
///
/// Works in Browsers, Cloudflare Workers, Deno, Bun, and Node.js with zero backend servers:
/// call `beginQuery()`, loop `step*Json()` -> `Promise.all(fetch Range)` -> `provideRange(...)`
/// -> `finishRound()` until `{"done": true, "result": ...}`.
#[wasm_bindgen]
pub struct TxgClient {
    target: texspace_txg::TxgTarget,
    cache: texspace_txg::TxgCache,
}

#[wasm_bindgen]
impl TxgClient {
    /// Create a global multi-shard TXG client anchored at `router.txg`.
    #[wasm_bindgen(js_name = routed)]
    pub fn routed(router_path: &str) -> Self {
        Self {
            target: texspace_txg::TxgTarget::Routed {
                router_path: router_path.to_string(),
            },
            cache: texspace_txg::TxgCache::new(),
        }
    }

    /// Create a standalone single-shard TXG client (e.g. `us_ca.txg`).
    #[wasm_bindgen(js_name = singleShard)]
    pub fn single_shard(shard_path: &str) -> Self {
        Self {
            target: texspace_txg::TxgTarget::SingleShard {
                shard_path: shard_path.to_string(),
            },
            cache: texspace_txg::TxgCache::new(),
        }
    }

    /// Reset per-query telemetry counters before starting a new query loop.
    #[wasm_bindgen(js_name = beginQuery)]
    pub fn begin_query(&mut self) {
        self.cache.begin_query();
    }

    /// Supply fetched bytes for one `RangeReq` emitted by `step*Json()`.
    #[wasm_bindgen(js_name = provideRange)]
    pub fn provide_range(
        &mut self,
        path: &str,
        offset: f64,
        len: u32,
        clamp_eof: bool,
        bytes: &[u8],
    ) {
        self.cache.insert_single_range(
            texspace_txg::RangeReq {
                path: path.to_string(),
                offset: offset.max(0.0) as u64,
                len,
                clamp_eof,
            },
            bytes.to_vec(),
        );
    }

    /// Mark one parallel `Promise.all` fetch round complete (increments `rtt_rounds`).
    #[wasm_bindgen(js_name = finishRound)]
    pub fn finish_round(&mut self) {
        self.cache.finish_round();
    }

    /// Advance a Sans-I/O forward search step.
    /// Pass `NaN` for `focus_lat`/`focus_lon` when unfocused.
    #[wasm_bindgen(js_name = stepSearchJson)]
    pub fn step_search_json(
        &mut self,
        query: &str,
        limit: usize,
        focus_lat: f64,
        focus_lon: f64,
    ) -> String {
        let opts = texspace_txg::TxgQueryOptions {
            limit,
            focus_lat: focus_lat.is_finite().then_some(focus_lat),
            focus_lon: focus_lon.is_finite().then_some(focus_lon),
        };
        serialize_txg_step(texspace_txg::step_search(
            &self.target,
            &mut self.cache,
            query,
            &opts,
        ))
    }

    /// Advance a Sans-I/O address verification step.
    #[wasm_bindgen(js_name = stepVerifyJson)]
    pub fn step_verify_json(
        &mut self,
        query: &str,
        focus_lat: f64,
        focus_lon: f64,
    ) -> String {
        let opts = texspace_txg::TxgQueryOptions {
            limit: 5,
            focus_lat: focus_lat.is_finite().then_some(focus_lat),
            focus_lon: focus_lon.is_finite().then_some(focus_lon),
        };
        serialize_txg_step(texspace_txg::step_verify(
            &self.target,
            &mut self.cache,
            query,
            &opts,
        ))
    }

    /// Advance a Sans-I/O checkout autocomplete step.
    #[wasm_bindgen(js_name = stepAutocompleteJson)]
    pub fn step_autocomplete_json(
        &mut self,
        prefix: &str,
        limit: usize,
        focus_lat: f64,
        focus_lon: f64,
    ) -> String {
        let opts = texspace_txg::TxgQueryOptions {
            limit,
            focus_lat: focus_lat.is_finite().then_some(focus_lat),
            focus_lon: focus_lon.is_finite().then_some(focus_lon),
        };
        serialize_txg_step(texspace_txg::step_autocomplete(
            &self.target,
            &mut self.cache,
            prefix,
            &opts,
        ))
    }

    /// Advance a Sans-I/O reverse geocoding step.
    #[wasm_bindgen(js_name = stepReverseJson)]
    pub fn step_reverse_json(&mut self, lat: f64, lon: f64, limit: usize) -> String {
        serialize_txg_step(texspace_txg::step_reverse(
            &self.target,
            &mut self.cache,
            lat,
            lon,
            limit,
        ))
    }

    /// Pre-warm `router.txg` root (and optionally the enclosing regional shard root + macro admin
    /// polygons when finite `lat`/`lon` are passed; pass `NaN` to prefetch the planet router only).
    #[wasm_bindgen(js_name = stepPrefetchJson)]
    pub fn step_prefetch_json(&mut self, lat: f64, lon: f64) -> String {
        serialize_txg_step(texspace_txg::step_prefetch(
            &self.target,
            &mut self.cache,
            lat.is_finite().then_some(lat),
            lon.is_finite().then_some(lon),
        ))
    }

    /// Lifetime cache telemetry (`cached_blocks`, `total_bytes_fetched`, `total_range_requests`, `total_cache_hits`).
    #[wasm_bindgen(js_name = cacheStatsJson)]
    pub fn cache_stats_json(&self) -> String {
        json!({
            "cached_blocks": self.cache.cached_block_count(),
            "total_bytes_fetched": self.cache.total_bytes_fetched,
            "total_range_requests": self.cache.total_range_requests,
            "total_cache_hits": self.cache.total_cache_hits,
        })
        .to_string()
    }
}

fn serialize_txg_step<T: Serialize, E: std::fmt::Display>(
    res: Result<texspace_txg::Step<T>, E>,
) -> String {
    match res {
        Ok(texspace_txg::Step::NeedRanges(ranges)) => json!({
            "done": false,
            "ranges": ranges,
        })
        .to_string(),
        Ok(texspace_txg::Step::Done(result)) => json!({
            "done": true,
            "result": result,
        })
        .to_string(),
        Err(e) => json!({
            "done": true,
            "error": e.to_string(),
        })
        .to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wasm_pack_encode_decode_search_autocomplete_reverse_verify() {
        let header = PackHeader {
            id: "test_sf".into(),
            name: "San Francisco Test".into(),
            bbox: [37.70, -122.52, 37.82, -122.35],
            entities: 2,
            addresses: 2,
        };
        let entities = vec![
            WasmEntity {
                layer: 1,
                lat: 37.72047,
                lon: -122.43765,
                pop_u8: 180,
                name: "Mission Street".into(),
                context: "San Francisco, California".into(),
                norm: "mission st".into(),
            },
            WasmEntity {
                layer: 3,
                lat: 37.81993,
                lon: -122.47826,
                pop_u8: 250,
                name: "Golden Gate Bridge".into(),
                context: "San Francisco, California".into(),
                norm: "golden gate bridge".into(),
            },
        ];
        let addresses = vec![
            WasmAddress {
                street_idx: 0,
                lat: 37.72047,
                lon: -122.43765,
                hn: "4865".into(),
                hn_norm: "4865".into(),
                hn_num: Some(4865),
                postcode: "94112".into(),
            },
            WasmAddress {
                street_idx: 0,
                lat: 37.72087,
                lon: -122.43745,
                hn: "4869".into(),
                hn_norm: "4869".into(),
                hn_num: Some(4869),
                postcode: "94112".into(),
            },
        ];

        let raw = encode_txw(&header, &entities, &addresses);
        let idx = WasmIndex::from_bytes(&raw).unwrap();

        // Exact rooftop + unit extraction
        let s = idx.search("4865 Mission St Apt 4B, San Francisco 94112", 5, None);
        assert_eq!(s["results"][0]["match_level"], "rooftop");
        assert_eq!(s["results"][0]["deliverable"], true);
        assert_eq!(s["results"][0]["unit"], "Apt 4B");

        // Same-parity interpolation between 4865 and 4869 -> 4867
        let interp = idx.search("4867 Mission St", 3, None);
        assert_eq!(interp["results"][0]["match_level"], "interpolated");
        assert_eq!(interp["results"][0]["deliverable"], true);

        // Autocomplete with highlights
        let ac = idx.autocomplete("4865 Miss", 5, None);
        assert_eq!(ac["results"][0]["housenumber"], "4865");
        assert_eq!(ac["results"][0]["highlights"], json!([[0, 9]]));

        // Reverse geocoding
        let rev = idx.reverse(37.72048, -122.43764, 1);
        assert_eq!(rev["results"][0]["housenumber"], "4865");

        // Verify
        let ver = idx.verify("4865 Mission St 94112");
        assert_eq!(ver["verified"], true);
        assert_eq!(ver["status"], "verified_rooftop");
    }
}
