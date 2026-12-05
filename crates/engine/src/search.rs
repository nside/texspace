use std::collections::HashSet;
use std::time::{Duration, Instant};

use texspace_index::AttributeRow;
use texspace_spatial::{Footprint, S2Footprint};
use texspace_text::Subsequence;

/// Approximate Match Record (Section 3 of Sengar et al., ACMGIS '07).
#[derive(Clone, Debug)]
pub struct Amr {
    pub subseq: Subsequence,
    pub attr: AttributeRow,
    pub text_score: f64,
    pub exact: bool,
}

impl Amr {
    /// Promise score guiding DFS exploration order: prefers exact multi-token,
    /// spatially selective (high-IDF) matches so `focus` collapses quickly.
    pub fn promise_score(&self) -> f64 {
        let len_bonus = 1.0 + 0.45 * ((self.subseq.len as f64) - 1.0);
        let exact_bonus = if self.exact { 1.15 } else { 1.0 };
        self.text_score.powi(2) * len_bonus * exact_bonus * (1.0 + self.attr.idf).sqrt()
    }
}

#[derive(Clone, Debug)]
pub struct SearchConfig {
    pub max_subseq_tokens: usize,
    pub fuzzy_k: usize,
    pub min_fuzzy_score: f64,
    pub max_states: usize,
    pub max_solutions: usize,
    /// Hard wall-clock budget for S2 DFS in microseconds (0 = unlimited).
    pub max_dfs_micros: u64,
    /// Maximum number of AMRs combined in a single DFS path (prevents pathological recursion).
    pub max_depth: usize,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            max_subseq_tokens: 5,
            fuzzy_k: 4,
            min_fuzzy_score: 0.78,
            max_states: 350,
            max_solutions: 40,
            max_dfs_micros: 15_000,
            max_depth: 12,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Interpretation {
    pub amr_indices: Vec<usize>,
    pub focus: S2Footprint,
    pub covered_mask: u64,
    pub score_hint: f64,
}

pub struct TexspaceOutput {
    pub interpretations: Vec<Interpretation>,
    pub states_explored: usize,
}

/// Core TEXSPACE heuristic-guided DFS (Figure 4 of Sengar et al., ACMGIS '07)
/// with canonical interpretation deduplication and galloping S2 pruning.
/// Executes 100% in memory with zero SQLite queries inside the search loop.
pub fn run_texspace(
    amrs: &[Amr],
    initial_focus: &S2Footprint,
    config: &SearchConfig,
) -> TexspaceOutput {
    // Filter AMRs incompatible with initial_focus and rank by decreasing promise.
    let mut ranked: Vec<usize> = (0..amrs.len())
        .filter(|&i| amrs[i].attr.footprint.overlaps(initial_focus))
        .collect();
    ranked.sort_unstable_by(|&a, &b| {
        amrs[b]
            .promise_score()
            .total_cmp(&amrs[a].promise_score())
            .then_with(|| amrs[b].subseq.len.cmp(&amrs[a].subseq.len))
    });

    // Cap initial AMR fanout to avoid pathological blowup on very long queries.
    ranked.truncate(64);

    let deadline = if config.max_dfs_micros > 0 {
        Some(Instant::now() + Duration::from_micros(config.max_dfs_micros))
    } else {
        None
    };

    let mut ctx = SearchCtx {
        amrs,
        config,
        deadline,
        timed_out: false,
        states_explored: 0,
        visited: HashSet::new(),
        solutions: Vec::new(),
    };

    let partial: Vec<usize> = Vec::new();
    dfs(&mut ctx, &ranked, initial_focus, &partial, 0u64);

    // Pre-sort candidate interpretations by coverage + text quality + selectivity.
    ctx.solutions
        .sort_unstable_by(|a, b| b.score_hint.total_cmp(&a.score_hint));

    TexspaceOutput {
        interpretations: ctx.solutions,
        states_explored: ctx.states_explored,
    }
}

struct SearchCtx<'a> {
    amrs: &'a [Amr],
    config: &'a SearchConfig,
    deadline: Option<Instant>,
    timed_out: bool,
    states_explored: usize,
    visited: HashSet<Vec<usize>>,
    solutions: Vec<Interpretation>,
}

