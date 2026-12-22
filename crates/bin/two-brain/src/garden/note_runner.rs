//! Single-note FSM driver for `2brain garden intake` supporting `pure-fsm`, `fsm-judge`,
//! and `fsm-judge-llm`, Stage A cross-family `Agreement Gate`, `$0` bias audit, and dynamic
//! Anthropic/SystemOne/Gemini/OpenAI judging with USD spend accounting.

use std::collections::BTreeMap;

use tb_app::IndexedFile;
use tb_app::llm_port::{DecisionOutcome, DecisionQuestion as PortDecisionQuestion};
use tb_cognition::audit_response_bias;
use tb_contracts::Locator;
use tb_gardener::{
    ClassifiedNote, DlpEngine, DlpRoute, ExecutionMode, GardenerEffect, GardenerEvent, GardenerFsm,
    GardenerPolicy, GardenerState, JudgeVerdict, RunManifest, Usage, preserve_related_bullets,
    remap_superseded_mocs, render_meta_prompt, sanitize_frontmatter,
};

use super::file_stem;
use super::providers::{
    EgressPayloadRef, IntakeProviders, ProviderClients, ResolvedProvider, build_stage_a_questions,
    build_stage_c_questions, call_decisions, call_generation,
};
use super::stage_c_judge::{evaluate_anthropic_judge, evaluate_decision_judge, resolved_model_id};

pub(super) struct FsmRunOutput {
    pub(super) state: GardenerState,
    pub(super) manifest: RunManifest,
    pub(super) last_staged_text: Option<String>,
    pub(super) last_sanitized_text: Option<String>,
    pub(super) spent_tokens: u64,
    pub(super) cost_usd: f64,
}

pub(super) struct NoteRunCtx<'a> {
    pub(super) mode: ExecutionMode,
    pub(super) policy: &'a GardenerPolicy,
    pub(super) engine: &'a DlpEngine,
    pub(super) providers: &'a IntakeProviders,
    pub(super) clients: &'a ProviderClients<'a>,
    pub(super) active_provider: Option<&'a ResolvedProvider>,
    pub(super) superseded_map: &'a BTreeMap<String, String>,
    pub(super) loc: &'a Locator,
    pub(super) file: &'a IndexedFile,
    pub(super) payload_ref: &'a EgressPayloadRef<'a>,
    pub(super) dup_hint: Option<&'a str>,
}

#[derive(Default)]
struct DriveAccum {
    last_staged_text: Option<String>,
    last_sanitized_text: Option<String>,
    spent_tokens: u64,
    cost_usd: f64,
    primary_model: Option<String>,
    secondary_model: Option<String>,
    comparison: Option<String>,
    min_conf: Option<f64>,
}

impl DriveAccum {
    fn record_usage(&mut self, usage: &Usage) {
        self.spent_tokens = self.spent_tokens.saturating_add(usage.tokens);
        if usage.cost_usd.is_finite() && usage.cost_usd > 0.0 {
            self.cost_usd += usage.cost_usd;
        }
    }

    fn record_event_usage(&mut self, ev: &GardenerEvent) {
        match ev {
            GardenerEvent::DecisionAnswered { usage, .. }
            | GardenerEvent::Generated { usage }
            | GardenerEvent::Judged { usage, .. } => self.record_usage(usage),
            _ => {}
        }
    }

    fn push_confidence(&mut self, conf: Option<f64>) {
        if let Some(mc) = conf.filter(|v| v.is_finite()) {
            self.min_conf = Some(self.min_conf.map_or(mc, |prev| prev.min(mc)));
        }
    }
}

pub(super) fn run_note_with_mode(ctx: &NoteRunCtx<'_>, route: DlpRoute) -> FsmRunOutput {
    if ctx.mode == ExecutionMode::PureFsm {
        return run_pure_fsm_note(ctx, route);
    }
    let started = GardenerState::DlpClassified { route };
    let (s0, mut effects) = GardenerFsm::step(started, GardenerEvent::Begin, &ctx.policy.fsm)
        .unwrap_or_else(|e| {
            eprintln!("internal FSM begin error: {e}");
            std::process::exit(1);
        });
    drive_note_fsm(ctx, (s0, &mut effects), route)
}

