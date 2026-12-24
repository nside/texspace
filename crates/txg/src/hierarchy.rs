//! Admin IDs are unique only within a shard. A name (even within one shard)
//! is not an identity. Preserve conflicts rather than picking the first donor.
use std::collections::HashMap;

use crate::NO_ADMIN;

#[derive(Clone, Copy, Default)]
enum Evidence {
    #[default]
    Missing,
    Unique(u32),
    Conflict,
}

impl Evidence {
    fn merge(&mut self, incoming: Self) {
        use Evidence::*;
        *self = match (*self, incoming) {
            (Missing, v) | (v, Missing) => v,
            (Unique(a), Unique(b)) if a == b => Unique(a),
            _ => Conflict,
        };
    }
    fn add(&mut self, id: u32) {
        if id != NO_ADMIN {
            self.merge(Self::Unique(id));
        }
    }
}

#[derive(Default)]
pub(crate) struct ParentIndex(HashMap<u32, [Evidence; 2]>);

impl ParentIndex {
    pub(crate) fn new(rows: impl Iterator<Item = [u32; 5]>) -> Self {
        let mut out = Self::default();
        for row in rows {
            // A region can supply a country. Counties and localities supply both.
            for &id in &row[1..=3] {
                if id != NO_ADMIN {
                    let pair = out.0.entry(id).or_default();
                    pair[0].add(row[0]);
                    pair[1].add(row[1]);
                }
            }
        }
        out
    }

    pub(crate) fn repair(&self, row: &mut [u32; 5]) {
        if row[0] != NO_ADMIN && row[1] != NO_ADMIN {
            return;
        }
        let mut country = Evidence::Missing;
        let mut region = Evidence::Missing;
        country.add(row[0]);
        region.add(row[1]);
        for id in &row[1..=3] {
            if let Some(pair) = self.0.get(id) {
                country.merge(pair[0]);
                region.merge(pair[1]);
            }
        }
        if let Evidence::Unique(r) = region {
            // A proposed region may have country evidence on a different row.
            if let Some(pair) = self.0.get(&r) {
                country.merge(pair[0]);
            }
        }
        if matches!(country, Evidence::Conflict) {
            return;
        }
        if let Evidence::Unique(c) = country {
            row[0] = c;
        }
        if let Evidence::Unique(r) = region {
            row[1] = r;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NO_ADMIN as N;

    #[test]
    fn conflicting_parents_never_win_by_iteration_order() {
        let rows = [[0, 1, 2, 3, N], [4, 5, 6, 7, N], [4, N, 8, 3, N]];
        for mut target in [[4, N, 2, N, N], [N, N, 2, 7, N], [N, N, N, 3, N]] {
            let original = target;
            ParentIndex::new(rows.into_iter()).repair(&mut target);
            assert_eq!(target, original);
            ParentIndex::new(rows.into_iter().rev()).repair(&mut target);
            assert_eq!(target, original);
        }
    }
}
