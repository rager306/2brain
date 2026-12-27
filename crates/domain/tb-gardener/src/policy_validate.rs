//! Fail-closed structural and semantic validation helpers for [`crate::policy`].

use std::collections::BTreeSet;

use crate::policy::{
    DlpPolicy, FsmPolicy, GardenerPolicy, HARD_MAX_MEDIA_BYTES, HygienePolicy, MAX_PREDICATE_DEPTH,
    PolicyError, ProviderRef, ProvidersPolicy, compile_regex, invalid,
};
use crate::types::{
    DecisionQuestion, DecisionQuestionKind, PredicateExpr, StageRole, StageSpec, Target,
    template_placeholders,
};

const MAX_LEVELS: u32 = 1000;
const MAX_ATTEMPTS: u32 = 16;

fn is_unit_prob(value: f64) -> bool {
    value.is_finite() && (0.0..=1.0).contains(&value)
}

fn is_valid_entropy_threshold(threshold: f64) -> bool {
    threshold.is_finite() && threshold > 0.0 && threshold <= 8.0
}

fn is_valid_non_neg(v: f64) -> bool {
    v.is_finite() && v >= 0.0
}

fn is_symbolic_id(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

impl DlpPolicy {
    /// Check phrases, entropy settings, and media caps without compiling regexes.
    ///
    /// # Errors
    /// [`PolicyError`] on the first violation.
    pub(crate) fn validate_non_regex(&self) -> Result<(), PolicyError> {
        self.validate_phrases_and_entropy()?;
        self.validate_media_settings()
    }

    fn validate_phrases_and_entropy(&self) -> Result<(), PolicyError> {
        for (path, phrases) in [
            ("dlp.tier1_phrases", &self.tier1_phrases),
            ("dlp.tier2_phrases", &self.tier2_phrases),
        ] {
            if let Some(index) = phrases.iter().position(String::is_empty) {
                return Err(invalid(
                    format!("{path}[{index}]"),
                    "phrase must not be empty",
                ));
            }
        }
        let e = self.entropy;
        if !is_valid_entropy_threshold(e.threshold) {
            return Err(invalid("dlp.entropy.threshold", "must be finite in (0, 8]"));
        }
        if e.min_len == 0 {
            return Err(invalid("dlp.entropy.min_len", "must be at least 1"));
        }
        Ok(())
    }

    fn validate_media_settings(&self) -> Result<(), PolicyError> {
        if self.max_media_bytes == 0 || self.max_media_bytes > HARD_MAX_MEDIA_BYTES {
            return Err(invalid(
                "dlp.max_media_bytes",
                format!("must be within 1..={HARD_MAX_MEDIA_BYTES}"),
            ));
        }
        let has_bad_mime = self
            .allowed_media_mimes
            .iter()
            .any(|m| m.trim().is_empty() || !m.contains('/'));
        if self.allowed_media_mimes.is_empty() || has_bad_mime {
            return Err(invalid(
                "dlp.allowed_media_mimes",
                "must contain valid MIME types",
            ));
        }
        Ok(())
    }

    /// Check phrases, regexes and entropy settings.
    ///
    /// # Errors
    /// [`PolicyError`] on the first violation.
    pub fn validate(&self) -> Result<(), PolicyError> {
        self.validate_non_regex()?;
        for (path, patterns) in [
            ("dlp.tier1_regexes", &self.tier1_regexes),
            ("dlp.tier2_path_patterns", &self.tier2_path_patterns),
            ("dlp.tier2_regexes", &self.tier2_regexes),
            ("dlp.redact_regexes", &self.redact_regexes),
        ] {
            for (index, pattern) in patterns.iter().enumerate() {
                compile_regex(pattern, path, index)?;
            }
        }
        Ok(())
    }
}

fn validate_transition_target(
    from: &str,
    name: &str,
    target: &Target,
    stages: &std::collections::BTreeMap<String, StageSpec>,
) -> Result<(), PolicyError> {
    if let Target::Stage(next) = target
        && !stages.contains_key(next)
    {
        return Err(invalid(
            format!("fsm.transitions.{from}.{name}"),
            format!("unknown target stage `{next}`"),
        ));
    }
    Ok(())
}

impl FsmPolicy {
    /// Validate stage graph, thresholds, budgets and gate expressions.
    ///
    /// # Errors
    /// [`PolicyError`] on the first violation, including cyclic stage routing.
    pub fn validate(&self) -> Result<(), PolicyError> {
        if self.stages.is_empty() {
            return Err(invalid("fsm.stages", "at least one stage is required"));
        }
        for (key, spec) in &self.stages {
            validate_stage(key, spec)?;
        }
        if !self.stages.contains_key(&self.entry_stage) {
            return Err(invalid(
                "fsm.entry_stage",
                format!("unknown stage `{}`", self.entry_stage),
            ));
        }
        self.validate_transitions()?;
        self.check_acyclic()?;
        self.validate_thresholds()?;
        self.validate_budget()
    }

    fn validate_thresholds(&self) -> Result<(), PolicyError> {
        let t = self.thresholds;
        if !is_unit_prob(t.decision_go_min) || !is_unit_prob(t.decision_skip_max) {
            return Err(invalid(
                "fsm.thresholds",
                "decision thresholds must be finite and within 0..=1",
            ));
        }
        if t.decision_skip_max > t.decision_go_min {
            return Err(invalid(
                "fsm.thresholds",
                "decision_skip_max must not exceed decision_go_min",
            ));
        }
        if let Some(conf) = t.min_confidence
            && !is_unit_prob(conf)
        {
            return Err(invalid(
                "fsm.thresholds.min_confidence",
                "must be finite and within 0..=1",
            ));
        }
        if let Some(spread) = t.min_confidence_spread
            && !is_unit_prob(spread)
        {
            return Err(invalid(
                "fsm.thresholds.min_confidence_spread",
                "must be finite and within 0..=1",
            ));
        }
        Ok(())
    }

    fn validate_transitions(&self) -> Result<(), PolicyError> {
        for (from, transition) in &self.transitions {
            if !self.stages.contains_key(from) {
                return Err(invalid(
                    format!("fsm.transitions.{from}"),
                    "transition declared for unknown stage",
                ));
            }
            for (name, target) in [
                ("on_pass", &transition.on_pass),
                ("on_fail", &transition.on_fail),
                ("on_skip", &transition.on_skip),
            ] {
                validate_transition_target(from, name, target, &self.stages)?;
            }
        }
        Ok(())
    }

    fn validate_budget(&self) -> Result<(), PolicyError> {
        let b = self.budget;
        if !is_valid_non_neg(b.max_cost_usd) {
            return Err(invalid(
                "fsm.budget.max_cost_usd",
                "must be finite and non-negative",
            ));
        }
        if b.max_generation_attempts == 0 || b.max_generation_attempts > MAX_ATTEMPTS {
            return Err(invalid(
                "fsm.budget.max_generation_attempts",
                format!("must be within 1..={MAX_ATTEMPTS}"),
            ));
        }
        Ok(())
    }

    fn check_acyclic(&self) -> Result<(), PolicyError> {
        fn visit<'a>(
            policy: &'a FsmPolicy,
            id: &'a str,
            on_path: &mut BTreeSet<&'a str>,
            done: &mut BTreeSet<&'a str>,
        ) -> Result<(), PolicyError> {
            if done.contains(id) {
                return Ok(());
            }
            if !on_path.insert(id) {
                return Err(invalid(
                    "fsm.transitions",
                    format!("stage routing contains a cycle through `{id}`"),
                ));
            }
            let transition = policy.transition(id);
            for target in [
                &transition.on_pass,
                &transition.on_fail,
                &transition.on_skip,
            ] {
                if let Target::Stage(next) = target {
                    visit(policy, next, on_path, done)?;
                }
            }
            on_path.remove(id);
            done.insert(id);
            Ok(())
        }
        let mut done = BTreeSet::new();
        for id in self.stages.keys() {
            visit(self, id, &mut BTreeSet::new(), &mut done)?;
        }
        Ok(())
    }
}

