//! Calibration, accuracy, Cohen's kappa, Brier, ECE, and cross-family `Agreement Gate`
//! metrics for `2brain garden bench-judges`.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::{Value, json};

use super::providers::ResolvedProvider;

#[derive(Clone, Serialize)]
pub(super) struct TaskStats {
    pub(super) decided: usize,
    pub(super) uncertain: usize,
    pub(super) abstention_rate: f64,
    pub(super) errors: usize,
    pub(super) accuracy: Option<f64>,
    pub(super) yes_precision: Option<f64>,
    pub(super) yes_recall: Option<f64>,
    pub(super) f1: Option<f64>,
    pub(super) cohens_kappa: Option<f64>,
    pub(super) brier_score: Option<f64>,
    pub(super) ece_overall: Option<f64>,
    pub(super) ece_mid_band_055_085: Option<f64>,
}

#[derive(Serialize)]
pub(super) struct JudgeBenchReport {
    pub(super) spec: String,
    pub(super) model: String,
    pub(super) kind: String,
    pub(super) notes: usize,
    pub(super) errors: usize,
    pub(super) sample_errors: Vec<String>,
    pub(super) total_input_tokens: u64,
    pub(super) estimated_cost_usd: f64,
    pub(super) latency_ms_p50: f64,
    pub(super) latency_ms_p95: f64,
    pub(super) tasks: BTreeMap<String, TaskStats>,
    pub(super) media_smoke: Option<Value>,
}

#[derive(Clone)]
pub(super) struct NoteEvalSample {
    pub(super) path: String,
    pub(super) gold_stale: bool,
    pub(super) gold_type: String,
    pub(super) gold_dup: bool,
    pub(super) stale_prob: Option<f64>,
    pub(super) type_choice: Option<String>,
    pub(super) dup_prob: Option<f64>,
    pub(super) latency_ms: f64,
    pub(super) input_tokens: u64,
    pub(super) failed: bool,
    pub(super) error_msg: Option<String>,
}

#[derive(Copy, Clone)]
struct ThresholdCut(f64);

#[derive(Copy, Clone)]
struct ProbGate {
    prob: f64,
    threshold: ThresholdCut,
}

impl ProbGate {
    fn is_gray_zone(self) -> bool {
        self.prob > (1.0 - self.threshold.0) && self.prob < self.threshold.0
    }

    fn is_decided(self) -> bool {
        self.prob >= self.threshold.0 || self.prob <= 1.0 - self.threshold.0
    }
}

pub(super) fn summarize_judge(
    spec: &str,
    provider: &ResolvedProvider,
    samples: &[NoteEvalSample],
    (threshold, media_smoke): (f64, Option<Value>),
) -> JudgeBenchReport {
    let cut = ThresholdCut(threshold);
    let total_input_tokens: u64 = samples.iter().map(|s| s.input_tokens).sum();
    let errors = samples.iter().filter(|s| s.failed).count();
    let sample_errors = collect_distinct_errors(samples);
    let mut lats: Vec<f64> = samples.iter().map(|s| s.latency_ms).collect();
    lats.sort_by(f64::total_cmp);
    let tasks = BTreeMap::from([
        (
            "stale_description".to_owned(),
            score_binary_task(
                samples
                    .iter()
                    .map(|s| (s.stale_prob, s.gold_stale, s.failed)),
                cut,
            ),
        ),
        (
            "duplicate".to_owned(),
            score_binary_task(
                samples.iter().map(|s| (s.dup_prob, s.gold_dup, s.failed)),
                cut,
            ),
        ),
        ("type".to_owned(), score_type_task(samples)),
    ]);
    JudgeBenchReport {
        spec: spec.to_owned(),
        model: provider.model.clone(),
        kind: provider.kind.clone(),
        notes: samples.len(),
        errors,
        sample_errors,
        total_input_tokens,
        estimated_cost_usd: provider.estimate_cost_usd(total_input_tokens, 0),
        latency_ms_p50: percentile(&lats, ThresholdCut(0.50)),
        latency_ms_p95: percentile(&lats, ThresholdCut(0.95)),
        tasks,
        media_smoke,
    }
}

fn collect_distinct_errors(samples: &[NoteEvalSample]) -> Vec<String> {
    let mut out = Vec::new();
    for msg in samples.iter().filter_map(|s| s.error_msg.as_deref()) {
        if !out.iter().any(|existing| existing == msg) {
            out.push(msg.to_owned());
            if out.len() >= 3 {
                break;
            }
        }
    }
    out
}

fn percentile(sorted: &[f64], p: ThresholdCut) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let p_clamped = if p.0.is_finite() {
        p.0.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let raw = ((sorted.len() - 1) as f64 * p_clamped).round();
    #[expect(
        clippy::cast_sign_loss,
        clippy::cast_possible_truncation,
        reason = "raw is finite, rounded, and clamped into 0.0..=(sorted.len() - 1)"
    )]
    let idx = raw as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[derive(Default)]