fn run_pure_fsm_note(ctx: &NoteRunCtx<'_>, route: DlpRoute) -> FsmRunOutput {
    let mut sanitized = None;
    let valid = apply_local_stage_c_sanitization(ctx, &ctx.file.raw_text, &mut sanitized);
    let state = if valid {
        GardenerState::ReadyForApply {
            progress: tb_gardener::Progress {
                route,
                spent: Usage::default(),
                attempts: 0,
            },
        }
    } else {
        GardenerState::Hold {
            reasons: vec!["pure_fsm_sanitization_failed".to_owned()],
        }
    };
    FsmRunOutput {
        state,
        manifest: RunManifest {
            mode: ExecutionMode::PureFsm,
            model_id: None,
            secondary_model_id: None,
            rubric_id: Some(ctx.policy.fsm.entry_stage.clone()),
            threshold: None,
            comparison: Some("deterministic".to_owned()),
            confidence: Some(1.0),
            bypassed_callback: false,
            cost_usd: 0.0,
        },
        last_staged_text: None,
        last_sanitized_text: sanitized,
        spent_tokens: 0,
        cost_usd: 0.0,
    }
}

fn drive_note_fsm(
    ctx: &NoteRunCtx<'_>,
    start: (GardenerState, &mut Vec<GardenerEffect>),
    route: DlpRoute,
) -> FsmRunOutput {
    let (mut state, effects) = start;
    let mut acc = DriveAccum::default();

    while !state.is_terminal() {
        let Some(effect) = effects.pop() else {
            break;
        };
        if let GardenerEffect::RequestGeneration { .. } = &effect
            && ctx.mode == ExecutionMode::FsmJudge
        {
            state = finalize_fsm_judge_pass(ctx, route, &mut acc);
            break;
        }
        let step_next = execute_effect_step(ctx, &state, effect, &mut acc);
        match step_next {
            StepTransition::Override(ns, ne) => {
                state = ns;
                *effects = ne;
            }
            StepTransition::Event(ev) => {
                acc.record_event_usage(&ev);
                let (ns, ne) = GardenerFsm::step(state, ev, &ctx.policy.fsm).unwrap_or_else(|e| {
                    eprintln!("internal FSM step error: {e}");
                    std::process::exit(1);
                });
                state = ns;
                *effects = ne;
            }
            StepTransition::Done => break,
        }
    }

    build_fsm_run_output(ctx, state, acc)
}

enum StepTransition {
    Override(GardenerState, Vec<GardenerEffect>),
    Event(GardenerEvent),
    Done,
}

fn finalize_fsm_judge_pass(
    ctx: &NoteRunCtx<'_>,
    route: DlpRoute,
    acc: &mut DriveAccum,
) -> GardenerState {
    let pure = run_pure_fsm_note(ctx, route);
    acc.last_sanitized_text = pure.last_sanitized_text;
    match pure.state {
        GardenerState::ReadyForApply { .. } => GardenerState::ReadyForApply {
            progress: tb_gardener::Progress {
                route,
                spent: Usage {
                    tokens: acc.spent_tokens,
                    cost_usd: acc.cost_usd,
                },
                attempts: 0,
            },
        },
        other => other,
    }
}

fn execute_effect_step(
    ctx: &NoteRunCtx<'_>,
    state: &GardenerState,
    effect: GardenerEffect,
    acc: &mut DriveAccum,
) -> StepTransition {
    match effect {
        GardenerEffect::Finished(_) => StepTransition::Done,
        GardenerEffect::RequestDecision {
            ref stage,
            route,
            ref questions,
        } => handle_decision_effect(ctx, (route, stage, questions), state.clone(), acc),
        GardenerEffect::RequestGeneration { ref stage, .. } => {
            let (ev, actual_model) =
                execute_generation_effect(ctx, stage, &mut acc.last_staged_text);
            if let Some(m) = actual_model {
                acc.primary_model = Some(m);
            }
            StepTransition::Event(ev)
        }
        GardenerEffect::RequestJudge { ref stage, route } => {
            let ev = execute_judge_effect(ctx, stage, route, acc);
            StepTransition::Event(ev)
        }
    }
}