fn validate_stage_id(key: &str, spec_id: &str, path: &str) -> Result<(), PolicyError> {
    if key.is_empty() || spec_id.is_empty() {
        return Err(invalid(path, "stage id must not be empty"));
    }
    if spec_id != key {
        return Err(invalid(path, "stage id does not match its map key"));
    }
    if !is_symbolic_id(key) {
        return Err(invalid(path, "stage id may only use [A-Za-z0-9_.-]"));
    }
    if matches!(key, "ready" | "hold" | "skip") {
        return Err(invalid(path, "stage id collides with a reserved target"));
    }
    Ok(())
}

fn validate_stage_prompt(path: &str, spec: &StageSpec) -> Result<(), PolicyError> {
    if spec.role == StageRole::Generate || !spec.prompt_template.is_empty() {
        template_placeholders(&spec.prompt_template)
            .map_err(|e| invalid(format!("{path}.prompt_template"), e.to_string()))?;
    }
    if spec.role == StageRole::Gate && spec.decision_questions.is_empty() {
        return Err(invalid(
            path,
            "gate stages need at least one decision question",
        ));
    }
    Ok(())
}

fn validate_stage_questions(path: &str, spec: &StageSpec) -> Result<(), PolicyError> {
    let mut keys = BTreeSet::new();
    for (index, question) in spec.decision_questions.iter().enumerate() {
        let qpath = format!("{path}.decision_questions[{index}]");
        validate_decision_question(question, &qpath, &mut keys)?;
    }
    Ok(())
}