struct BinaryCounts {
    total: usize,
    errors: usize,
    uncertain: usize,
    tp: usize,
    fp: usize,
    tn: usize,
    fn_: usize,
    brier_sum: f64,
    pairs: Vec<(f64, f64)>,
    mid_pairs: Vec<(f64, f64)>,
}

struct BinarySample {
    prob_opt: Option<f64>,
    gold: bool,
    failed: bool,
    threshold: ThresholdCut,
}

fn is_mid_calibration_band(gate: ThresholdCut) -> bool {
    (0.55..=0.85).contains(&gate.0) || (0.15..=0.45).contains(&gate.0)
}

impl BinaryCounts {
    fn record(&mut self, sample: BinarySample) {
        self.total += 1;
        let Some(raw_p) = sample.prob_opt.filter(|_| !sample.failed) else {
            self.errors += 1;
            return;
        };
        let p = raw_p.clamp(0.0, 1.0);
        let y = if sample.gold { 1.0 } else { 0.0 };
        self.brier_sum += (p - y) * (p - y);
        self.pairs.push((p, y));
        if is_mid_calibration_band(ThresholdCut(p)) {
            self.mid_pairs.push((p, y));
        }
        self.record_thresholded(ThresholdCut(p), &sample);
    }

    fn record_thresholded(&mut self, p: ThresholdCut, sample: &BinarySample) {
        let hi = p.0 >= sample.threshold.0;
        let lo = p.0 <= 1.0 - sample.threshold.0;
        match (hi, lo, sample.gold) {
            (true, _, true) => self.tp += 1,
            (true, _, false) => self.fp += 1,
            (false, true, true) => self.fn_ += 1,
            (false, true, false) => self.tn += 1,
            _ => self.uncertain += 1,
        }
    }

    fn kappa(&self) -> Option<f64> {
        let decided = self.tp + self.fp + self.tn + self.fn_;
        if decided == 0 {
            return None;
        }
        let d = decided as f64;
        let p_o = (self.tp + self.tn) as f64 / d;
        let pred_yes = (self.tp + self.fp) as f64 / d;
        let gold_yes = (self.tp + self.fn_) as f64 / d;
        let pred_no = (self.tn + self.fn_) as f64 / d;
        let gold_no = (self.tn + self.fp) as f64 / d;
        let p_e = pred_yes * gold_yes + pred_no * gold_no;
        Some(if (1.0 - p_e).abs() < 1e-12 {
            1.0
        } else {
            (p_o - p_e) / (1.0 - p_e)
        })
    }
}

#[derive(Copy, Clone)]
struct CalibrationBins(usize);

fn score_binary_task(
    items: impl Iterator<Item = (Option<f64>, bool, bool)>,
    threshold: ThresholdCut,
) -> TaskStats {
    let mut c = BinaryCounts::default();
    for (prob_opt, gold, failed) in items {
        c.record(BinarySample {
            prob_opt,
            gold,
            failed,
            threshold,
        });
    }
    let decided = c.tp + c.fp + c.tn + c.fn_;
    let prec = (c.tp + c.fp > 0).then(|| c.tp as f64 / (c.tp + c.fp) as f64);
    let rec = (c.tp + c.fn_ > 0).then(|| c.tp as f64 / (c.tp + c.fn_) as f64);
    let f1 = match (prec, rec) {
        (Some(p), Some(r)) if p + r > 0.0 => Some(2.0 * p * r / (p + r)),
        _ => None,
    };
    TaskStats {
        decided,
        uncertain: c.uncertain,
        abstention_rate: if c.total == 0 {
            0.0
        } else {
            c.uncertain as f64 / c.total as f64
        },
        errors: c.errors,
        accuracy: (decided > 0).then(|| (c.tp + c.tn) as f64 / decided as f64),
        yes_precision: prec,
        yes_recall: rec,
        f1,
        cohens_kappa: c.kappa(),
        brier_score: (!c.pairs.is_empty()).then(|| c.brier_sum / c.pairs.len() as f64),
        ece_overall: compute_ece(&c.pairs, CalibrationBins(10)),
        ece_mid_band_055_085: compute_ece(&c.mid_pairs, CalibrationBins(5)),
    }
}

fn compute_ece(pairs: &[(f64, f64)], bins: CalibrationBins) -> Option<f64> {
    if pairs.is_empty() || bins.0 == 0 {
        return None;
    }
    let mut counts = vec![0usize; bins.0];
    let mut sum_p = vec![0.0f64; bins.0];
    let mut sum_y = vec![0.0f64; bins.0];
    for &(p, y) in pairs {
        let p_clamped = if p.is_finite() {
            p.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let scaled = (p_clamped * bins.0 as f64).floor();
        #[expect(
            clippy::cast_sign_loss,
            clippy::cast_possible_truncation,
            reason = "p_clamped is finite in [0.0, 1.0] and bins.0 > 0 so scaled is in 0..=bins.0"
        )]
        let idx = (scaled as usize).min(bins.0 - 1);
        counts[idx] += 1;
        sum_p[idx] += p;
        sum_y[idx] += y;
    }
    let total = pairs.len() as f64;
    let ece: f64 = (0..bins.0)
        .filter(|&i| counts[i] > 0)
        .map(|i| {
            let n = counts[i] as f64;
            (n / total) * ((sum_y[i] / n) - (sum_p[i] / n)).abs()
        })
        .sum();
    Some(ece)
}

