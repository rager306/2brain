//! Pure-domain predicate evaluation, decision calibration, and stage-transition helpers
//! extracted from [`crate::fsm`] to keep module cohesion high.

use std::collections::BTreeMap;

use crate::dlp::DlpRoute;
use crate::fsm::{SCORE_EPSILON, StepResult};
use crate::policy::{FsmPolicy, FsmThresholds};

use super::{
    DecisionQuestion, DecisionQuestionKind, FinishKind, FsmError, GardenerEffect, GardenerState,
    JudgeVerdict, PredicateExpr, Progress, StageRole, StageSpec, Target, Usage,
    normalize_expected_score,
};

#[derive(Copy, Clone)]
pub(super) enum Outcome {
    Pass,
    Fail,
    Skip,
}

pub(super) struct DecisionAnswerMaps<'a> {
    pub(super) answers: &'a BTreeMap<String, f64>,
    pub(super) confidences: &'a BTreeMap<String, f64>,
    pub(super) choices: &'a BTreeMap<String, String>,
}

fn map_gte(map: &BTreeMap<String, f64>, key: &str, min: f64) -> bool {
    map.get(key).is_some_and(|v| v.is_finite() && *v >= min)
}

fn map_lte(map: &BTreeMap<String, f64>, key: &str, max: f64) -> bool {
    map.get(key).is_some_and(|v| v.is_finite() && *v <= max)
}

impl PredicateExpr {
    /// Evaluate against a verdict. Missing keys and non-finite numbers fail closed.
    #[must_use]
    pub fn eval(&self, verdict: &JudgeVerdict) -> bool {
        match self {
            Self::AllPredicatesGte(min) => {
                !verdict.predicates.is_empty()
                    && verdict
                        .predicates
                        .values()
                        .all(|value| value.is_finite() && *value >= *min)
            }
            Self::PredicateGte { key, min } => map_gte(&verdict.predicates, key, *min),
            Self::PredicateLte { key, max } => map_lte(&verdict.predicates, key, *max),
            Self::ScoreGte { key, min } => map_gte(&verdict.scores, key, *min),
            Self::ScoreLte { key, max } => map_lte(&verdict.scores, key, *max),
            Self::ConfidenceGte { key, min } => map_gte(&verdict.confidences, key, *min),
            Self::ChoiceIn { key, allowed } => verdict
                .choices
                .get(key)
                .is_some_and(|choice| allowed.iter().any(|a| a == choice)),
            Self::LocalValid => verdict.local_valid,
            Self::And(items) => !items.is_empty() && items.iter().all(|e| e.eval(verdict)),
            Self::Or(items) => items.iter().any(|e| e.eval(verdict)),
        }
    }
}

pub(super) fn hold(reasons: Vec<String>) -> (GardenerState, Vec<GardenerEffect>) {
    (
        GardenerState::Hold { reasons },
        vec![GardenerEffect::Finished(FinishKind::Hold)],
    )
}

pub(super) fn spend(progress: &mut Progress, usage: Usage) {
    progress.spent.tokens = progress.spent.tokens.saturating_add(usage.tokens);
    // A NaN/negative cost must never lower the running total.
    if usage.cost_usd.is_finite() && usage.cost_usd > 0.0 {
        progress.spent.cost_usd += usage.cost_usd;
    } else if !usage.cost_usd.is_finite() {
        progress.spent.cost_usd = f64::INFINITY;
    }
}

pub(super) fn over_budget(progress: &Progress, policy: &FsmPolicy) -> Option<Vec<String>> {
    let mut reasons = Vec::new();
    if progress.spent.tokens > policy.budget.max_tokens_per_note {
        reasons.push("token_budget_exceeded".to_owned());
    }
    if progress.spent.cost_usd > policy.budget.max_cost_usd {
        reasons.push("cost_budget_exceeded".to_owned());
    }
    (!reasons.is_empty()).then_some(reasons)
}

pub(super) fn request_generation(
    stage: String,
    mut progress: Progress,
) -> (GardenerState, Vec<GardenerEffect>) {
    progress.attempts += 1;
    let effect = GardenerEffect::RequestGeneration {
        stage: stage.clone(),
        route: progress.route,
        attempt: progress.attempts,
    };
    (
        GardenerState::AwaitingGeneration { stage, progress },
        vec![effect],
    )
}

