//! Declarative gardener policy (`2brain.gardener-policy/v1`).
//!
//! Everything vault-specific — phrases, regexes, stage prompts, thresholds, provider references —
//! is data parsed from YAML. The Rust defaults are generic and safe. Parsing fails closed:
//! unknown keys, invalid regexes, bad stage graphs, negative budgets and non-finite numbers are
//! errors, never silently repaired.

use std::collections::BTreeMap;

use regex_automata::meta::Regex;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use crate::policy_yaml::parse_policy_yaml;

use crate::dlp::DlpRoute;
use crate::fsm::{
    DecisionQuestion, DecisionQuestionKind, FsmError, PredicateExpr, StageRole, StageSpec,
    StageTransition, Target,
};

/// Policy schema identifier.
pub const POLICY_SCHEMA: &str = "2brain.gardener-policy/v1";

/// Maximum nesting depth of a gate expression.
pub(crate) const MAX_PREDICATE_DEPTH: usize = 16;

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

/// Default cap for multimodal attachments (15 MiB).
pub const DEFAULT_MAX_MEDIA_BYTES: usize = 15 * 1024 * 1024;
/// Hard ceiling for multimodal attachments (50 MiB).
pub const HARD_MAX_MEDIA_BYTES: usize = 50 * 1024 * 1024;

/// Default allowed MIME types for multimodal decision attachments.
#[must_use]
pub fn default_allowed_media_mimes() -> Vec<String> {
    [
        "image/png",
        "image/jpeg",
        "image/webp",
        "application/pdf",
        "audio/mpeg",
        "audio/wav",
        "audio/ogg",
        "video/mp4",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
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
    /// Fail-closed gate for multimodal cloud egress (text DLP cannot inspect binary media).
    pub allow_multimodal_cloud_egress: bool,
    /// Maximum allowed attachment size in bytes (`1..=50 MiB`).
    pub max_media_bytes: usize,
    /// Allowed lowercase MIME types for multimodal attachments.
    pub allowed_media_mimes: Vec<String>,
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
            allow_multimodal_cloud_egress: false,
            max_media_bytes: DEFAULT_MAX_MEDIA_BYTES,
            allowed_media_mimes: default_allowed_media_mimes(),
        }
    }
}

impl DlpPolicy {
    /// Fail-closed admission check for multimodal attachments before cloud/judge egress.
    ///
    /// # Errors
    /// Returns a machine-readable reason when the attachment violates DLP or media caps.
    pub fn admit_media(&self, route: DlpRoute, mime: &str, byte_len: usize) -> Result<(), String> {
        if route == DlpRoute::HardBlocked {
            return Err("multimodal attachment refused on hard-blocked note".to_owned());
        }
        if route == DlpRoute::CloudEligible && !self.allow_multimodal_cloud_egress {
            return Err("multimodal_cloud_egress_disabled_by_policy".to_owned());
        }
        if byte_len == 0 || byte_len > self.max_media_bytes {
            return Err(format!(
                "media byte length {byte_len} outside 1..={}",
                self.max_media_bytes
            ));
        }
        let norm_mime = mime.trim().to_ascii_lowercase();
        if !self
            .allowed_media_mimes
            .iter()
            .any(|m| m.eq_ignore_ascii_case(&norm_mime))
        {
            return Err(format!("disallowed media MIME '{mime}'"));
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
    /// Optional 2nd-axis confidence floor (`0..=1`); lower confidence parks in `Hold`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_confidence: Option<f64>,
    /// Optional competing-label spread floor (`0..=1`); narrower decision margin parks in `Hold`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_confidence_spread: Option<f64>,
}

impl Default for FsmThresholds {
    fn default() -> Self {
        Self {
            decision_go_min: 0.5,
            decision_skip_max: 0.2,
            min_confidence: None,
            min_confidence_spread: None,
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
                kind: DecisionQuestionKind::Score,
                invert: false,
                min_confidence: None,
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
}

fn default_biased_max_entropy() -> f64 {
    0.85
}

/// `InfraNodus`-style cognitive-state thresholds.
#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CognitiveStateThresholds {
    /// Largest-community node share at or above which the graph is `Biased`.
    pub biased_dominant_share: f64,
    /// Top-4 betweenness Shannon entropy (bits, `0..=2`) at or below which multi-cluster graphs count as `Biased`.
    #[serde(default = "default_biased_max_entropy")]
    pub biased_max_entropy: f64,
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
            biased_max_entropy: default_biased_max_entropy(),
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

/// Symbolic reference to a provider; never carries a credential value.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderRef {
    /// Provider protocol label (`openai-compatible`, `subq`, `gemini-decisions`, `anthropic`, etc.).
    pub kind: String,
    /// Symbolic endpoint name resolved by the adapter layer.
    pub endpoint_ref: String,
    /// Model identifier.
    pub model: String,
    /// Name of the environment variable holding the credential, if any.
    pub api_key_env: Option<String>,
    /// Optional input price in USD per 1M tokens for `max_cost_usd` accounting.
    pub input_price_per_mtok: Option<f64>,
    /// Optional output price in USD per 1M tokens for `max_cost_usd` accounting.
    pub output_price_per_mtok: Option<f64>,
}

impl ProviderRef {
    /// Estimate USD spend for a token count tuple; returns `0.0` when pricing is unset.
    #[must_use]
    #[expect(
        clippy::cast_precision_loss,
        reason = "token counts fit f64 cleanly for USD cost estimation"
    )]
    pub fn estimate_cost_usd(&self, input_tokens: u64, output_tokens: u64) -> f64 {
        let in_usd = self
            .input_price_per_mtok
            .map_or(0.0, |rate| (input_tokens as f64 / 1_000_000.0) * rate);
        let out_usd = self
            .output_price_per_mtok
            .map_or(0.0, |rate| (output_tokens as f64 / 1_000_000.0) * rate);
        in_usd + out_usd
    }
}

/// Providers per egress route.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProvidersPolicy {
    /// Provider for tier-2 (local-only) notes.
    pub local: Option<ProviderRef>,
    /// Provider for cloud-eligible notes.
    pub cloud: Option<ProviderRef>,
    /// Primary provider for judging.
    pub judge: Option<ProviderRef>,
    /// Optional cross-family secondary judge for gray-zone `Agreement Gate`.
    pub judge_secondary: Option<ProviderRef>,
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
