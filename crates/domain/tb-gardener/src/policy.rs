//! Declarative gardener policy (`2brain.gardener-policy/v1`).
//!
//! Everything vault-specific — phrases, regexes, stage prompts, thresholds, provider references —
//! is data parsed from YAML. The Rust defaults are generic and safe. Parsing fails closed:
//! unknown keys, invalid regexes, bad stage graphs, negative budgets and non-finite numbers are
//! errors, never silently repaired.

use std::collections::{BTreeMap, BTreeSet};

use regex_automata::meta::Regex;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use crate::policy_yaml::parse_policy_yaml;

use crate::fsm::{
    DecisionQuestion, FsmError, PredicateExpr, StageRole, StageSpec, StageTransition, Target,
    template_placeholders,
};

/// Policy schema identifier.
pub const POLICY_SCHEMA: &str = "2brain.gardener-policy/v1";

/// Maximum nesting depth of a gate expression.
pub(crate) const MAX_PREDICATE_DEPTH: usize = 16;
/// Maximum ordinal levels in a decision question.
const MAX_LEVELS: u32 = 1000;
/// Maximum generation attempts per stage.
const MAX_ATTEMPTS: u32 = 16;

/// Policy parse or validation failure.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PolicyError {
    /// The YAML text could not be parsed.
    #[error("invalid YAML: {0}")]
    Yaml(String),
    /// The `schema` key is absent or not [`POLICY_SCHEMA`].
    #[error("policy schema must be `{POLICY_SCHEMA}`, found `{found}`")]
    Schema {
        /// Value found (empty when missing).
        found: String,
    },
    /// A required key is missing.
    #[error("missing required field `{path}`")]
    MissingField {
        /// Dotted field path.
        path: String,
    },
    /// A value has the wrong YAML type.
    #[error("field `{path}` must be {expected}")]
    WrongType {
        /// Dotted field path.
        path: String,
        /// Expected type description.
        expected: &'static str,
    },
    /// A mapping contains a key the schema does not define.
    #[error("unknown key `{key}` under `{path}`")]
    UnknownKey {
        /// Dotted path of the parent mapping.
        path: String,
        /// Offending key.
        key: String,
    },
    /// A regex failed to compile.
    #[error("invalid regex #{index} in `{path}`: {message}")]
    Regex {
        /// Dotted field path.
        path: String,
        /// Index in the list.
        index: usize,
        /// Compiler message.
        message: String,
    },
    /// A semantic constraint was violated.
    #[error("invalid `{path}`: {reason}")]
    Invalid {
        /// Dotted field path.
        path: String,
        /// Human-readable reason.
        reason: String,
    },
}

pub(crate) fn invalid(path: impl Into<String>, reason: impl Into<String>) -> PolicyError {
    PolicyError::Invalid {
        path: path.into(),
        reason: reason.into(),
    }
}

fn is_unit_prob(value: f64) -> bool {
    value.is_finite() && (0.0..=1.0).contains(&value)
}

fn is_symbolic_id(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// Compile a regex for DLP use; rejects patterns that match the empty string.
///
/// # Errors
/// [`PolicyError::Regex`] on compile failure, [`PolicyError::Invalid`] for empty-matching patterns.
pub fn compile_regex(pattern: &str, path: &str, index: usize) -> Result<Regex, PolicyError> {
    let regex = Regex::new(pattern).map_err(|e| PolicyError::Regex {
        path: path.to_owned(),
        index,
        message: e.to_string(),
    })?;
    if regex.is_match("") {
        return Err(invalid(
            format!("{path}[{index}]"),
            "pattern matches the empty string",
        ));
    }
    Ok(regex)
}

/// Shannon-entropy secret scanner settings.
#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EntropyPolicy {
    /// Minimum bits per symbol to flag a token.
    pub threshold: f64,
    /// Minimum token length in bytes.
    pub min_len: usize,
}

impl Default for EntropyPolicy {
    fn default() -> Self {
        Self {
            threshold: 4.5,
            min_len: 32,
        }
    }
}