pub(super) fn enter_stage(
    policy: &FsmPolicy,
    stage_id: &str,
    mut progress: Progress,
) -> StepResult {
    let spec = policy.stage(stage_id)?;
    progress.attempts = 0;
    if !spec.decision_questions.is_empty() {
        let effect = GardenerEffect::RequestDecision {
            stage: spec.id.clone(),
            route: progress.route,
            questions: spec.decision_questions.clone(),
        };
        return Ok((
            GardenerState::AwaitingDecision {
                stage: spec.id.clone(),
                progress,
            },
            vec![effect],
        ));
    }
    match spec.role {
        StageRole::Generate => Ok(request_generation(spec.id.clone(), progress)),
        StageRole::Gate => follow(policy, &spec.id, Outcome::Pass, progress),
    }
}

pub(super) fn follow(
    policy: &FsmPolicy,
    stage_id: &str,
    outcome: Outcome,
    progress: Progress,
) -> StepResult {
    let transition = policy.transition(stage_id);
    let (target, hold_reason) = match outcome {
        Outcome::Pass => (&transition.on_pass, "stage_passed_to_hold"),
        Outcome::Fail => (&transition.on_fail, "judge_rejected"),
        Outcome::Skip => (&transition.on_skip, "stage_skipped_to_hold"),
    };
    match target {
        Target::Stage(next) => enter_stage(policy, next, progress),
        Target::Ready => Ok((
            GardenerState::ReadyForApply { progress },
            vec![GardenerEffect::Finished(FinishKind::ReadyForApply)],
        )),
        Target::Hold => Ok(hold(vec![format!("{hold_reason}:{stage_id}")])),
        Target::Skip => Ok((
            GardenerState::Skipped,
            vec![GardenerEffect::Finished(FinishKind::Skipped)],
        )),
    }
}

pub(super) fn classify_dlp_route(route: DlpRoute) -> StepResult {
    match route {
        DlpRoute::HardBlocked => Ok((
            GardenerState::HardBlocked,
            vec![GardenerEffect::Finished(FinishKind::HardBlocked)],
        )),
        DlpRoute::LocalOnly | DlpRoute::CloudEligible => {
            Ok((GardenerState::DlpClassified { route }, Vec::new()))
        }
    }
}

pub(super) fn on_decision(
    policy: &FsmPolicy,
    stage_id: &str,
    progress: Progress,
    maps: &DecisionAnswerMaps<'_>,
) -> StepResult {
    let spec = policy.stage(stage_id)?;
    check_declared_answer_keys(spec, maps)?;
    let thresholds = &policy.thresholds;
    let mut verdict = JudgeVerdict {
        local_valid: true,
        confidences: maps.confidences.clone(),
        ..JudgeVerdict::default()
    };
    let mut min_fraction = f64::INFINITY;
    let mut max_fraction = f64::NEG_INFINITY;
    for question in &spec.decision_questions {
        let fraction = eval_decision_question(question, maps, &mut verdict)?;
        if let Some(reasons) = check_question_confidence(question, maps, stage_id, thresholds)? {
            return Ok(hold(reasons));
        }
        if let Some(reasons) = check_question_spread(question, fraction, stage_id, thresholds) {
            return Ok(hold(reasons));
        }
        min_fraction = min_fraction.min(fraction);
        max_fraction = max_fraction.max(fraction);
    }
    if max_fraction <= thresholds.decision_skip_max {
        return follow(policy, stage_id, Outcome::Skip, progress);
    }
    if min_fraction >= thresholds.decision_go_min {
        return resolve_go_decision(policy, spec, &verdict, progress);
    }
    Ok(hold(vec![format!("decision_inconclusive:{stage_id}")]))
}

fn check_declared_answer_keys(
    spec: &StageSpec,
    maps: &DecisionAnswerMaps<'_>,
) -> Result<(), FsmError> {
    let is_declared = |key: &str| spec.decision_questions.iter().any(|q| q.key == key);
    if let Some(extra) = maps
        .answers
        .keys()
        .chain(maps.confidences.keys())
        .chain(maps.choices.keys())
        .find(|key| !is_declared(key))
    {
        return Err(FsmError::UnexpectedAnswer(extra.clone()));
    }
    Ok(())
}

fn eval_decision_question(
    question: &DecisionQuestion,
    maps: &DecisionAnswerMaps<'_>,
    verdict: &mut JudgeVerdict,
) -> Result<f64, FsmError> {
    match &question.kind {
        DecisionQuestionKind::Score => eval_score_question(question, maps, verdict),
        DecisionQuestionKind::Predicate => eval_predicate_question(question, maps, verdict),
        DecisionQuestionKind::Choice { options } => {
            eval_choice_question(question, options, maps, verdict)
        }
    }
}

