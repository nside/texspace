//! Build-time full-resolution 5-slot admin PIP grid index (TXG v4).

use std::collections::HashMap;

use geo::{BoundingRect, Contains, Coord, Geometry, LineString, Point, Polygon, Simplify};
use texspace_spatial::haversine_meters;
use texspace_text::normalize_attribute;

use crate::codec::NO_ADMIN;
use crate::format::TxgAdmin;
use crate::query::admin::{is_lga_council_name, strip_lga_wrapper};

const PIP_GRID_DIM: usize = 64;
const PIP_BORDER_SLIVER_M: f64 = 120.0;

struct SubPoly {
    min_lat: f64,
    max_lat: f64,
    min_lon: f64,
    max_lon: f64,
    poly: Polygon<f64>,
}

struct PolyEntry {
    macro_idx: u32,
    min_lat: f64,
    max_lat: f64,
    min_lon: f64,
    max_lon: f64,
    area: f64,
    total_verts: usize,
    sub_polys: Vec<SubPoly>,
}

impl PolyEntry {
    fn from_geom(macro_idx: u32, g: &Geometry<f64>) -> Option<Self> {
        let mut raw_polys: Vec<&Polygon<f64>> = Vec::new();
        match g {
            Geometry::Polygon(p) => raw_polys.push(p),
            Geometry::MultiPolygon(mp) => raw_polys.extend(mp.0.iter()),
            _ => return None,
        }
        let mut sub_polys = Vec::with_capacity(raw_polys.len());
        let (mut min_lat, mut max_lat) = (f64::INFINITY, f64::NEG_INFINITY);
        let (mut min_lon, mut max_lon) = (f64::INFINITY, f64::NEG_INFINITY);
        let mut total_verts = 0usize;
        for p in raw_polys {
            let owned = if p.exterior().0.len() > 1_500 {
                p.simplify(&0.0003)
            } else {
                p.clone()
            };
            let Some(r) = owned.bounding_rect() else {
                continue;
            };
            total_verts += owned.exterior().0.len();
            min_lat = min_lat.min(r.min().y);
            max_lat = max_lat.max(r.max().y);
            min_lon = min_lon.min(r.min().x);
            max_lon = max_lon.max(r.max().x);
            sub_polys.push(SubPoly {
                min_lat: r.min().y,
                max_lat: r.max().y,
                min_lon: r.min().x,
                max_lon: r.max().x,
                poly: owned,
            });
        }
        if sub_polys.is_empty() {
            return None;
        }
        let area = (max_lon - min_lon).abs() * (max_lat - min_lat).abs();
        Some(Self {
            macro_idx,
            min_lat,
            max_lat,
            min_lon,
            max_lon,
            area,
            total_verts,
            sub_polys,
        })
    }

    #[inline]
    fn contains(&self, lat: f64, lon: f64) -> bool {
        if lat < self.min_lat || lat > self.max_lat || lon < self.min_lon || lon > self.max_lon {
            return false;
        }
        let pt = Point::new(lon, lat);
        self.sub_polys.iter().any(|sp| {
            lat >= sp.min_lat
                && lat <= sp.max_lat
                && lon >= sp.min_lon
                && lon <= sp.max_lon
                && sp.poly.contains(&pt)
        })
    }

    fn edge_dist_m(&self, lat: f64, lon: f64, pad_deg: f64) -> f64 {
        let mut best = f64::INFINITY;
        let lon_pad = pad_deg * 1.5;
        for sp in &self.sub_polys {
            if sp.poly.exterior().0.len() <= 12_000
                && lat >= sp.min_lat - pad_deg
                && lat <= sp.max_lat + pad_deg
                && lon >= sp.min_lon - lon_pad
                && lon <= sp.max_lon + lon_pad
            {
                let d = linestring_dist_m(lat, lon, sp.poly.exterior());
                if d < best {
                    best = d;
                }
            }
        }
        best
    }
}

fn name_matches_metro(admin_norm: &str, loc_norm: &str) -> bool {
    if loc_norm.is_empty() {
        return false;
    }
    admin_norm == loc_norm
        || strip_lga_wrapper(admin_norm) == loc_norm
        || admin_norm
            .strip_prefix("greater ")
            .is_some_and(|rest| rest.trim() == loc_norm)
}