fn handle_decision_effect(
    ctx: &NoteRunCtx<'_>,
    (route, _stage, questions): (DlpRoute, &str, &[tb_gardener::DecisionQuestion]),
    current_state: GardenerState,
    acc: &mut DriveAccum,
) -> StepTransition {
    let res = execute_decision_with_agreement(ctx, route, questions, current_state);
    if let Some(m) = res.primary_model {
        acc.primary_model = Some(m);
    }
    if let Some(sec) = res.secondary_model {
        acc.secondary_model = Some(sec);
    }
    if let Some(cmp) = res.comparison {
        acc.comparison = Some(cmp);
    }
    acc.push_confidence(res.min_confidence);
    if let Some((agree_state, agree_effects)) = res.override_step {
        acc.record_event_usage(&res.event);
        StepTransition::Override(agree_state, agree_effects)
    } else {
        StepTransition::Event(res.event)
    }
}

fn build_fsm_run_output(
    ctx: &NoteRunCtx<'_>,
    state: GardenerState,
    acc: DriveAccum,
) -> FsmRunOutput {
    let fallback_model = ctx
        .providers
        .judge
        .as_ref()
        .or(ctx.active_provider)
        .map(|p| p.model.clone());
    let manifest = RunManifest {
        mode: ctx.mode,
        model_id: acc.primary_model.or(fallback_model),
        secondary_model_id: acc.secondary_model,
        rubric_id: Some(ctx.policy.fsm.entry_stage.clone()),
        threshold: Some(ctx.policy.fsm.thresholds.decision_go_min),
        comparison: acc.comparison.or_else(|| Some("single".to_owned())),
        confidence: acc.min_conf,
        bypassed_callback: false,
        cost_usd: acc.cost_usd,
    };
    FsmRunOutput {
        state,
        manifest,
        last_staged_text: acc.last_staged_text,
        last_sanitized_text: acc.last_sanitized_text,
        spent_tokens: acc.spent_tokens,
        cost_usd: acc.cost_usd,
    }
}

struct DecisionStepOutcome {
    event: GardenerEvent,
    primary_model: Option<String>,
    secondary_model: Option<String>,
    comparison: Option<String>,
    min_confidence: Option<f64>,
    override_step: Option<(GardenerState, Vec<GardenerEffect>)>,
}

fn pick_decision_provider<'a>(
    ctx: &'a NoteRunCtx<'a>,
    route: DlpRoute,
) -> Result<&'a ResolvedProvider, &'static str> {
    if let Some(j) = ctx.providers.judge.as_ref() {
        if route == DlpRoute::LocalOnly && !j.endpoint.is_loopback() {
            return ctx
                .providers
                .local
                .as_ref()
                .ok_or("local_only_note_refused_cloud_judge");
        }
        return Ok(j);
    }
    ctx.active_provider.ok_or("no_provider_configured")
}

fn execute_decision_with_agreement(
    ctx: &NoteRunCtx<'_>,
    route: DlpRoute,
    questions: &[tb_gardener::DecisionQuestion],
    current_state: GardenerState,
) -> DecisionStepOutcome {
    let provider = match pick_decision_provider(ctx, route) {
        Ok(p) => p,
        Err(reason) => {
            return DecisionStepOutcome {
                event: GardenerEvent::ProviderFailed {
                    reason: reason.to_owned(),
                },
                primary_model: None,
                secondary_model: None,
                comparison: None,
                min_confidence: None,
                override_step: None,
            };
        }
    };
    let (primary, actual_primary) = run_decision_call(ctx, provider, questions);
    let primary_model = Some(actual_primary);
    let Some(min_conf) = decision_min_confidence(&primary) else {
        return DecisionStepOutcome {
            event: primary,
            primary_model,
            secondary_model: None,
            comparison: None,
            min_confidence: None,
            override_step: None,
        };
    };

    let Ok((probe_state, probe_effects)) =
        GardenerFsm::step(current_state.clone(), primary.clone(), &ctx.policy.fsm)
    else {
        return DecisionStepOutcome {
            event: primary,
            primary_model,
            secondary_model: None,
            comparison: None,
            min_confidence: Some(min_conf),
            override_step: None,
        };
    };
    resolve_gray_zone_with_secondary(
        ctx,
        route,
        questions,
        (
            current_state,
            primary,
            primary_model,
            min_conf,
            probe_state,
            probe_effects,
        ),
    )
}

type GrayProbeTuple = (
    GardenerState,
    GardenerEvent,
    Option<String>,
    f64,
    GardenerState,
    Vec<GardenerEffect>,
);

