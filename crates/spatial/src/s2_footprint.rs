use std::collections::BTreeSet;

use s2rst::s2::{Cell, CellId, CellUnion, Face, LatLng, Level};

use crate::{cell_to_sqlite_i64, Footprint, SpatialError};

/// A normalized, sorted collection of S2 cell IDs representing a conservative
/// spatial over-approximation of an entity or attribute footprint.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct S2Footprint {
    cells: Vec<u64>,
}

impl S2Footprint {
    /// Full-sphere footprint covering all 6 S2 cube faces.
    pub fn world() -> Self {
        let cells = Face::ALL
            .into_iter()
            .map(|f| CellId::from_face(f).0)
            .collect();
        Self { cells }
    }

    /// Build a normalized footprint from arbitrary (unsorted/overlapping) S2 cell IDs.
    pub fn from_raw_cells(raw: Vec<u64>) -> Self {
        if raw.is_empty() {
            return Self::empty();
        }
        let ids: Vec<CellId> = raw
            .into_iter()
            .map(CellId)
            .filter(|c| c.is_valid())
            .collect();
        if ids.is_empty() {
            return Self::empty();
        }
        let union = CellUnion::from_cell_ids(ids);
        Self {
            cells: union.cell_ids().iter().map(|c| c.0).collect(),
        }
    }

    /// Build from a `s2rst::s2::CellUnion`.
    pub fn from_cell_union(union: &CellUnion) -> Self {
        Self {
            cells: union.cell_ids().iter().map(|c| c.0).collect(),
        }
    }

    /// Construct directly from an already-normalized sorted `Vec<u64>`.
    pub fn from_normalized(cells: Vec<u64>) -> Self {
        Self { cells }
    }

    #[inline]
    pub fn cells(&self) -> &[u64] {
        &self.cells
    }

    /// Union two footprints into a normalized `S2Footprint`.
    pub fn union(&self, other: &Self) -> Self {
        let mut combined = Vec::with_capacity(self.cells.len() + other.cells.len());
        combined.extend_from_slice(&self.cells);
        combined.extend_from_slice(&other.cells);
        Self::from_raw_cells(combined)
    }

    /// Union multiple footprints and optionally coarsen to at most `max_cells`.
    pub fn union_many(footprints: impl IntoIterator<Item = S2Footprint>, max_cells: Option<usize>) -> Self {
        let mut all = Vec::new();
        for fp in footprints {
            all.extend_from_slice(&fp.cells);
        }
        let mut result = Self::from_raw_cells(all);
        if let Some(limit) = max_cells {
            result.coarsen_to_max_cells(limit);
        }
        result
    }

    /// Conservatively coarsen cells upward until `self.cells.len() <= max_cells`.
    /// Because S2 nesting is strictly hierarchical, coarsening never introduces false negatives.
    pub fn coarsen_to_max_cells(&mut self, max_cells: usize) {
        if self.cells.len() <= max_cells || max_cells == 0 {
            return;
        }
        while self.cells.len() > max_cells {
            let max_level = self
                .cells
                .iter()
                .map(|&c| CellId(c).level().as_u8())
                .max()
                .unwrap_or(0);
            if max_level == 0 {
                break;
            }
            let target = Level::new(max_level - 1);
            let coarsened: Vec<CellId> = self
                .cells
                .iter()
                .map(|&raw| {
                    let cid = CellId(raw);
                    if cid.level().as_u8() == max_level {
                        cid.parent_at_level(target)
                    } else {
                        cid
                    }
                })
                .collect();
            let union = CellUnion::from_cell_ids(coarsened);
            self.cells = union.cell_ids().iter().map(|c| c.0).collect();
        }
    }

    /// Galloping (exponential-search) intersection of two normalized sorted S2 cell unions.
    /// When `self` is tiny (e.g. a narrowed `focus`) and `other` is huge (e.g. `"main st"`),
    /// runs in O(|small| * log(|large| / |small|)) rather than scanning all of `other`.
    pub fn galloping_intersect(&self, other: &Self) -> Self {
        if self.cells.is_empty() || other.cells.is_empty() {
            return Self::empty();
        }
        let (small, large) = if self.cells.len() <= other.cells.len() {
            (&self.cells, &other.cells)
        } else {
            (&other.cells, &self.cells)
        };

        // For small inputs of comparable size, direct two-pointer merge has lower constant overhead.
        if large.len() <= small.len().saturating_mul(4) + 16 {
            return self.linear_intersect(other);
        }

        let mut out = Vec::with_capacity(small.len());
        let mut j = 0usize;

        for &s_raw in small {
            let s = CellId(s_raw);
            let s_min = s.range_min().0;
            let s_max = s.range_max().0;

            // Gallop `j` forward to the first cell in `large` whose range_max >= s_min.
            j = gallop_first_ge_range_max(large, j, s_min);

            while j < large.len() {
                let l = CellId(large[j]);
                let l_min = l.range_min().0;
                if l_min > s_max {
                    break;
                }
                // Overlap exists: emit the finer (smaller) of the two cells.
                if s.contains(l) {
                    out.push(l.0);
                    j += 1;
                } else {
                    // l.contains(s) — s is fully contained in l, so l may also contain later cells in small;
                    // do not advance j past l!
                    out.push(s.0);
                    break;
                }
            }
        }

        // Inputs are normalized and disjoint, so emitted cells are already sorted and non-overlapping;
        // normalize once to merge any 4-sibling groups if formed.
        Self::from_raw_cells(out)
    }