fn build_admin_to_loc_map(
    polys: &[PolyEntry],
    max_area: f64,
    macros: &[TxgAdmin],
    macro_norms: &[String],
    all_loc_indices: &[u32],
) -> HashMap<u32, u32> {
    let mut out = HashMap::new();
    for pe in polys {
        if pe.area >= max_area {
            continue;
        }
        let an = macro_norms[pe.macro_idx as usize].as_str();
        if let Some(&lmi) = all_loc_indices
            .iter()
            .filter(|&&lmi| {
                let ln = macro_norms[lmi as usize].as_str();
                if !name_matches_metro(an, ln) || is_lga_council_name(&macros[lmi as usize].name) {
                    return false;
                }
                let l = &macros[lmi as usize];
                pe.contains(l.lat, l.lon) || pe.edge_dist_m(l.lat, l.lon, 0.005) <= 500.0
            })
            .max_by_key(|&&lmi| macros[lmi as usize].pop_q8)
        {
            out.insert(pe.macro_idx, lmi);
        }
    }
    out
}

pub(super) struct MacroPipIndex<'a> {
    macros: &'a [TxgAdmin],
    macro_norms: Vec<String>,
    min_lat: f64,
    min_lon: f64,
    lat_span: f64,
    lon_span: f64,
    polys: [Vec<PolyEntry>; 4],
    grid: [Vec<Vec<u32>>; 4],
    macro_to_poly: HashMap<u32, (usize, usize)>,
    point_locs: Vec<Vec<u32>>,
    county_to_loc: HashMap<u32, u32>,
    region_to_loc: HashMap<u32, u32>,
    macro_country: Vec<u32>,
    macro_region: Vec<u32>,
}

impl<'a> MacroPipIndex<'a> {
    pub(super) fn build(
        macros: &'a [TxgAdmin],
        min_lat: f64,
        max_lat: f64,
        min_lon: f64,
        max_lon: f64,
    ) -> Self {
        let lat_span = (max_lat - min_lat).max(1e-4);
        let lon_span = (max_lon - min_lon).max(1e-4);
        let macro_norms: Vec<String> = macros
            .iter()
            .map(|a| normalize_attribute(&a.name))
            .collect();
        let mut polys: [Vec<PolyEntry>; 4] = Default::default();
        let mut point_loc_indices: Vec<u32> = Vec::new();

        for (i, a) in macros.iter().enumerate() {
            let lyr = a.layer as usize;
            if lyr > 3 {
                continue;
            }
            if let Some(ref g) = a.geometry {
                if let Some(pe) = PolyEntry::from_geom(i as u32, g) {
                    polys[lyr].push(pe);
                    continue;
                }
            }
            if lyr == 3 {
                point_loc_indices.push(i as u32);
            }
        }

        let mut grid: [Vec<Vec<u32>>; 4] =
            std::array::from_fn(|_| vec![Vec::new(); PIP_GRID_DIM * PIP_GRID_DIM]);
        let mut macro_to_poly: HashMap<u32, (usize, usize)> = HashMap::new();
        for lyr in 0..4 {
            polys[lyr].sort_by(|a, b| a.area.total_cmp(&b.area));
            let pad = match lyr {
                0 => 0.006,
                1 => 0.004,
                _ => 0.002,
            };
            for (pi, pe) in polys[lyr].iter().enumerate() {
                macro_to_poly.insert(pe.macro_idx, (lyr, pi));
                let y0 = cell_coord(pe.min_lat - pad, min_lat, lat_span);
                let y1 = cell_coord(pe.max_lat + pad, min_lat, lat_span);
                let x0 = cell_coord(pe.min_lon - pad, min_lon, lon_span);
                let x1 = cell_coord(pe.max_lon + pad, min_lon, lon_span);
                for y in y0..=y1 {
                    let row = y * PIP_GRID_DIM;
                    for x in x0..=x1 {
                        grid[lyr][row + x].push(pi as u32);
                    }
                }
            }
        }

        let mut point_locs = vec![Vec::new(); PIP_GRID_DIM * PIP_GRID_DIM];
        for &mi in &point_loc_indices {
            let a = &macros[mi as usize];
            let pad_lat = if a.popularity() >= 0.90 {
                0.26
            } else if a.popularity() >= 0.85 {
                0.22
            } else {
                0.10
            };
            let pad_lon = pad_lat / a.lat.to_radians().cos().abs().max(0.2);
            let y0 = cell_coord(a.lat - pad_lat, min_lat, lat_span);
            let y1 = cell_coord(a.lat + pad_lat, min_lat, lat_span);
            let x0 = cell_coord(a.lon - pad_lon, min_lon, lon_span);
            let x1 = cell_coord(a.lon + pad_lon, min_lon, lon_span);
            for y in y0..=y1 {
                let row = y * PIP_GRID_DIM;
                for x in x0..=x1 {
                    point_locs[row + x].push(mi);
                }
            }
        }

        let all_loc_indices: Vec<u32> = macros
            .iter()
            .enumerate()
            .filter_map(|(i, a)| (a.layer == 3).then_some(i as u32))
            .collect();
        let county_to_loc =
            build_admin_to_loc_map(&polys[2], 0.80, macros, &macro_norms, &all_loc_indices);
        let region_to_loc =
            build_admin_to_loc_map(&polys[1], 1.50, macros, &macro_norms, &all_loc_indices);

        let mut idx = Self {
            macros,
            macro_norms,
            min_lat,
            min_lon,
            lat_span,
            lon_span,
            polys,
            grid,
            macro_to_poly,
            point_locs,
            county_to_loc,
            region_to_loc,
            macro_country: vec![NO_ADMIN; macros.len()],
            macro_region: vec![NO_ADMIN; macros.len()],
        };
        // Precompute enclosing country & region for every macro admin so coastal/island points
        // inside a region/county/locality always inherit their parent country & region even if
        // they fall outside a simplified country or state shoreline ring.
        for (i, a) in macros.iter().enumerate() {
            if !a.lat.is_finite() || !a.lon.is_finite() {
                continue;
            }
            if a.layer >= 1 {
                idx.macro_country[i] = idx.pick_layer_poly(0, a.lat, a.lon);
            }
        }
        // Resolve regions only after all country links are available. The
        // macro table is spatially ordered, so a region can follow its children.
        for (i, a) in macros.iter().enumerate() {
            if a.layer < 2 || !a.lat.is_finite() || !a.lon.is_finite() {
                continue;
            }
            idx.macro_region[i] = idx.pick_region(a.lat, a.lon, idx.macro_country[i]);
            if idx.macro_country[i] == NO_ADMIN {
                let r = idx.macro_region[i];
                if r != NO_ADMIN {
                    idx.macro_country[i] = idx.macro_country[r as usize];
                }
            }
        }
        idx
    }