fn is_gray_hold_state(state: &GardenerState) -> bool {
    matches!(
        state,
        GardenerState::Hold { reasons }
            if reasons.iter().any(|r| {
                r.starts_with("decision_inconclusive:")
                    || r.starts_with("low_decision_confidence:")
                    || r.starts_with("low_confidence_spread:")
            })
    )
}

fn build_gray_outcome(
    (primary_model, comparison, min_conf): (Option<String>, &str, f64),
    (event, override_step): (GardenerEvent, (GardenerState, Vec<GardenerEffect>)),
) -> DecisionStepOutcome {
    DecisionStepOutcome {
        event,
        primary_model,
        secondary_model: None,
        comparison: Some(comparison.to_owned()),
        min_confidence: Some(min_conf),
        override_step: Some(override_step),
    }
}

fn resolve_gray_zone_with_secondary(
    ctx: &NoteRunCtx<'_>,
    route: DlpRoute,
    questions: &[tb_gardener::DecisionQuestion],
    (current_state, primary, primary_model, min_conf, probe_state, probe_effects): GrayProbeTuple,
) -> DecisionStepOutcome {
    if !is_gray_hold_state(&probe_state) {
        return build_gray_outcome(
            (primary_model, "confident", min_conf),
            (primary, (probe_state, probe_effects)),
        );
    }
    let Some(secondary) = ctx
        .providers
        .judge_secondary
        .as_ref()
        .filter(|s| route != DlpRoute::LocalOnly || s.endpoint.is_loopback())
    else {
        return build_gray_outcome(
            (primary_model, "gray_zone", min_conf),
            (primary, (probe_state, probe_effects)),
        );
    };
    run_secondary_agreement_step(
        ctx,
        secondary,
        questions,
        (current_state, primary, primary_model, min_conf),
    )
}

fn run_secondary_agreement_step(
    ctx: &NoteRunCtx<'_>,
    secondary: &ResolvedProvider,
    questions: &[tb_gardener::DecisionQuestion],
    (current_state, primary, primary_model, min_conf): (
        GardenerState,
        GardenerEvent,
        Option<String>,
        f64,
    ),
) -> DecisionStepOutcome {
    let (sec_ev, actual_secondary) = run_decision_call(ctx, secondary, questions);
    if let GardenerEvent::ProviderFailed { reason } = sec_ev {
        return DecisionStepOutcome {
            event: GardenerEvent::ProviderFailed {
                reason: format!("secondary_judge_failed: {reason}"),
            },
            primary_model,
            secondary_model: Some(actual_secondary),
            comparison: Some("secondary_failed".to_owned()),
            min_confidence: Some(min_conf),
            override_step: None,
        };
    }
    let combined = combine_agreement_events(&primary, &sec_ev);
    let sec_conf = decision_min_confidence(&combined).unwrap_or(min_conf);
    let resolved = GardenerFsm::step(current_state, combined.clone(), &ctx.policy.fsm);
    let (comparison, override_step) = match resolved {
        Ok((st, ef)) if !matches!(st, GardenerState::Hold { .. }) => {
            ("agree_after_gray_zone", Some((st, ef)))
        }
        _ => ("disagree", None),
    };
    DecisionStepOutcome {
        event: combined,
        primary_model,
        secondary_model: Some(actual_secondary),
        comparison: Some(comparison.to_owned()),
        min_confidence: Some(sec_conf),
        override_step,
    }
}

fn run_decision_call(
    ctx: &NoteRunCtx<'_>,
    provider: &ResolvedProvider,
    questions: &[tb_gardener::DecisionQuestion],
) -> (GardenerEvent, String) {
    if provider.kind.eq_ignore_ascii_case("anthropic") {
        return (
            GardenerEvent::ProviderFailed {
                reason: "decisions_unsupported_on_anthropic".to_owned(),
            },
            provider.model.clone(),
        );
    }
    let port_qs = build_stage_a_questions(questions);
    let mut input = format!(
        "Path: {}\n\n{}{}",
        ctx.payload_ref.path(),
        ctx.payload_ref.frontmatter_raw(),
        ctx.payload_ref.body()
    );
    if let Some(hint) = ctx.dup_hint {
        input.push_str("\n\n");
        input.push_str(hint);
    }
    match ctx.clients.rt.block_on(call_decisions(
        ctx.clients,
        provider,
        ctx.payload_ref,
        (input, port_qs),
    )) {
        Ok(outcome) => outcome_to_decision_event(provider, outcome),
        Err(err) => (
            GardenerEvent::ProviderFailed {
                reason: err.to_string(),
            },
            provider.model.clone(),
        ),
    }
}