fn validate_stage(key: &str, spec: &StageSpec) -> Result<(), PolicyError> {
    let path = format!("fsm.stages.{key}");
    validate_stage_id(key, &spec.id, &path)?;
    validate_stage_prompt(&path, spec)?;
    validate_stage_questions(&path, spec)?;
    validate_predicate(&spec.gate_expr, &format!("{path}.gate"), 0)
}

fn validate_choice_options(qpath: &str, options: &[String]) -> Result<(), PolicyError> {
    let distinct: BTreeSet<&str> = options
        .iter()
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty())
        .collect();
    if options.len() < 2 || distinct.len() != options.len() {
        return Err(invalid(
            qpath,
            "choice question needs >= 2 distinct non-empty options",
        ));
    }
    Ok(())
}

fn validate_question_kind(qpath: &str, question: &DecisionQuestion) -> Result<(), PolicyError> {
    match &question.kind {
        DecisionQuestionKind::Score => {
            if !(2..=MAX_LEVELS).contains(&question.levels) {
                return Err(invalid(
                    qpath,
                    format!("levels must be within 2..={MAX_LEVELS}"),
                ));
            }
            Ok(())
        }
        DecisionQuestionKind::Predicate => Ok(()),
        DecisionQuestionKind::Choice { options } => validate_choice_options(qpath, options),
    }
}

fn validate_decision_question<'a>(
    question: &'a DecisionQuestion,
    qpath: &str,
    keys: &mut BTreeSet<&'a str>,
) -> Result<(), PolicyError> {
    if question.key.is_empty() || question.prompt.trim().is_empty() {
        return Err(invalid(qpath, "key and prompt must not be empty"));
    }
    if !keys.insert(question.key.as_str()) {
        return Err(invalid(qpath, "duplicate question key"));
    }
    if let Some(conf) = question.min_confidence
        && !is_unit_prob(conf)
    {
        return Err(invalid(qpath, "min_confidence must be finite in 0..=1"));
    }
    validate_question_kind(qpath, question)
}

fn validate_key_bound(path: &str, key: &str, value: f64) -> Result<(), PolicyError> {
    if key.is_empty() {
        return Err(invalid(path, "key must not be empty"));
    }
    if !value.is_finite() {
        return Err(invalid(path, "threshold must be finite"));
    }
    Ok(())
}

fn validate_predicate(expr: &PredicateExpr, path: &str, depth: usize) -> Result<(), PolicyError> {
    if depth > MAX_PREDICATE_DEPTH {
        return Err(invalid(path, "gate expression nests too deeply"));
    }
    match expr {
        PredicateExpr::AllPredicatesGte(min) => {
            if !min.is_finite() {
                return Err(invalid(path, "threshold must be finite"));
            }
            Ok(())
        }
        PredicateExpr::PredicateGte { key, min }
        | PredicateExpr::ScoreGte { key, min }
        | PredicateExpr::ConfidenceGte { key, min } => validate_key_bound(path, key, *min),
        PredicateExpr::PredicateLte { key, max } | PredicateExpr::ScoreLte { key, max } => {
            validate_key_bound(path, key, *max)
        }
        PredicateExpr::ChoiceIn { key, allowed } => {
            if key.is_empty() || allowed.is_empty() {
                return Err(invalid(path, "key and allowed values must not be empty"));
            }
            Ok(())
        }
        PredicateExpr::LocalValid => Ok(()),
        PredicateExpr::And(items) | PredicateExpr::Or(items) => {
            if items.is_empty() {
                return Err(invalid(path, "and/or needs at least one operand"));
            }
            for item in items {
                validate_predicate(item, path, depth + 1)?;
            }
            Ok(())
        }
    }
}

fn is_valid_positive(value: f64) -> bool {
    value.is_finite() && value > 0.0
}

fn is_valid_decay_bounds(stale_below: f64, aging_below: f64) -> bool {
    is_unit_prob(aging_below) && is_unit_prob(stale_below) && stale_below <= aging_below
}

impl HygienePolicy {
    /// Check ranges and finiteness.
    ///
    /// # Errors
    /// [`PolicyError`] on the first violation.
    pub fn validate(&self) -> Result<(), PolicyError> {
        self.validate_cognitive()?;
        self.validate_half_lives()?;
        self.validate_retention_params()
    }