/// DLP rules.
#[derive(Clone, Debug, PartialEq)]
pub struct DlpPolicy {
    /// Tier-1 exact phrases (ASCII case-insensitive) → hard block.
    pub tier1_phrases: Vec<String>,
    /// Tier-1 regexes over note text and path → hard block.
    pub tier1_regexes: Vec<String>,
    /// Tier-2 exact phrases → local-only.
    pub tier2_phrases: Vec<String>,
    /// Tier-2 regexes over the note path → local-only.
    pub tier2_path_patterns: Vec<String>,
    /// Tier-2 regexes over note text → local-only.
    pub tier2_regexes: Vec<String>,
    /// Regexes whose matches are replaced with a marker in cloud payloads.
    pub redact_regexes: Vec<String>,
    /// High-entropy token scanner.
    pub entropy: EntropyPolicy,
}

impl Default for DlpPolicy {
    fn default() -> Self {
        Self {
            tier1_phrases: Vec::new(),
            tier1_regexes: vec![
                r"-----BEGIN [A-Z ]*PRIVATE KEY-----".to_owned(),
                r"(?-u:\b)AKIA[0-9A-Z]{16}(?-u:\b)".to_owned(),
                r"(?-u:\b)gh[pousr]_[A-Za-z0-9]{36,}(?-u:\b)".to_owned(),
                r"(?-u:\b)sk-[A-Za-z0-9_-]{20,}".to_owned(),
                r"(?-u:\b)xox[abprs]-[A-Za-z0-9-]{10,}".to_owned(),
            ],
            tier2_phrases: Vec::new(),
            tier2_path_patterns: vec![r"(?i-u)(^|/)(private|secrets?)/".to_owned()],
            tier2_regexes: Vec::new(),
            redact_regexes: vec![r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}".to_owned()],
            entropy: EntropyPolicy::default(),
        }
    }
}

impl DlpPolicy {
    /// Check phrases and entropy settings without compiling regexes.
    ///
    /// # Errors
    /// [`PolicyError`] on the first violation.
    pub(crate) fn validate_non_regex(&self) -> Result<(), PolicyError> {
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
        let entropy = self.entropy;
        if !entropy.threshold.is_finite() || entropy.threshold <= 0.0 || entropy.threshold > 8.0 {
            return Err(invalid("dlp.entropy.threshold", "must be finite in (0, 8]"));
        }
        if entropy.min_len == 0 {
            return Err(invalid("dlp.entropy.min_len", "must be at least 1"));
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

/// Decision thresholds on the normalized `0..=1` ordinal fraction.
#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FsmThresholds {
    /// Every question at or above this fraction → proceed.
    pub decision_go_min: f64,
    /// Every question at or below this fraction → skip.
    pub decision_skip_max: f64,
}

impl Default for FsmThresholds {
    fn default() -> Self {
        Self {
            decision_go_min: 0.5,
            decision_skip_max: 0.2,
        }
    }
}

/// Token, cost and retry caps for one note.
#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FsmBudget {
    /// Hard cap on tokens per note.
    pub max_tokens_per_note: u64,
    /// Hard cap on cost in USD per note.
    pub max_cost_usd: f64,
    /// Generations allowed per stage (including the first).
    pub max_generation_attempts: u32,
}

impl Default for FsmBudget {
    fn default() -> Self {
        Self {
            max_tokens_per_note: 32_000,
            max_cost_usd: 0.50,
            max_generation_attempts: 2,
        }
    }
}

static DEFAULT_TRANSITION: StageTransition = StageTransition {
    on_pass: Target::Ready,
    on_fail: Target::Hold,
    on_skip: Target::Skip,
};

/// Stage graph, thresholds and budgets for the meta-prompt FSM.
#[derive(Clone, Debug, PartialEq)]
pub struct FsmPolicy {
    /// First stage entered after DLP.
    pub entry_stage: String,
    /// Stage definitions keyed by id.
    pub stages: BTreeMap<String, StageSpec>,
    /// Per-stage routing; stages without an entry use the default routing.
    pub transitions: BTreeMap<String, StageTransition>,
    /// Calibrated decision thresholds.
    pub thresholds: FsmThresholds,
    /// Token/cost/retry caps.
    pub budget: FsmBudget,
}

impl Default for FsmPolicy {
    fn default() -> Self {
        let id = "refine".to_owned();
        let spec = StageSpec {
            id: id.clone(),
            role: StageRole::Generate,
            prompt_template: "Refine the knowledge-base note below. Preserve facts and links; \
                              return the full improved note.\n\nPath: {{path}}\n\n{{body}}"
                .to_owned(),
            decision_questions: vec![DecisionQuestion {
                key: "needs_improvement".to_owned(),
                prompt: "Would restructuring or clarifying this note make it clearly more useful?"
                    .to_owned(),
                levels: 5,
            }],
            gate_expr: PredicateExpr::And(vec![
                PredicateExpr::LocalValid,
                PredicateExpr::AllPredicatesGte(0.7),
            ]),
        };
        Self {
            entry_stage: id.clone(),
            stages: BTreeMap::from([(id, spec)]),
            transitions: BTreeMap::new(),
            thresholds: FsmThresholds::default(),
            budget: FsmBudget::default(),
        }
    }
}

impl FsmPolicy {
    /// Look up a stage.
    ///
    /// # Errors
    /// [`FsmError::UnknownStage`] when absent.
    pub fn stage(&self, id: &str) -> Result<&StageSpec, FsmError> {
        self.stages
            .get(id)
            .ok_or_else(|| FsmError::UnknownStage(id.to_owned()))
    }