#[derive(Default)]
struct DecisionMaps {
    answers: BTreeMap<String, f64>,
    confidences: BTreeMap<String, f64>,
    choices: BTreeMap<String, String>,
}

fn insert_scalar_entry(maps: &mut DecisionMaps, (name, value, conf): (String, f64, Option<f64>)) {
    if let Some(c) = conf {
        maps.confidences.insert(name.clone(), c);
    }
    maps.answers.insert(name, value);
}

fn insert_choice_entry(maps: &mut DecisionMaps, c: tb_app::llm_port::ChoiceAnswer) {
    if let Some(conf) = c.confidence {
        maps.confidences.insert(c.name.clone(), conf);
    }
    let max_p = c
        .probabilities
        .iter()
        .map(|(_, p)| *p)
        .fold(0.0f64, f64::max);
    let fallback_frac = c
        .confidence
        .unwrap_or(if max_p > 0.0 { max_p } else { 1.0 });
    maps.answers.insert(c.name.clone(), fallback_frac);
    maps.choices.insert(c.name, c.choice);
}

fn outcome_to_decision_event(
    provider: &ResolvedProvider,
    outcome: DecisionOutcome,
) -> (GardenerEvent, String) {
    let actual_model = resolved_model_id(&outcome.model, &provider.model);
    let mut maps = DecisionMaps::default();
    for p in outcome.predicates {
        insert_scalar_entry(&mut maps, (p.name, p.probability, p.confidence));
    }
    for s in outcome.scores {
        insert_scalar_entry(&mut maps, (s.name, s.score, s.confidence));
    }
    for c in outcome.choices {
        insert_choice_entry(&mut maps, c);
    }
    let cost_usd =
        provider.estimate_cost_usd(outcome.usage.input_tokens, outcome.usage.output_tokens);
    (
        GardenerEvent::DecisionAnswered {
            answers: maps.answers,
            confidences: maps.confidences,
            choices: maps.choices,
            usage: Usage {
                tokens: outcome.usage.total_tokens,
                cost_usd,
            },
        },
        actual_model,
    )
}

fn decision_min_confidence(ev: &GardenerEvent) -> Option<f64> {
    let GardenerEvent::DecisionAnswered {
        answers,
        confidences,
        ..
    } = ev
    else {
        return None;
    };
    let map = if confidences.is_empty() {
        answers
    } else {
        confidences
    };
    map.values()
        .copied()
        .filter(|v| v.is_finite())
        .min_by(f64::total_cmp)
}

fn combine_agreement_events(primary: &GardenerEvent, secondary: &GardenerEvent) -> GardenerEvent {
    let (
        GardenerEvent::DecisionAnswered {
            answers: a1,
            confidences: c1,
            choices: ch1,
            usage: u1,
        },
        GardenerEvent::DecisionAnswered {
            answers: a2,
            confidences: c2,
            choices: _,
            usage: u2,
        },
    ) = (primary, secondary)
    else {
        return primary.clone();
    };
    let answers = average_map_values(a1, a2);
    let confidences = average_map_values(c1, c2);
    GardenerEvent::DecisionAnswered {
        answers,
        confidences,
        choices: ch1.clone(),
        usage: Usage {
            tokens: u1.tokens.saturating_add(u2.tokens),
            cost_usd: u1.cost_usd + u2.cost_usd,
        },
    }
}

fn average_map_values(
    first: &BTreeMap<String, f64>,
    second: &BTreeMap<String, f64>,
) -> BTreeMap<String, f64> {
    first
        .iter()
        .map(|(k, v1)| (k.clone(), second.get(k).map_or(*v1, |v2| 0.5 * (*v1 + *v2))))
        .collect()
}

fn build_generation_vars(payload_ref: &EgressPayloadRef<'_>) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("path".to_owned(), payload_ref.path().to_owned()),
        (
            "frontmatter".to_owned(),
            payload_ref.frontmatter_raw().to_owned(),
        ),
        ("body".to_owned(), payload_ref.body().to_owned()),
        ("note_hash".to_owned(), payload_ref.note_hash().to_owned()),
        ("title".to_owned(), file_stem(payload_ref.path()).to_owned()),
    ])
}