    fn validate_half_lives(&self) -> Result<(), PolicyError> {
        for (class, days) in &self.half_life_days {
            if class.is_empty() || !is_valid_positive(*days) {
                return Err(invalid(
                    format!("hygiene.half_life_days.{class}"),
                    "class must be named and half-life finite and positive",
                ));
            }
        }
        Ok(())
    }

    fn validate_retention_params(&self) -> Result<(), PolicyError> {
        if !self.reinforcement_multiplier.is_finite() || self.reinforcement_multiplier < 1.0 {
            return Err(invalid(
                "hygiene.reinforcement_multiplier",
                "must be finite and at least 1",
            ));
        }
        if !is_valid_non_neg(self.grace_days) {
            return Err(invalid(
                "hygiene.grace_days",
                "must be finite and non-negative",
            ));
        }
        if !is_valid_decay_bounds(self.stale_below, self.aging_below) {
            return Err(invalid(
                "hygiene",
                "need 0 <= stale_below <= aging_below <= 1 (finite)",
            ));
        }
        Ok(())
    }

    fn validate_cognitive(&self) -> Result<(), PolicyError> {
        let c = self.cognitive;
        for (name, value) in [
            ("biased_dominant_share", c.biased_dominant_share),
            ("focused_max_modularity", c.focused_max_modularity),
            ("dispersed_min_modularity", c.dispersed_min_modularity),
        ] {
            if !is_unit_prob(value) {
                return Err(invalid(
                    format!("hygiene.cognitive.{name}"),
                    "must be finite within 0..=1",
                ));
            }
        }
        if !c.biased_max_entropy.is_finite() || !(0.0..=2.0).contains(&c.biased_max_entropy) {
            return Err(invalid(
                "hygiene.cognitive.biased_max_entropy",
                "must be finite within 0..=2",
            ));
        }
        if c.focused_max_modularity > c.dispersed_min_modularity {
            return Err(invalid(
                "hygiene.cognitive",
                "focused_max_modularity must not exceed dispersed_min_modularity",
            ));
        }
        Ok(())
    }
}

impl ProvidersPolicy {
    /// Ensure every reference is symbolic.
    ///
    /// # Errors
    /// [`PolicyError`] when a field is empty, an endpoint looks like a URL, or the key variable
    /// name is not an upper-case environment variable identifier.
    pub fn validate(&self) -> Result<(), PolicyError> {
        for (role, provider) in [
            ("local", &self.local),
            ("cloud", &self.cloud),
            ("judge", &self.judge),
            ("judge_secondary", &self.judge_secondary),
        ] {
            if let Some(p) = provider {
                validate_provider_ref(&format!("providers.{role}"), p)?;
            }
        }
        Ok(())
    }
}

fn validate_provider_ref(path: &str, provider: &ProviderRef) -> Result<(), PolicyError> {
    if !is_symbolic_id(&provider.kind) {
        return Err(invalid(
            format!("{path}.kind"),
            "must be a symbolic identifier",
        ));
    }
    if !is_symbolic_id(&provider.endpoint_ref) {
        return Err(invalid(
            format!("{path}.endpoint_ref"),
            "must be a symbolic name, not a URL",
        ));
    }
    if provider.model.trim().is_empty() {
        return Err(invalid(format!("{path}.model"), "must not be empty"));
    }
    validate_provider_pricing(path, provider)?;
    validate_provider_env(path, provider.api_key_env.as_deref())
}

fn validate_provider_pricing(path: &str, provider: &ProviderRef) -> Result<(), PolicyError> {
    for (field, rate) in [
        ("input_price_per_mtok", provider.input_price_per_mtok),
        ("output_price_per_mtok", provider.output_price_per_mtok),
    ] {
        if rate.is_some_and(|v| !is_valid_non_neg(v)) {
            return Err(invalid(
                format!("{path}.{field}"),
                "must be finite and non-negative",
            ));
        }
    }
    Ok(())
}

fn validate_provider_env(path: &str, api_key_env: Option<&str>) -> Result<(), PolicyError> {
    let Some(env) = api_key_env else {
        return Ok(());
    };
    let mut bytes = env.bytes();
    let valid_first = bytes
        .next()
        .is_some_and(|b| b.is_ascii_uppercase() || b == b'_');
    let valid_rest = bytes.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    if !(valid_first && valid_rest) {
        return Err(invalid(
            format!("{path}.api_key_env"),
            "must be an upper-case environment variable name",
        ));
    }
    Ok(())
}

impl GardenerPolicy {
    /// Validate every section.
    ///
    /// # Errors
    /// The first [`PolicyError`] found.
    pub fn validate(&self) -> Result<(), PolicyError> {
        self.dlp.validate()?;
        self.fsm.validate()?;
        self.hygiene.validate()?;
        self.providers.validate()
    }
}