    /// Linear O(|A| + |B|) two-pointer intersection (matches the paper's linear bintree join).
    pub fn linear_intersect(&self, other: &Self) -> Self {
        let a = &self.cells;
        let b = &other.cells;
        if a.is_empty() || b.is_empty() {
            return Self::empty();
        }
        let mut out = Vec::with_capacity(a.len().min(b.len()));
        let (mut i, mut j) = (0usize, 0usize);
        while i < a.len() && j < b.len() {
            let ca = CellId(a[i]);
            let cb = CellId(b[j]);
            let a_min = ca.range_min().0;
            let a_max = ca.range_max().0;
            let b_min = cb.range_min().0;
            let b_max = cb.range_max().0;

            if a_max < b_min {
                i += 1;
            } else if b_max < a_min {
                j += 1;
            } else if ca.contains(cb) {
                out.push(cb.0);
                j += 1;
            } else {
                out.push(ca.0);
                i += 1;
            }
        }
        Self::from_raw_cells(out)
    }

    /// Fast early-exit overlap check using galloping search when sizes are skewed.
    pub fn galloping_overlaps(&self, other: &Self) -> bool {
        if self.cells.is_empty() || other.cells.is_empty() {
            return false;
        }
        let (small, large) = if self.cells.len() <= other.cells.len() {
            (&self.cells, &other.cells)
        } else {
            (&other.cells, &self.cells)
        };

        if large.len() <= small.len().saturating_mul(4) + 16 {
            let (mut i, mut j) = (0usize, 0usize);
            while i < small.len() && j < large.len() {
                let ca = CellId(small[i]);
                let cb = CellId(large[j]);
                if ca.range_max().0 < cb.range_min().0 {
                    i += 1;
                } else if cb.range_max().0 < ca.range_min().0 {
                    j += 1;
                } else {
                    return true;
                }
            }
            return false;
        }

        let mut j = 0usize;
        for &s_raw in small {
            let s = CellId(s_raw);
            let s_min = s.range_min().0;
            let s_max = s.range_max().0;
            j = gallop_first_ge_range_max(large, j, s_min);
            if j < large.len() && CellId(large[j]).range_min().0 <= s_max {
                return true;
            }
        }
        false
    }

    /// Produce SQLite `attr_entity_cells` lookup parameters for this focus footprint:
    ///   1. Signed-flipped `[range_min, range_max]` intervals (matches cells at or finer than focus).
    ///   2. Deduplicated signed-flipped strict ancestor IDs (matches coarser enclosing polygons).
    pub fn sqlite_query_terms(&self) -> (Vec<(i64, i64)>, Vec<i64>) {
        let mut ranges = Vec::with_capacity(self.cells.len());
        let mut ancestors = BTreeSet::new();

        for &raw in &self.cells {
            let cid = CellId(raw);
            let lo = cell_to_sqlite_i64(cid.range_min().0);
            let hi = cell_to_sqlite_i64(cid.range_max().0);
            ranges.push((lo, hi));

            let lvl = cid.level().as_u8();
            for p_lvl in 0..lvl {
                let parent = cid.parent_at_level(Level::new(p_lvl));
                ancestors.insert(cell_to_sqlite_i64(parent.0));
            }
        }

        (ranges, ancestors.into_iter().collect())
    }

    /// Approximate geographic center `(lat_deg, lon_deg)` of the footprint (area-weighted centroid).
    pub fn approx_center(&self) -> Option<(f64, f64)> {
        if self.cells.is_empty() {
            return None;
        }
        let (mut sx, mut sy, mut sz) = (0.0f64, 0.0f64, 0.0f64);
        for &raw in &self.cells {
            let cid = CellId(raw);
            let cell = Cell::from_cell_id(cid);
            let area = cell.exact_area().max(1e-12);
            let p = cid.to_point();
            sx += p.0.x * area;
            sy += p.0.y * area;
            sz += p.0.z * area;
        }
        let norm = (sx * sx + sy * sy + sz * sz).sqrt();
        if norm == 0.0 {
            let ll = LatLng::from_point(CellId(self.cells[0]).to_point());
            return Some((ll.lat.degrees(), ll.lng.degrees()));
        }
        let p = s2rst::s2::Point::from_coords(sx / norm, sy / norm, sz / norm);
        let ll = LatLng::from_point(p);
        Some((ll.lat.degrees(), ll.lng.degrees()))
    }
}