    #[inline]
    pub(super) fn contains_macro(&self, macro_idx: u32, lat: f64, lon: f64) -> bool {
        self.macro_to_poly
            .get(&macro_idx)
            .is_some_and(|&(lyr, pi)| self.polys[lyr][pi].contains(lat, lon))
    }

    #[inline]
    fn grid_cell_idx(&self, lat: f64, lon: f64) -> usize {
        let y = cell_coord(lat, self.min_lat, self.lat_span);
        let x = cell_coord(lon, self.min_lon, self.lon_span);
        y * PIP_GRID_DIM + x
    }

    fn pick_layer_poly(&self, layer: usize, lat: f64, lon: f64) -> u32 {
        self.pick_poly(layer, lat, lon, NO_ADMIN)
    }

    fn pick_region(&self, lat: f64, lon: f64, country: u32) -> u32 {
        self.pick_poly(1, lat, lon, country)
    }

    fn pick_poly(&self, layer: usize, lat: f64, lon: f64, country: u32) -> u32 {
        let cell = self.grid_cell_idx(lat, lon);
        let cands = &self.grid[layer][cell];
        for &pi in cands {
            let pe = &self.polys[layer][pi as usize];
            if pe.contains(lat, lon) {
                return pe.macro_idx;
            }
        }
        let (max_sliver, pad_deg) = match layer {
            0 => (600.0, 0.006),
            1 => (400.0, 0.004),
            2 => (150.0, 0.002),
            _ => (PIP_BORDER_SLIVER_M, 0.002),
        };
        let lon_pad = pad_deg * 1.5;
        let mut best_sliver: Option<(f64, u32)> = None;
        for &pi in cands {
            let pe = &self.polys[layer][pi as usize];
            // A coastal tolerance must not extend a foreign region across a border.
            if country != NO_ADMIN && self.macro_country[pe.macro_idx as usize] != country {
                continue;
            }
            if (layer <= 1 || pe.total_verts <= 4_000)
                && lat >= pe.min_lat - pad_deg
                && lat <= pe.max_lat + pad_deg
                && lon >= pe.min_lon - lon_pad
                && lon <= pe.max_lon + lon_pad
            {
                let em = pe.edge_dist_m(lat, lon, pad_deg);
                if em <= max_sliver && best_sliver.is_none_or(|(pd, _)| em < pd) {
                    best_sliver = Some((em, pe.macro_idx));
                }
            }
        }
        best_sliver.map(|(_, idx)| idx).unwrap_or(NO_ADMIN)
    }

