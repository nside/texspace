use serde::{Deserialize, Serialize};

use crate::gbdt_model::{
    CALIBRATION_CURVE, GBDT_RANK_WEIGHT, INIT_SCORE, LEARNING_RATE, MODEL_ENABLED, NODES,
    TREE_RANGES,
};

pub const NUM_RANK_FEATURES: usize = 20;

/// 20-dimensional ranking & confidence-calibration feature vector extracted per TEXSPACE candidate.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RankFeatures {
    pub coverage_ratio: f32,
    pub uncovered_tokens: f32,
    pub avg_text_score: f32,
    pub min_text_score: f32,
    pub exact_amr_ratio: f32,
    pub num_amrs: f32,
    pub specificity: f32,
    pub popularity: f32,
    pub compactness: f32,
    pub is_parcel: f32,
    pub is_exact_address: f32,
    pub is_interpolated: f32,
    pub is_building_snapped: f32,
    pub is_intersection: f32,
    pub is_rescued: f32,
    pub dir_concordance: f32,
    pub dropped_zip: f32,
    pub is_overture: f32,
    pub focus_bias: f32,
    pub has_unmapped_hn: f32,
}

impl RankFeatures {
    #[inline]
    pub fn to_array(&self) -> [f32; NUM_RANK_FEATURES] {
        [
            self.coverage_ratio,
            self.uncovered_tokens,
            self.avg_text_score,
            self.min_text_score,
            self.exact_amr_ratio,
            self.num_amrs,
            self.specificity,
            self.popularity,
            self.compactness,
            self.is_parcel,
            self.is_exact_address,
            self.is_interpolated,
            self.is_building_snapped,
            self.is_intersection,
            self.is_rescued,
            self.dir_concordance,
            self.dropped_zip,
            self.is_overture,
            self.focus_bias,
            self.has_unmapped_hn,
        ]
    }
}

/// Compact static decision-tree node for zero-allocation pure-Rust GBDT inference (~300 ns/candidate).
#[derive(Clone, Copy, Debug)]
pub struct GbdtNode {
    /// Feature index `0..NUM_RANK_FEATURES`, or `u8::MAX` for a leaf node.
    pub feature: u8,
    pub threshold: f32,
    pub left: u16,
    pub right: u16,
    pub value: f32,
}

/// Evaluate the compiled GBDT ensemble and return `(gbdt_logit, calibrated_confidence)`.
#[inline]
pub fn evaluate_gbdt(feats: &RankFeatures) -> (f64, f64) {
    if !MODEL_ENABLED || TREE_RANGES.is_empty() {
        return (0.0, 0.5);
    }
    let x = feats.to_array();
    let mut logit = INIT_SCORE;
    for &(start, _len) in TREE_RANGES {
        let mut idx = 0usize;
        loop {
            let node = NODES[start + idx];
            if node.feature == u8::MAX {
                logit += LEARNING_RATE * node.value;
                break;
            }
            let fval = x[node.feature as usize];
            idx = if fval <= node.threshold {
                node.left as usize
            } else {
                node.right as usize
            };
        }
    }
    let raw_prob = 1.0f32 / (1.0f32 + (-logit).exp());
    let cal_prob = interpolate_calibration(raw_prob);
    (logit as f64, ((cal_prob as f64) * 1000.0).round() / 1000.0)
}

/// Combine the domain-coherent heuristic TEXSPACE score with the compiled GBDT logit,
/// returning `(final_score, calibrated_confidence)`.
/// Confidence blends the Top-1 Platt-calibrated GBDT probability with the monotonic score
/// probability to remain tightly calibrated (`ECE <= 0.03`) under query-mix prior shifts.
#[inline]
pub fn score_and_calibrate(heuristic_score: f64, feats: &RankFeatures) -> (f64, f64) {
    let score_conf = (heuristic_score / 10.5).clamp(0.10, 0.99);
    if !MODEL_ENABLED || TREE_RANGES.is_empty() {
        return (heuristic_score, (score_conf * 1000.0).round() / 1000.0);
    }
    let (logit, cal_conf) = evaluate_gbdt(feats);
    let final_score = heuristic_score + (GBDT_RANK_WEIGHT as f64) * logit;
    let mut blended_conf = (0.45 * cal_conf + 0.55 * score_conf).clamp(0.05, 0.99);
    // Calibration guard: when a non-rooftop match ignores a large fraction of the query
    // (e.g. a 2-word person name matching only a 1-word village at 50% coverage), never emit
    // overconfident probabilities (>= 0.65).
    if feats.uncovered_tokens >= 1.0
        && feats.coverage_ratio < 0.68
        && feats.is_parcel < 0.5
        && feats.is_exact_address < 0.5
        && feats.is_intersection < 0.5
    {
        let cap = (0.20 + 0.55 * (feats.coverage_ratio as f64)).min(0.58);
        blended_conf = blended_conf.min(cap);
    } else if feats.is_interpolated >= 0.5
        && feats.uncovered_tokens >= 2.0
        && feats.coverage_ratio < 0.72
    {
        blended_conf = blended_conf.min(0.55);
    }
    (final_score, (blended_conf * 1000.0).round() / 1000.0)
}

#[inline]
fn interpolate_calibration(p: f32) -> f32 {
    if CALIBRATION_CURVE.is_empty() {
        return p.clamp(0.05, 0.99);
    }
    if p <= CALIBRATION_CURVE[0].0 {
        return CALIBRATION_CURVE[0].1;
    }
    let last = CALIBRATION_CURVE[CALIBRATION_CURVE.len() - 1];
    if p >= last.0 {
        return last.1;
    }
    for w in CALIBRATION_CURVE.windows(2) {
        let (x0, y0) = w[0];
        let (x1, y1) = w[1];
        if p <= x1 {
            let denom = (x1 - x0).max(1e-6);
            let t = ((p - x0) / denom).clamp(0.0, 1.0);
            return (y0 + t * (y1 - y0)).clamp(0.05, 0.99);
        }
    }
    last.1
}