fn execute_generation_effect(
    ctx: &NoteRunCtx<'_>,
    stage: &str,
    last_staged_text: &mut Option<String>,
) -> (GardenerEvent, Option<String>) {
    let Some(provider) = ctx.active_provider else {
        return (
            GardenerEvent::ProviderFailed {
                reason: "no_provider_configured".to_owned(),
            },
            None,
        );
    };
    let spec = ctx.policy.fsm.stage(stage).unwrap_or_else(|e| {
        eprintln!("unknown stage '{stage}': {e}");
        std::process::exit(1);
    });
    let vars = build_generation_vars(ctx.payload_ref);
    let prompt = match render_meta_prompt(&spec.prompt_template, &vars) {
        Ok(p) => p,
        Err(err) => {
            return (
                GardenerEvent::ProviderFailed {
                    reason: format!("prompt_render_failed: {err}"),
                },
                None,
            );
        }
    };
    match ctx.clients.rt.block_on(call_generation(
        ctx.clients,
        provider,
        ctx.payload_ref,
        (None, prompt),
    )) {
        Ok(resp) => {
            let actual_model = resolved_model_id(&resp.model, &provider.model);
            *last_staged_text = Some(resp.text);
            let cost_usd =
                provider.estimate_cost_usd(resp.usage.input_tokens, resp.usage.output_tokens);
            (
                GardenerEvent::Generated {
                    usage: Usage {
                        tokens: resp.usage.total_tokens,
                        cost_usd,
                    },
                },
                Some(actual_model),
            )
        }
        Err(err) => (
            GardenerEvent::ProviderFailed {
                reason: err.to_string(),
            },
            None,
        ),
    }
}

fn build_local_judge_verdict(ctx: &NoteRunCtx<'_>, acc: &mut DriveAccum) -> JudgeVerdict {
    let candidate_raw = acc.last_staged_text.as_deref().unwrap_or("");
    let local_valid =
        apply_local_stage_c_sanitization(ctx, candidate_raw, &mut acc.last_sanitized_text);
    let mut verdict = JudgeVerdict {
        local_valid,
        ..JudgeVerdict::default()
    };
    if let Some(sanitized) = acc.last_sanitized_text.as_deref()
        && ctx.file.body().len() >= 120
    {
        let bias = audit_response_bias([(ctx.loc, ctx.file.body())], sanitized);
        verdict
            .scores
            .insert("source_coverage".to_owned(), bias.coverage_ratio);
        if bias.coverage_ratio < 0.25 {
            verdict.local_valid = false;
        }
    }
    verdict
}

fn dispatch_stage_c_judge(
    ctx: &NoteRunCtx<'_>,
    judge_target: &ResolvedProvider,
    (candidate_raw, sanitized_opt): (&str, Option<&str>),
    (judge_qs, verdict): (Vec<PortDecisionQuestion>, JudgeVerdict),
) -> (GardenerEvent, Option<String>) {
    let redacted_staged = prepare_judge_candidate(
        ctx,
        candidate_raw,
        sanitized_opt,
        judge_target.endpoint.is_loopback(),
    );
    let Some((safe_class, staged_input)) =
        reclassify_staged_for_judge(ctx.engine, &ctx.loc.path, &redacted_staged, judge_target)
    else {
        return (
            GardenerEvent::ProviderFailed {
                reason: "staged_note_blocked_for_cloud_judge".to_owned(),
            },
            None,
        );
    };
    let safe_ref = match &safe_class {
        ClassifiedNote::LocalOnly(p) => EgressPayloadRef::Local(p),
        ClassifiedNote::CloudEligible(p) => EgressPayloadRef::Cloud(p),
        ClassifiedNote::HardBlocked { .. } => unreachable!(),
    };
    if judge_target.kind.eq_ignore_ascii_case("anthropic") {
        evaluate_anthropic_judge(
            ctx.clients,
            judge_target,
            &safe_ref,
            (&staged_input, &judge_qs, verdict),
        )
    } else {
        evaluate_decision_judge(
            ctx.clients,
            judge_target,
            &safe_ref,
            ((staged_input, judge_qs), verdict),
        )
    }
}