    /// Promote a polygon locality (`poly_loc`) to an enclosing metro polygon, matching
    /// county/region metro, or nearby point-only metropolis (for LGA council wrappers).
    fn promote_poly_locality(
        &self,
        poly_loc: u32,
        lat: f64,
        lon: f64,
        region: u32,
        county: u32,
    ) -> (u32, u32) {
        let poly_admin = &self.macros[poly_loc as usize];
        let poly_is_lga = is_lga_council_name(&poly_admin.name);
        let poly_pop = poly_admin.popularity();
        let cell = self.grid_cell_idx(lat, lon);

        // Enclosing larger `LAYER_LOCALITY` polygon (`London`, `New York`) over borough/LGA.
        let mut best_outer: Option<(f64, u32)> = None;
        for &pi in &self.grid[3][cell] {
            let pe = &self.polys[3][pi as usize];
            if pe.macro_idx == poly_loc || !pe.contains(lat, lon) {
                continue;
            }
            let outer = &self.macros[pe.macro_idx as usize];
            if is_lga_council_name(&outer.name) {
                continue;
            }
            let opop = outer.popularity();
            let promote = (poly_is_lga && opop >= 0.75) || (opop >= 0.85 && opop > poly_pop + 0.05);
            if promote && best_outer.is_none_or(|(bp, _)| opop > bp) {
                best_outer = Some((opop, pe.macro_idx));
            }
        }
        if let Some((_, outer_idx)) = best_outer {
            return (outer_idx, poly_loc);
        }

        for (admin_idx, map) in [(county, &self.county_to_loc), (region, &self.region_to_loc)] {
            if admin_idx != NO_ADMIN {
                if let Some(&metro) = map.get(&admin_idx) {
                    if metro != poly_loc {
                        let mpop = self.macros[metro as usize].popularity();
                        if poly_is_lga || (mpop >= 0.90 && mpop > poly_pop + 0.05) {
                            return (metro, poly_loc);
                        }
                    }
                }
            }
        }

        if poly_is_lga {
            let poly_stripped = strip_lga_wrapper(&self.macro_norms[poly_loc as usize]);
            let mut best_metro: Option<(bool, f64, f64, u32)> = None;
            for &mi in &self.point_locs[cell] {
                if mi == poly_loc {
                    continue;
                }
                let a = &self.macros[mi as usize];
                if is_lga_council_name(&a.name) {
                    continue;
                }
                let pt_norm = self.macro_norms[mi as usize].as_str();
                let name_eq = !poly_stripped.is_empty() && pt_norm == poly_stripped;
                let max_d = if name_eq || a.popularity() >= 0.92 {
                    24_000.0
                } else {
                    16_000.0
                };
                let d = haversine_meters(lat, lon, a.lat, a.lon);
                if d > max_d
                    || (!name_eq && (a.popularity() < 0.85 || a.popularity() < poly_pop))
                    || (!name_eq && region != NO_ADMIN && !self.contains_macro(region, a.lat, a.lon))
                {
                    continue;
                }
                let better = best_metro.is_none_or(|(beq, bpop, bd, _)| {
                    (name_eq && !beq)
                        || (name_eq == beq
                            && (a.popularity() > bpop + 0.02
                                || ((a.popularity() - bpop).abs() <= 0.02 && d < bd)))
                });
                if better {
                    best_metro = Some((name_eq, a.popularity(), d, mi));
                }
            }
            if let Some((_, _, _, metro)) = best_metro {
                return (metro, poly_loc);
            }
        }
        (poly_loc, NO_ADMIN)
    }