    /// Routing for a stage (default routing when none is declared).
    #[must_use]
    pub fn transition(&self, id: &str) -> &StageTransition {
        self.transitions.get(id).unwrap_or(&DEFAULT_TRANSITION)
    }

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
        self.validate_budget()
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
                if let Target::Stage(next) = target
                    && !self.stages.contains_key(next)
                {
                    return Err(invalid(
                        format!("fsm.transitions.{from}.{name}"),
                        format!("unknown target stage `{next}`"),
                    ));
                }
            }
        }
        Ok(())
    }

    fn validate_budget(&self) -> Result<(), PolicyError> {
        let b = self.budget;
        if !b.max_cost_usd.is_finite() || b.max_cost_usd < 0.0 {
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

fn validate_stage(key: &str, spec: &StageSpec) -> Result<(), PolicyError> {
    let path = format!("fsm.stages.{key}");
    if key.is_empty() || spec.id.is_empty() {
        return Err(invalid(path, "stage id must not be empty"));
    }
    if spec.id != key {
        return Err(invalid(path, "stage id does not match its map key"));
    }
    if !key
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        return Err(invalid(path, "stage id may only use [A-Za-z0-9_.-]"));
    }
    if matches!(key, "ready" | "hold" | "skip") {
        return Err(invalid(path, "stage id collides with a reserved target"));
    }
    template_placeholders(&spec.prompt_template)
        .map_err(|e| invalid(format!("{path}.prompt_template"), e.to_string()))?;
    if spec.role == StageRole::Gate && spec.decision_questions.is_empty() {
        return Err(invalid(
            path,
            "gate stages need at least one decision question",
        ));
    }
    let mut keys = BTreeSet::new();
    for (index, question) in spec.decision_questions.iter().enumerate() {
        let qpath = format!("{path}.decision_questions[{index}]");
        if question.key.is_empty() || question.prompt.trim().is_empty() {
            return Err(invalid(qpath, "key and prompt must not be empty"));
        }
        if !keys.insert(question.key.as_str()) {
            return Err(invalid(qpath, "duplicate question key"));
        }
        if !(2..=MAX_LEVELS).contains(&question.levels) {
            return Err(invalid(
                qpath,
                format!("levels must be within 2..={MAX_LEVELS}"),
            ));
        }
    }
    validate_predicate(&spec.gate_expr, &format!("{path}.gate"), 0)
}

fn validate_predicate(expr: &PredicateExpr, path: &str, depth: usize) -> Result<(), PolicyError> {
    if depth > MAX_PREDICATE_DEPTH {
        return Err(invalid(path, "gate expression nests too deeply"));
    }
    let finite = |value: f64| -> Result<(), PolicyError> {
        if value.is_finite() {
            Ok(())
        } else {
            Err(invalid(path, "threshold must be finite"))
        }
    };
    match expr {
        PredicateExpr::AllPredicatesGte(min) => finite(*min),
        PredicateExpr::PredicateGte { key, min } | PredicateExpr::ScoreGte { key, min } => {
            if key.is_empty() {
                return Err(invalid(path, "key must not be empty"));
            }
            finite(*min)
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

/// `InfraNodus`-style cognitive-state thresholds.
#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CognitiveStateThresholds {
    /// Largest-community node share at or above which the graph is `Biased`.
    pub biased_dominant_share: f64,
    /// Modularity below this is `Focused`.
    pub focused_max_modularity: f64,
    /// Modularity at or above this is `Dispersed`.
    pub dispersed_min_modularity: f64,
    /// Graphs smaller than this report insufficient data.
    pub min_nodes: usize,
    /// Cap on locators attached to each recommendation.
    pub max_targets_per_action: usize,
}

impl Default for CognitiveStateThresholds {
    fn default() -> Self {
        Self {
            biased_dominant_share: 0.6,
            focused_max_modularity: 0.4,
            dispersed_min_modularity: 0.65,
            min_nodes: 8,
            max_targets_per_action: 5,
        }
    }
}

/// Freshness decay and cognitive hygiene settings.
#[derive(Clone, Debug, PartialEq)]
pub struct HygienePolicy {
    /// Cognitive-state classification thresholds.
    pub cognitive: CognitiveStateThresholds,
    /// Base half-life in days per freshness class; classes absent here never decay.
    pub half_life_days: BTreeMap<String, f64>,
    /// Per-reinforcement multiplier applied to the half-life (`>= 1`).
    pub reinforcement_multiplier: f64,
    /// Notes younger than this are always current.
    pub grace_days: f64,
    /// Retention below this is `Aging`.
    pub aging_below: f64,
    /// Retention below this is `Stale`.
    pub stale_below: f64,
}

impl Default for HygienePolicy {
    fn default() -> Self {
        Self {
            cognitive: CognitiveStateThresholds::default(),
            half_life_days: BTreeMap::from([
                ("transient".to_owned(), 14.0),
                ("volatile".to_owned(), 90.0),
            ]),
            reinforcement_multiplier: 1.5,
            grace_days: 7.0,
            aging_below: 0.5,
            stale_below: 0.25,
        }
    }
}

impl HygienePolicy {
    /// Check ranges and finiteness.
    ///
    /// # Errors
    /// [`PolicyError`] on the first violation.
    pub fn validate(&self) -> Result<(), PolicyError> {
        self.validate_cognitive()?;
        for (class, days) in &self.half_life_days {
            if class.is_empty() || !days.is_finite() || *days <= 0.0 {
                return Err(invalid(
                    format!("hygiene.half_life_days.{class}"),
                    "class must be named and half-life finite and positive",
                ));
            }
        }
        if !self.reinforcement_multiplier.is_finite() || self.reinforcement_multiplier < 1.0 {
            return Err(invalid(
                "hygiene.reinforcement_multiplier",
                "must be finite and at least 1",
            ));
        }
        if !self.grace_days.is_finite() || self.grace_days < 0.0 {
            return Err(invalid(
                "hygiene.grace_days",
                "must be finite and non-negative",
            ));
        }
        let decay_ok = is_unit_prob(self.aging_below)
            && is_unit_prob(self.stale_below)
            && self.stale_below <= self.aging_below;
        if !decay_ok {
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
        if c.focused_max_modularity > c.dispersed_min_modularity {
            return Err(invalid(
                "hygiene.cognitive",
                "focused_max_modularity must not exceed dispersed_min_modularity",
            ));
        }
        Ok(())
    }
}

/// Symbolic reference to a provider; never carries a credential value.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProviderRef {
    /// Provider protocol label (for example `openai-compatible`).
    pub kind: String,
    /// Symbolic endpoint name resolved by the adapter layer.
    pub endpoint_ref: String,
    /// Model identifier.
    pub model: String,
    /// Name of the environment variable holding the credential, if any.
    pub api_key_env: Option<String>,
}

/// Providers per egress route.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProvidersPolicy {
    /// Provider for tier-2 (local-only) notes.
    pub local: Option<ProviderRef>,
    /// Provider for cloud-eligible notes.
    pub cloud: Option<ProviderRef>,
    /// Provider for judging.
    pub judge: Option<ProviderRef>,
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
    if let Some(env) = &provider.api_key_env {
        let mut bytes = env.bytes();
        let valid_env = bytes
            .next()
            .is_some_and(|b| b.is_ascii_uppercase() || b == b'_')
            && bytes.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
        if !valid_env {
            return Err(invalid(
                format!("{path}.api_key_env"),
                "must be an upper-case environment variable name",
            ));
        }
    }
    Ok(())
}

/// Complete gardener policy.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GardenerPolicy {
    /// DLP rules.
    pub dlp: DlpPolicy,
    /// Meta-prompt FSM.
    pub fsm: FsmPolicy,
    /// Freshness and cognitive hygiene.
    pub hygiene: HygienePolicy,
    /// Provider references.
    pub providers: ProvidersPolicy,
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