fn execute_judge_effect(
    ctx: &NoteRunCtx<'_>,
    stage: &str,
    route: DlpRoute,
    acc: &mut DriveAccum,
) -> GardenerEvent {
    let spec = ctx.policy.fsm.stage(stage).unwrap_or_else(|e| {
        eprintln!("unknown stage '{stage}': {e}");
        std::process::exit(1);
    });
    let verdict = build_local_judge_verdict(ctx, acc);
    let judge_qs = build_stage_c_questions(&spec.gate_expr);
    if judge_qs.is_empty() || !verdict.local_valid {
        return GardenerEvent::Judged {
            verdict,
            usage: Usage::default(),
        };
    }
    let Some(judge_target) = pick_verified_stage_c_judge(ctx, route) else {
        return GardenerEvent::ProviderFailed {
            reason: "local_only_note_refused_cloud_judge".to_owned(),
        };
    };
    let candidate_raw = acc.last_staged_text.as_deref().unwrap_or("");
    let (ev, actual_model) = dispatch_stage_c_judge(
        ctx,
        judge_target,
        (candidate_raw, acc.last_sanitized_text.as_deref()),
        (judge_qs, verdict),
    );
    if let Some(m) = actual_model {
        acc.primary_model = Some(m);
    }
    if let GardenerEvent::Judged { ref verdict, .. } = ev {
        let min_c = verdict
            .confidences
            .values()
            .copied()
            .filter(|v| v.is_finite())
            .min_by(f64::total_cmp);
        acc.push_confidence(min_c);
    }
    ev
}

fn pick_verified_stage_c_judge<'a>(
    ctx: &'a NoteRunCtx<'a>,
    route: DlpRoute,
) -> Option<&'a ResolvedProvider> {
    let target = pick_decision_provider(ctx, route).ok()?;
    if route == DlpRoute::LocalOnly && !target.endpoint.is_loopback() {
        return None;
    }
    Some(target)
}

fn apply_local_stage_c_sanitization(
    ctx: &NoteRunCtx<'_>,
    candidate_raw: &str,
    last_sanitized_text: &mut Option<String>,
) -> bool {
    let sanitized = sanitize_frontmatter(candidate_raw, &ctx.file.raw_text).map(|s| {
        let (remapped, _) = remap_superseded_mocs(&s, ctx.superseded_map);
        let (with_rel, _) = preserve_related_bullets(&remapped, &ctx.file.raw_text);
        with_rel
    });
    match sanitized {
        Ok(s) => {
            *last_sanitized_text = Some(s);
            true
        }
        Err(_) => false,
    }
}

fn prepare_judge_candidate(
    ctx: &NoteRunCtx<'_>,
    candidate_raw: &str,
    local_sanitized: Option<&str>,
    is_loopback: bool,
) -> String {
    if is_loopback {
        return local_sanitized.unwrap_or(candidate_raw).to_owned();
    }
    let redacted_src = format!(
        "{}{}",
        ctx.payload_ref.frontmatter_raw(),
        ctx.payload_ref.body()
    );
    sanitize_frontmatter(candidate_raw, &redacted_src).map_or_else(
        |_| candidate_raw.to_owned(),
        |s| {
            let (remapped, _) = remap_superseded_mocs(&s, ctx.superseded_map);
            let (with_rel, _) = preserve_related_bullets(&remapped, &redacted_src);
            with_rel
        },
    )
}

fn reclassify_staged_for_judge(
    engine: &DlpEngine,
    path: &str,
    redacted_staged: &str,
    judge_target: &ResolvedProvider,
) -> Option<(ClassifiedNote, String)> {
    let rechecked = engine.classify(path, redacted_staged);
    let is_loopback = judge_target.endpoint.is_loopback();
    match rechecked {
        ClassifiedNote::HardBlocked { .. } => None,
        ClassifiedNote::LocalOnly(lp) if is_loopback => {
            let txt = format!("{}{}", lp.frontmatter_raw(), lp.body());
            Some((ClassifiedNote::LocalOnly(lp), txt))
        }
        ClassifiedNote::LocalOnly(_) => None,
        ClassifiedNote::CloudEligible(cp) => {
            let txt = format!("{}{}", cp.frontmatter_raw(), cp.body());
            Some((ClassifiedNote::CloudEligible(cp), txt))
        }
    }
}