fn dfs(
    ctx: &mut SearchCtx<'_>,
    unincorporated: &[usize],
    focus: &S2Footprint,
    partial: &[usize],
    covered_mask: u64,
) {
    for &amr_idx in unincorporated {
        if ctx.timed_out
            || ctx.states_explored >= ctx.config.max_states
            || ctx.solutions.len() >= ctx.config.max_solutions
        {
            return;
        }
        if (ctx.states_explored & 31) == 0 {
            if let Some(dl) = ctx.deadline {
                if Instant::now() >= dl {
                    ctx.timed_out = true;
                    return;
                }
            }
        }

        // Canonical sorted subset key prevents exploring `{A, B}` and `{B, A}` twice.
        let mut next_partial = partial.to_vec();
        next_partial.push(amr_idx);
        next_partial.sort_unstable();
        if !ctx.visited.insert(next_partial.clone()) {
            continue;
        }

        ctx.states_explored += 1;

        let amr = &ctx.amrs[amr_idx];
        let new_focus = focus.intersect(&amr.attr.footprint);
        if new_focus.is_empty() {
            continue;
        }

        let new_mask = covered_mask | amr.subseq.mask;

        let cur_attr_id = amr.attr.attr_id;
        // RemoveIncompatibleAMRs: drop any AMR that overlaps query tokens (1-cycle bitmask),
        // repeats the exact same geographic attribute ID (prevents web-scraped duplicates like
        // `"Dublin ... Dublin ... Dublin"` from double-counting coverage), OR whose footprint
        // does not overlap `new_focus` (galloping S2 overlap).
        let new_unincorporated: Vec<usize> = if next_partial.len() >= ctx.config.max_depth {
            Vec::new()
        } else {
            unincorporated
                .iter()
                .copied()
                .filter(|&other_idx| {
                    if other_idx == amr_idx {
                        return false;
                    }
                    let other = &ctx.amrs[other_idx];
                    if other.attr.attr_id == cur_attr_id || (other.subseq.mask & new_mask) != 0 {
                        return false;
                    }
                    other.attr.footprint.overlaps(&new_focus)
                })
                .collect()
        };

        if new_unincorporated.is_empty() {
            let covered_tokens = new_mask.count_ones() as f64;
            let text_sum: f64 = next_partial
                .iter()
                .map(|&i| ctx.amrs[i].text_score * (1.0 + 0.25 * ctx.amrs[i].attr.idf))
                .sum();
            let area_bonus = (1.0 / (new_focus.area_steradians().max(1e-10).sqrt())).ln().max(0.0) * 0.1;
            let score_hint = covered_tokens * 4.0 + text_sum + area_bonus;
            ctx.solutions.push(Interpretation {
                amr_indices: next_partial,
                focus: new_focus,
                covered_mask: new_mask,
                score_hint,
            });
        } else {
            dfs(ctx, &new_unincorporated, &new_focus, &next_partial, new_mask);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use texspace_index::AttributeRow;
    use texspace_spatial::{cover_point, cover_polygon};

    fn make_amr(id: u32, text: &str, mask: u64, fp: S2Footprint, idf: f64, score: f64) -> Amr {
        Amr {
            subseq: Subsequence {
                text: text.to_string(),
                mask,
                start: mask.trailing_zeros() as usize,
                len: mask.count_ones() as usize,
            },
            attr: AttributeRow {
                attr_id: id,
                norm: text.to_string(),
                idf,
                entity_count: 1,
                footprint: fp,
            },
            text_score: score,
            exact: score >= 0.999,
        }
    }

    #[test]
    fn conflicting_city_still_finds_spatially_coherent_interpretation() {
        // Simulate "4865 Mission St 94112 Oakland":
        // Mission St & 94112 overlap in SF; Oakland is across the bay and disjoint from 94112.
        let sf_94112 = cover_polygon(
            &[
                (37.705, -122.460),
                (37.705, -122.420),
                (37.735, -122.420),
                (37.735, -122.460),
            ],
            16,
        );
        let mission_st = cover_point(37.72047, -122.43765, 250.0, 8);
        let oakland = cover_polygon(
            &[
                (37.740, -122.300),
                (37.740, -122.150),
                (37.850, -122.150),
                (37.850, -122.300),
            ],
            16,
        );

        let amrs = vec![
            make_amr(1, "mission st", 0b00110, mission_st, 6.0, 1.0),
            make_amr(2, "94112", 0b01000, sf_94112, 8.0, 1.0),
            make_amr(3, "oakland", 0b10000, oakland, 7.0, 1.0),
        ];

        let out = run_texspace(&amrs, &S2Footprint::world(), &SearchConfig::default());
        assert!(!out.interpretations.is_empty());
        // Top interpretation should combine mission st + 94112 (2 AMRs, 3 tokens) and ignore Oakland
        let top = &out.interpretations[0];
        assert_eq!(top.amr_indices, vec![0, 1]);
        assert!(out.states_explored <= 10);
    }
}