impl Footprint for S2Footprint {
    fn empty() -> Self {
        Self { cells: Vec::new() }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    #[inline]
    fn cell_count(&self) -> usize {
        self.cells.len()
    }

    fn intersect(&self, other: &Self) -> Self {
        self.galloping_intersect(other)
    }

    fn overlaps(&self, other: &Self) -> bool {
        self.galloping_overlaps(other)
    }

    fn area_steradians(&self) -> f64 {
        self.cells
            .iter()
            .map(|&raw| Cell::from_cell_id(CellId(raw)).approx_area())
            .sum()
    }

    fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.cells.len() * 8);
        for &c in &self.cells {
            out.extend_from_slice(&c.to_le_bytes());
        }
        out
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self, SpatialError> {
        if bytes.len() % 8 != 0 {
            return Err(SpatialError::InvalidByteLength(bytes.len()));
        }
        let mut cells = Vec::with_capacity(bytes.len() / 8);
        for chunk in bytes.chunks_exact(8) {
            cells.push(u64::from_le_bytes(chunk.try_into().unwrap()));
        }
        Ok(Self { cells })
    }
}

/// Exponential (galloping) search for the smallest index `idx >= start` in `arr`
/// such that `CellId(arr[idx]).range_max().0 >= target`.
#[inline]
fn gallop_first_ge_range_max(arr: &[u64], start: usize, target: u64) -> usize {
    let n = arr.len();
    if start >= n || CellId(arr[start]).range_max().0 >= target {
        return start;
    }
    let mut step = 1usize;
    let mut lo = start;
    let mut hi = (start + step).min(n);
    while hi < n && CellId(arr[hi]).range_max().0 < target {
        lo = hi;
        step <<= 1;
        hi = (start + step).min(n);
    }
    // Binary search in (lo, hi]
    let slice = &arr[lo..hi];
    lo + slice.partition_point(|&raw| CellId(raw).range_max().0 < target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cover::{cover_linestring, cover_point, cover_polygon};
    use crate::{cell_to_sqlite_i64, sqlite_i64_to_cell};

    #[test]
    fn sqlite_sign_flip_preserves_unsigned_order_all_faces() {
        let mut raw: Vec<u64> = Face::ALL
            .into_iter()
            .flat_map(|f| {
                let c = CellId::from_face(f);
                [c.range_min().0, c.0, c.range_max().0]
            })
            .collect();
        raw.sort_unstable();
        raw.dedup();

        let flipped: Vec<i64> = raw.iter().map(|&c| cell_to_sqlite_i64(c)).collect();
        for w in flipped.windows(2) {
            assert!(w[0] < w[1], "order violated: {} >= {}", w[0], w[1]);
        }
        for (&r, &f) in raw.iter().zip(flipped.iter()) {
            assert_eq!(sqlite_i64_to_cell(f), r);
        }
    }

    #[test]
    fn point_near_polyline_overlaps_across_boundaries() {
        // Market St segment in San Francisco
        let street = cover_linestring(
            &[
                (37.7600, -122.4440),
                (37.7627, -122.4351),
                (37.7680, -122.4280),
            ],
            16,
        );
        // POI ~60m off Market St
        let poi = cover_point(37.7622, -122.4353, 150.0, 8);
        assert!(street.overlaps(&poi));
        assert!(poi.overlaps(&street));
        let inter = street.intersect(&poi);
        assert!(!inter.is_empty());
        assert_eq!(inter, street.linear_intersect(&poi));
    }

    #[test]
    fn galloping_matches_linear_on_skewed_footprints() {
        // Large union of many points across California + Hawaii ("Main St" simulation)
        let mut pts = Vec::new();
        for i in 0..80 {
            let lat = 33.0 + (i as f64) * 0.1;
            let lon = -122.4 + ((i % 7) as f64) * 0.4;
            pts.push(cover_point(lat, lon, 200.0, 4));
        }
        pts.push(cover_point(21.3069, -157.8583, 200.0, 4)); // Honolulu
        let large = S2Footprint::union_many(pts, None);

        // Small polygon around Honolulu
        let honolulu = cover_polygon(
            &[
                (21.25, -157.95),
                (21.25, -157.75),
                (21.40, -157.75),
                (21.40, -157.95),
            ],
            16,
        );

        let g = honolulu.galloping_intersect(&large);
        let l = honolulu.linear_intersect(&large);
        assert!(!g.is_empty());
        assert_eq!(g, l);
        assert!(honolulu.galloping_overlaps(&large));
    }

    #[test]
    fn coarsening_preserves_containment() {
        let poly = cover_polygon(
            &[
                (37.70, -122.52),
                (37.70, -122.35),
                (37.82, -122.35),
                (37.82, -122.52),
            ],
            64,
        );
        let mut coarse = poly.clone();
        coarse.coarsen_to_max_cells(8);
        assert!(coarse.cell_count() <= 8);
        // Every cell of original must overlap the coarsened version
        assert_eq!(poly.intersect(&coarse), poly);
    }

    #[test]
    fn bytes_roundtrip() {
        let fp = cover_point(21.4057, -157.7894, 1500.0, 12);
        let bytes = fp.to_bytes();
        let decoded = S2Footprint::from_bytes(&bytes).unwrap();
        assert_eq!(fp, decoded);
    }
}