    fn resolve_point_only_locality(
        &self,
        lat: f64,
        lon: f64,
        county: u32,
    ) -> (u32, u32) {
        let cell = self.grid_cell_idx(lat, lon);
        let mut best_non_lga: Option<(f64, u32)> = None;
        let mut best_lga: Option<(f64, u32)> = None;
        let mut best_major_metro: Option<(f64, f64, u32)> = None;
        for &mi in &self.point_locs[cell] {
            let a = &self.macros[mi as usize];
            let d = haversine_meters(lat, lon, a.lat, a.lon);
            let max_pt_d = if a.popularity() >= 0.92 { 24_000.0 } else { 12_000.0 };
            if d > max_pt_d
                || (county != NO_ADMIN
                    && a.popularity() < 0.85
                    && !self.contains_macro(county, a.lat, a.lon))
            {
                continue;
            }
            let metric = d / (0.6 + a.popularity());
            if is_lga_council_name(&a.name) {
                if d <= 10_000.0 && best_lga.is_none_or(|(pm, _)| metric < pm) {
                    best_lga = Some((metric, mi));
                }
            } else {
                if d <= 10_000.0 && best_non_lga.is_none_or(|(pm, _)| metric < pm) {
                    best_non_lga = Some((metric, mi));
                }
                if a.popularity() >= 0.92
                    && best_major_metro.is_none_or(|(bp, bd, _)| {
                        a.popularity() > bp + 0.02
                            || ((a.popularity() - bp).abs() <= 0.02 && d < bd)
                    })
                {
                    best_major_metro = Some((a.popularity(), d, mi));
                }
            }
        }
        // Promote major point-only metropolises (`London`) over closer LGA wrappers (`Westminster`).
        if let Some((_, _, metro)) = best_major_metro {
            if let Some((_, lga)) = best_lga {
                return (metro, lga);
            }
            if let Some((_, loc)) = best_non_lga {
                if loc != metro
                    && self.macros[metro as usize].popularity()
                        > self.macros[loc as usize].popularity() + 0.08
                {
                    return (metro, loc);
                }
            }
            return (metro, NO_ADMIN);
        }
        if let Some((_, loc)) = best_non_lga {
            return (loc, best_lga.map(|(_, lga)| lga).unwrap_or(NO_ADMIN));
        }
        (best_lga.map(|(_, mi)| mi).unwrap_or(NO_ADMIN), NO_ADMIN)
    }

    /// Resolve `(locality, sublocality)` with pack-time LGA/metro hierarchy promotion.
    fn resolve_locality_and_sub(
        &self,
        lat: f64,
        lon: f64,
        region: u32,
        county: u32,
    ) -> (u32, u32) {
        let poly_loc = self.pick_layer_poly(3, lat, lon);
        if poly_loc != NO_ADMIN {
            return self.promote_poly_locality(poly_loc, lat, lon, region, county);
        }

        if county != NO_ADMIN {
            if let Some(&loc) = self.county_to_loc.get(&county) {
                let loc_pop = self.macros[loc as usize].popularity();
                if !self.macro_to_poly.contains_key(&loc) && loc_pop < 0.92 {
                    let cell = self.grid_cell_idx(lat, lon);
                    let mut best_mega: Option<(f64, f64, u32)> = None;
                    for &mi in &self.point_locs[cell] {
                        if mi == loc {
                            continue;
                        }
                        let a = &self.macros[mi as usize];
                        if is_lga_council_name(&a.name)
                            || a.popularity() < 0.96
                            || a.popularity() <= loc_pop + 0.08
                        {
                            continue;
                        }
                        let d = haversine_meters(lat, lon, a.lat, a.lon);
                        if d > 22_000.0
                            || (region != NO_ADMIN && !self.contains_macro(region, a.lat, a.lon))
                        {
                            continue;
                        }
                        if best_mega.is_none_or(|(bp, bd, _)| {
                            a.popularity() > bp || (a.popularity() == bp && d < bd)
                        }) {
                            best_mega = Some((a.popularity(), d, mi));
                        }
                    }
                    if let Some((_, _, metro)) = best_mega {
                        return (metro, loc);
                    }
                }
                return (loc, NO_ADMIN);
            }
        }
        if region != NO_ADMIN {
            if let Some(&loc) = self.region_to_loc.get(&region) {
                return (loc, NO_ADMIN);
            }
        }
        self.resolve_point_only_locality(lat, lon, county)
    }