fn eval_score_question(
    question: &DecisionQuestion,
    maps: &DecisionAnswerMaps<'_>,
    verdict: &mut JudgeVerdict,
) -> Result<f64, FsmError> {
    let raw = maps
        .answers
        .get(&question.key)
        .ok_or_else(|| FsmError::MissingAnswer(question.key.clone()))?;
    let normalized = normalize_expected_score(*raw, question.levels)?;
    verdict.scores.insert(question.key.clone(), normalized);
    Ok((normalized - 1.0) / f64::from(question.levels - 1))
}

fn eval_predicate_question(
    question: &DecisionQuestion,
    maps: &DecisionAnswerMaps<'_>,
    verdict: &mut JudgeVerdict,
) -> Result<f64, FsmError> {
    let raw = maps
        .answers
        .get(&question.key)
        .ok_or_else(|| FsmError::MissingAnswer(question.key.clone()))?;
    if !raw.is_finite() {
        return Err(FsmError::NonFiniteScore);
    }
    if *raw < -SCORE_EPSILON || *raw > 1.0 + SCORE_EPSILON {
        return Err(FsmError::ScoreOutOfRange { raw: *raw, max: 1 });
    }
    let raw_p = raw.clamp(0.0, 1.0);
    verdict.predicates.insert(question.key.clone(), raw_p);
    Ok(if question.invert { 1.0 - raw_p } else { raw_p })
}

fn eval_choice_question(
    question: &DecisionQuestion,
    options: &[String],
    maps: &DecisionAnswerMaps<'_>,
    verdict: &mut JudgeVerdict,
) -> Result<f64, FsmError> {
    let choice = maps
        .choices
        .get(&question.key)
        .ok_or_else(|| FsmError::MissingAnswer(question.key.clone()))?;
    let is_special = matches!(choice.as_str(), "none" | "__none__" | "__other__");
    let valid_opt = options.is_empty() || options.iter().any(|o| o == choice) || is_special;
    if choice.trim().is_empty() || !valid_opt {
        return Err(FsmError::Checkpoint(format!(
            "choice `{choice}` is not in options for `{}`",
            question.key
        )));
    }
    verdict.choices.insert(question.key.clone(), choice.clone());
    if matches!(choice.as_str(), "none" | "__none__") {
        return Ok(0.0);
    }
    Ok(maps
        .answers
        .get(&question.key)
        .or_else(|| maps.confidences.get(&question.key))
        .copied()
        .filter(|v| v.is_finite())
        .unwrap_or(1.0)
        .clamp(0.0, 1.0))
}

fn check_question_confidence(
    question: &DecisionQuestion,
    maps: &DecisionAnswerMaps<'_>,
    stage_id: &str,
    thresholds: &FsmThresholds,
) -> Result<Option<Vec<String>>, FsmError> {
    let floor_opt = question.min_confidence.or(thresholds.min_confidence);
    let Some(&conf) = maps.confidences.get(&question.key) else {
        return Ok(floor_opt.map(|_| {
            vec![format!(
                "missing_decision_confidence:{stage_id}:{}",
                question.key
            )]
        }));
    };
    if !conf.is_finite() {
        return Err(FsmError::NonFiniteScore);
    }
    if conf < -SCORE_EPSILON || conf > 1.0 + SCORE_EPSILON {
        return Err(FsmError::ScoreOutOfRange { raw: conf, max: 1 });
    }
    if let Some(floor) = floor_opt
        && conf.clamp(0.0, 1.0) < floor
    {
        return Ok(Some(vec![format!(
            "low_decision_confidence:{stage_id}:{}",
            question.key
        )]));
    }
    Ok(None)
}

fn check_question_spread(
    question: &DecisionQuestion,
    fraction: f64,
    stage_id: &str,
    thresholds: &FsmThresholds,
) -> Option<Vec<String>> {
    let min_spread = thresholds.min_confidence_spread?;
    let spread = match &question.kind {
        DecisionQuestionKind::Predicate => (fraction - 0.5).abs() * 2.0,
        DecisionQuestionKind::Choice { .. } => (2.0 * fraction - 1.0).max(0.0),
        DecisionQuestionKind::Score => return None,
    };
    if !spread.is_finite() || spread < min_spread {
        return Some(vec![format!(
            "low_confidence_spread:{stage_id}:{}",
            question.key
        )]);
    }
    None
}

/// Inputs for [`evaluate_spread_escalation`].
#[derive(Copy, Clone, Debug)]
pub struct SpreadCheckInput {
    pub top_prob: f64,
    pub runner_up_prob: f64,
    pub confidence: f64,
    pub min_confidence: f64,
    pub min_spread: f64,
}

/// Verdict of spread-aware low-confidence escalation on calibrated model probabilities (`Issue #12`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SpreadEscalation {
    Confident,
    EscalateLowConfidence,
    EscalateNarrowSpread,
}