struct MulticlassTotals<'a> {
    decided: usize,
    correct: usize,
    pred_counts: &'a BTreeMap<String, usize>,
    gold_counts: &'a BTreeMap<String, usize>,
}

fn score_type_task(samples: &[NoteEvalSample]) -> TaskStats {
    let mut decided = 0usize;
    let mut correct = 0usize;
    let mut errors = 0usize;
    let mut pred_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut gold_counts: BTreeMap<String, usize> = BTreeMap::new();
    for s in samples {
        let Some(pred) = s.type_choice.as_ref().filter(|_| !s.failed) else {
            errors += 1;
            continue;
        };
        decided += 1;
        if pred == &s.gold_type {
            correct += 1;
        }
        *pred_counts.entry(pred.clone()).or_insert(0) += 1;
        *gold_counts.entry(s.gold_type.clone()).or_insert(0) += 1;
    }
    let acc = (decided > 0).then(|| correct as f64 / decided as f64);
    let totals = MulticlassTotals {
        decided,
        correct,
        pred_counts: &pred_counts,
        gold_counts: &gold_counts,
    };
    let kappa = (decided > 0).then(|| multiclass_kappa(&totals));
    TaskStats {
        decided,
        uncertain: 0,
        abstention_rate: 0.0,
        errors,
        accuracy: acc,
        yes_precision: None,
        yes_recall: None,
        f1: None,
        cohens_kappa: kappa,
        brier_score: None,
        ece_overall: None,
        ece_mid_band_055_085: None,
    }
}

fn multiclass_kappa(t: &MulticlassTotals<'_>) -> f64 {
    let d = t.decided as f64;
    let labels: BTreeSet<&String> = t.pred_counts.keys().chain(t.gold_counts.keys()).collect();
    let p_e: f64 = labels
        .into_iter()
        .map(|l| {
            (t.pred_counts.get(l).copied().unwrap_or(0) as f64 / d)
                * (t.gold_counts.get(l).copied().unwrap_or(0) as f64 / d)
        })
        .sum();
    let p_o = t.correct as f64 / d;
    if (1.0 - p_e).abs() < 1e-12 {
        1.0
    } else {
        (p_o - p_e) / (1.0 - p_e)
    }
}

#[derive(Default)]
struct AgreementCounts {
    resolved_dup_gray: usize,
    sum_dup_correct: usize,
    sum_dup_decided: usize,
}

fn tally_agreement_pair(
    s1: &NoteEvalSample,
    sec_by_path: &BTreeMap<&str, &NoteEvalSample>,
    threshold: ThresholdCut,
    counts: &mut AgreementCounts,
) {
    let Some(p1) = s1.dup_prob else { return };
    let Some(p2) = sec_by_path.get(s1.path.as_str()).and_then(|s2| s2.dup_prob) else {
        return;
    };
    let avg_gate = ProbGate {
        prob: 0.5 * (p1 + p2),
        threshold,
    };
    if !avg_gate.is_decided() {
        return;
    }
    let primary_gate = ProbGate {
        prob: p1,
        threshold,
    };
    if primary_gate.is_gray_zone() {
        counts.resolved_dup_gray += 1;
    }
    counts.sum_dup_decided += 1;
    if (avg_gate.prob >= threshold.0) == s1.gold_dup {
        counts.sum_dup_correct += 1;
    }
}

pub(super) fn compute_agreement_gate(
    per_judge: &[(String, Vec<NoteEvalSample>)],
    threshold: f64,
) -> Value {
    if per_judge.len() < 2 {
        return json!({ "enabled": false, "reason": "need >= 2 judges" });
    }
    let (primary_spec, primary) = &per_judge[0];
    let (secondary_spec, secondary) = &per_judge[1];
    let sec_by_path: BTreeMap<&str, &NoteEvalSample> =
        secondary.iter().map(|s| (s.path.as_str(), s)).collect();
    let mut counts = AgreementCounts::default();
    let cut = ThresholdCut(threshold);
    for s1 in primary {
        tally_agreement_pair(s1, &sec_by_path, cut, &mut counts);
    }
    let decided = counts.sum_dup_decided;
    json!({
        "enabled": true,
        "primary": primary_spec,
        "secondary": secondary_spec,
        "duplicate_gray_zone_resolved": counts.resolved_dup_gray,
        "duplicate_sum_decided": decided,
        "duplicate_sum_accuracy": (decided > 0).then(|| counts.sum_dup_correct as f64 / decided as f64),
    })
}