    pub(super) fn resolve_parents(&self, lat: f64, lon: f64) -> [u32; 5] {
        if !lat.is_finite() || !lon.is_finite() {
            return [NO_ADMIN; 5];
        }
        let mut country = self.pick_layer_poly(0, lat, lon);
        let mut region = self.pick_region(lat, lon, country);
        let county = self.pick_layer_poly(2, lat, lon);
        let (locality, sublocality) = self.resolve_locality_and_sub(lat, lon, region, county);
        if region == NO_ADMIN {
            for sub in [county, locality] {
                if sub != NO_ADMIN {
                    let r = self.macro_region[sub as usize];
                    if r != NO_ADMIN && (country == NO_ADMIN || self.macro_country[r as usize] == country) {
                        region = r;
                        break;
                    }
                }
            }
        }
        if country == NO_ADMIN {
            for sub in [region, county, locality] {
                if sub != NO_ADMIN {
                    let c = self.macro_country[sub as usize];
                    if c != NO_ADMIN {
                        country = c;
                        break;
                    }
                }
            }
        }
        [country, region, county, locality, sublocality]
    }

    pub(super) fn resolve_locality(&self, lat: f64, lon: f64) -> u32 {
        if !lat.is_finite() || !lon.is_finite() {
            return NO_ADMIN;
        }
        let region = self.pick_region(lat, lon, self.pick_layer_poly(0, lat, lon));
        let county = self.pick_layer_poly(2, lat, lon);
        self.resolve_locality_and_sub(lat, lon, region, county).0
    }
}

#[inline]
fn cell_coord(val: f64, min_val: f64, span: f64) -> usize {
    let f = ((val - min_val) / span * (PIP_GRID_DIM as f64)).floor() as isize;
    f.clamp(0, (PIP_GRID_DIM - 1) as isize) as usize
}

fn linestring_dist_m(lat: f64, lon: f64, ls: &LineString<f64>) -> f64 {
    if ls.0.len() < 2 {
        return ls
            .0
            .first()
            .map(|c| haversine_meters(lat, lon, c.y, c.x))
            .unwrap_or(f64::INFINITY);
    }
    let cos_lat = lat.to_radians().cos().abs().max(0.2);
    let mut best = f64::INFINITY;
    for w in ls.0.windows(2) {
        let (a, b): (Coord<f64>, Coord<f64>) = (w[0], w[1]);
        let dx = (b.x - a.x) * cos_lat;
        let dy = b.y - a.y;
        let denom = dx * dx + dy * dy;
        let t = if denom > 1e-18 {
            (((lon - a.x) * cos_lat * dx + (lat - a.y) * dy) / denom).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let d = haversine_meters(lat, lon, a.y + t * (b.y - a.y), a.x + t * (b.x - a.x));
        if d < best {
            best = d;
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coastal_sliver_and_subadmin_inheritance_resolve_country_and_region() {
        let mk_box = |min_lat: f64, min_lon: f64, max_lat: f64, max_lon: f64| {
            Geometry::Polygon(Polygon::new(
                LineString::from(vec![
                    (min_lon, min_lat),
                    (max_lon, min_lat),
                    (max_lon, max_lat),
                    (min_lon, max_lat),
                    (min_lon, min_lat),
                ]),
                vec![],
            ))
        };
        // Simplified country + state polygon ending at lon=-73.950 (210m west of coastal point),
        // while the county polygon extends to lon=-73.944 and covers the coastal point.
        let macros = vec![
            TxgAdmin {
                s2_cell: 0,
                layer: 0,
                pop_q8: 250,
                lat: 40.75,
                lon: -73.98,
                name: "United States".into(),
                geometry: Some(mk_box(40.70, -74.02, 40.82, -73.950)),
            },
            TxgAdmin {
                s2_cell: 1,
                layer: 1,
                pop_q8: 240,
                lat: 40.75,
                lon: -73.98,
                name: "New York".into(),
                geometry: Some(mk_box(40.70, -74.02, 40.82, -73.950)),
            },
            TxgAdmin {
                s2_cell: 2,
                layer: 2,
                pop_q8: 220,
                lat: 40.76,
                lon: -73.97,
                name: "New York County".into(),
                geometry: Some(mk_box(40.70, -74.02, 40.82, -73.944)),
            },
        ];
        let idx = MacroPipIndex::build(&macros, 40.68, 40.84, -74.04, -73.92);
        // Coastal point ~210m east of the simplified country/state edge, inside New York County
        let p = idx.resolve_parents(40.779044, -73.947528);
        assert_eq!(p[0], 0, "coastal point should resolve country");
        assert_eq!(p[1], 1, "coastal point should resolve region");
        assert_eq!(p[2], 2, "coastal point should resolve county");
    }
}