fn is_unit_f64(v: f64) -> bool {
    v.is_finite() && (0.0..=1.0).contains(&v)
}

fn has_valid_confidence(confidence: f64, min_confidence: f64) -> bool {
    is_unit_f64(confidence) && is_unit_f64(min_confidence) && confidence >= min_confidence
}

fn has_valid_spread(top_prob: f64, runner_up_prob: f64, min_spread: f64) -> bool {
    if !is_unit_f64(top_prob) || !is_unit_f64(runner_up_prob) {
        return false;
    }
    if !is_unit_f64(min_spread) || runner_up_prob > top_prob {
        return false;
    }
    let diff = top_prob - runner_up_prob;
    diff.is_finite() && diff >= min_spread
}

/// Evaluate whether a calibrated decision (`top_prob`, `runner_up_prob`, `confidence`) should
/// escalate to review/fallback because either `confidence < min_confidence` or the competing-label
/// spread `top_prob - runner_up_prob < min_spread`. Non-finite, out-of-range (`![0, 1]`), or
/// inverted (`runner_up_prob > top_prob`) inputs fail closed.
#[must_use]
pub fn evaluate_spread_escalation(input: SpreadCheckInput) -> SpreadEscalation {
    if !has_valid_confidence(input.confidence, input.min_confidence) {
        return SpreadEscalation::EscalateLowConfidence;
    }
    if !has_valid_spread(input.top_prob, input.runner_up_prob, input.min_spread) {
        return SpreadEscalation::EscalateNarrowSpread;
    }
    SpreadEscalation::Confident
}

fn resolve_go_decision(
    policy: &FsmPolicy,
    spec: &StageSpec,
    verdict: &JudgeVerdict,
    progress: Progress,
) -> StepResult {
    match spec.role {
        StageRole::Generate => Ok(request_generation(spec.id.clone(), progress)),
        StageRole::Gate => {
            let outcome = if spec.gate_expr.eval(verdict) {
                Outcome::Pass
            } else {
                Outcome::Fail
            };
            follow(policy, &spec.id, outcome, progress)
        }
    }
}

#[cfg(test)]
mod spread_tests {
    use super::*;
    use crate::policy::parse_policy_yaml;

    fn check_spread(probs: [f64; 3], floors: [f64; 2]) -> SpreadEscalation {
        evaluate_spread_escalation(SpreadCheckInput {
            top_prob: probs[0],
            runner_up_prob: probs[1],
            confidence: probs[2],
            min_confidence: floors[0],
            min_spread: floors[1],
        })
    }

    #[test]
    fn w49c_spread_escalation_and_policy_threshold_fail_closed() {
        assert_eq!(
            check_spread([0.85, 0.15, 0.90], [0.70, 0.30]),
            SpreadEscalation::Confident
        );
        assert_eq!(
            check_spread([0.85, 0.15, 0.55], [0.70, 0.30]),
            SpreadEscalation::EscalateLowConfidence
        );
        assert_eq!(
            check_spread([0.55, 0.45, 0.90], [0.70, 0.30]),
            SpreadEscalation::EscalateNarrowSpread
        );
        assert_eq!(
            check_spread([f64::NAN, 0.1, 0.9], [0.7, 0.2]),
            SpreadEscalation::EscalateNarrowSpread
        );
        // Rule #25/#37: extreme/out-of-range/inverted probabilities fail closed.
        assert_eq!(
            check_spread([1e308, -1e308, 0.9], [0.7, 0.2]),
            SpreadEscalation::EscalateNarrowSpread
        );
        assert_eq!(
            check_spread([2.0, 0.0, 0.9], [0.7, 0.2]),
            SpreadEscalation::EscalateNarrowSpread
        );
        assert_eq!(
            check_spread([0.4, 0.6, 0.9], [0.7, 0.1]),
            SpreadEscalation::EscalateNarrowSpread
        );
        assert_eq!(
            check_spread([0.8, 0.1, 1.5], [0.7, 0.2]),
            SpreadEscalation::EscalateLowConfidence
        );
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn w49c_policy_min_confidence_spread_parses_yaml() {
        let parsed = parse_policy_yaml(
            "schema: 2brain.gardener-policy/v1\nfsm:\n  thresholds:\n    decision_go_min: 0.5\n    decision_skip_max: 0.2\n    min_confidence: 0.7\n    min_confidence_spread: 0.25\n",
        )
        .expect("min_confidence_spread must parse");
        assert_eq!(parsed.fsm.thresholds.min_confidence_spread, Some(0.25));
    }
}
