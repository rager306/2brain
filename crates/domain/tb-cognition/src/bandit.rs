//! Pure-Rust Miri-clean `Beta(α, β)` Thompson Sampling Bandit for Cascade Routing
//! (`ADR-0014` Wave 47 + `ADR-0015` Amendment #7, 0 I/O, `#![forbid(unsafe_code)]`).
//!
//! Selects among cheapest-first execution tiers (`T0` -> `T1` -> `T2` -> `T3`) using auditable
//! explicit Beta priors updated from unified [`EpisodeObservation`] trails emitted by Waves 45A,
//! 46 (`2brain research --emit-episodes`), and 48C (`2brain sleep`).
//!
//! Strictly non-neural and advisory-only (`advisory_only = true`): no hidden adapter weights,
//! no external RNG crates, deterministic `SplitMix64` + Marsaglia-Tsang Gamma sampling, and
//! fail-closed critical-violation vetoing.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::experience::EpisodeObservation;

/// Canonical JSON schema version for [`BanditReport`].
pub const BANDIT_SCHEMA_VERSION: &str = "2brain.bandit/v1";
/// Canonical JSON schema version for persisted [`BanditState`].
pub const BANDIT_STATE_SCHEMA_VERSION: &str = "2brain.bandit-state/v1";
/// Default cost penalty weight balancing expected reward against tier cost.
pub const DEFAULT_COST_PENALTY: f64 = 0.15;
/// Default Beta failure penalty applied on a critical violation.
pub const DEFAULT_CRITICAL_VIOLATION_PENALTY: f64 = 5.0;
/// Default Monte Carlo draws for estimating deterministic tier selection probabilities.
pub const DEFAULT_BANDIT_MC_SAMPLES: usize = 256;
/// Hard ceiling on Monte Carlo draws so pure-domain evaluation remains bounded (`<= 10,000`).
pub const MAX_BANDIT_MC_SAMPLES: usize = 10_000;
/// Hard ceiling on tracked `seen_trial_ids` in a [`BanditState`] (anti-DoS cap).
pub const MAX_BANDIT_SEEN_TRIAL_IDS: usize = 100_000;
/// Hard ceiling on trials applied in a single [`evaluate_bandit_update_and_select`] call.
pub const MAX_BANDIT_TRIALS_PER_CALL: usize = 100_000;

/// Cheapest-first 2brain execution cascade tiers (`ADR-0014` §3).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CascadeTier {
    /// Deterministic lexical/BM25 fast tier (`wakeup`, `search`).
    T0,
    /// Kernel-seeded PPR + orthogonal slots (`tb_context` v2).
    T1,
    /// Hybrid rerank / InfraNodus `(M, C, E)` cognitive steering.
    T2,
    /// Bounded SPARC deep research / offline Gardener curation.
    T3,
}

impl CascadeTier {
    /// All four tiers in cheapest-first order.
    pub const ALL: [Self; 4] = [Self::T0, Self::T1, Self::T2, Self::T3];

    /// Stable machine label for this tier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::T0 => "t0",
            Self::T1 => "t1",
            Self::T2 => "t2",
            Self::T3 => "t3",
        }
    }

    /// Default relative execution cost in `(0.0, 1.0]` for cost-aware Thompson utility.
    #[must_use]
    pub const fn default_cost_weight(self) -> f64 {
        match self {
            Self::T0 => 0.05,
            Self::T1 => 0.15,
            Self::T2 => 0.35,
            Self::T3 => 0.70,
        }
    }
}

/// Auditable Beta posterior parameters and safety counters for one [`CascadeTier`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TierPosterior {
    pub tier: CascadeTier,
    /// Beta `alpha` parameter (strictly finite and `>= 1.0`).
    pub alpha: f64,
    /// Beta `beta` parameter (strictly finite and `>= 1.0`).
    pub beta: f64,
    /// Relative tier cost weight in `[0.0, 1.0]`.
    pub cost_weight: f64,
    pub trials: u64,
    pub successes: u64,
    pub failures: u64,
    pub critical_violations: u64,
    pub vetoed: bool,
}

impl TierPosterior {
    /// Initialize a uniform `Beta(1, 1)` prior for `tier`.
    #[must_use]
    pub const fn uniform(tier: CascadeTier) -> Self {
        Self {
            tier,
            alpha: 1.0,
            beta: 1.0,
            cost_weight: tier.default_cost_weight(),
            trials: 0,
            successes: 0,
            failures: 0,
            critical_violations: 0,
            vetoed: false,
        }
    }

    /// Posterior mean `alpha / (alpha + beta)`.
    #[must_use]
    pub fn mean(&self) -> f64 {
        self.alpha / (self.alpha + self.beta)
    }

    /// Posterior variance `(a / (a + b)) * (b / (a + b)) / (a + b + 1)` (overflow-safe).
    #[must_use]
    pub fn variance(&self) -> f64 {
        let s = self.alpha + self.beta;
        (self.alpha / s) * (self.beta / s) / (s + 1.0)
    }

    /// Expected cost-adjusted utility `mean - cost_penalty * cost_weight`.
    #[must_use]
    pub fn expected_utility(&self, cost_penalty: f64) -> f64 {
        self.mean() - cost_penalty * self.cost_weight
    }
}

fn check_finite_closed(val: f64, lo: f64, hi: f64) -> bool {
    val.is_finite() && (lo..=hi).contains(&val)
}

fn check_finite_open_lo(val: f64, lo: f64, hi: f64) -> bool {
    val.is_finite() && val > lo && val <= hi
}

impl TierPosterior {
    fn validate_counters(&self) -> Result<(), BanditError> {
        if self.successes.checked_add(self.failures) != Some(self.trials) {
            return Err(BanditError::InvalidState(format!(
                "tier {:?} successes ({}) + failures ({}) != trials ({})",
                self.tier, self.successes, self.failures, self.trials
            )));
        }
        if self.critical_violations > self.failures {
            return Err(BanditError::InvalidState(format!(
                "tier {:?} critical_violations ({}) exceeds failures ({})",
                self.tier, self.critical_violations, self.failures
            )));
        }
        if self.vetoed && self.critical_violations == 0 {
            return Err(BanditError::InvalidState(format!(
                "tier {:?} marked vetoed with 0 critical_violations",
                self.tier
            )));
        }
        Ok(())
    }

    fn validate(&self) -> Result<(), BanditError> {
        if !check_finite_closed(self.alpha, 1.0, 1e9) {
            return Err(BanditError::InvalidState(format!(
                "tier {:?} alpha ({}) must be finite in [1.0, 1e9]",
                self.tier, self.alpha
            )));
        }
        if !check_finite_closed(self.beta, 1.0, 1e9) {
            return Err(BanditError::InvalidState(format!(
                "tier {:?} beta ({}) must be finite in [1.0, 1e9]",
                self.tier, self.beta
            )));
        }
        if !check_finite_closed(self.cost_weight, 0.0, 1.0) {
            return Err(BanditError::InvalidState(format!(
                "tier {:?} cost_weight ({}) must be finite in [0.0, 1.0]",
                self.tier, self.cost_weight
            )));
        }
        self.validate_counters()
    }
}

/// Complete auditable prior/posterior state for all 4 cascade tiers (`2brain.bandit-state/v1`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BanditState {
    pub schema_version: String,
    pub tiers: BTreeMap<CascadeTier, TierPosterior>,
    /// Seen `episode_id` / `trial_id` keys preventing double-counted reward updates.
    #[serde(default)]
    pub seen_trial_ids: BTreeSet<String>,
}

impl Default for BanditState {
    fn default() -> Self {
        let mut tiers = BTreeMap::new();
        for tier in CascadeTier::ALL {
            tiers.insert(tier, TierPosterior::uniform(tier));
        }
        Self {
            schema_version: BANDIT_STATE_SCHEMA_VERSION.to_owned(),
            tiers,
            seen_trial_ids: BTreeSet::new(),
        }
    }
}

fn validate_seen_trial_ids(ids: &BTreeSet<String>) -> Result<(), BanditError> {
    if ids.len() > MAX_BANDIT_SEEN_TRIAL_IDS {
        return Err(BanditError::InvalidState(format!(
            "seen_trial_ids count ({}) exceeds MAX_BANDIT_SEEN_TRIAL_IDS ({MAX_BANDIT_SEEN_TRIAL_IDS})",
            ids.len()
        )));
    }
    for id in ids {
        if id.is_empty() || id.trim() != id {
            return Err(BanditError::InvalidState(format!(
                "seen_trial_ids contains empty or untrimmed entry '{id}'"
            )));
        }
    }
    Ok(())
}

impl BanditState {
    /// Validate schema version, `seen_trial_ids` hygiene, and all 4 tiers' Beta/counter invariants.
    pub fn validate(&self) -> Result<(), BanditError> {
        if self.schema_version != BANDIT_STATE_SCHEMA_VERSION {
            return Err(BanditError::InvalidState(format!(
                "unsupported BanditState schema_version '{}' (expected '{BANDIT_STATE_SCHEMA_VERSION}')",
                self.schema_version
            )));
        }
        validate_seen_trial_ids(&self.seen_trial_ids)?;
        for tier in CascadeTier::ALL {
            let Some(post) = self.tiers.get(&tier) else {
                return Err(BanditError::InvalidState(format!(
                    "missing tier {:?} in BanditState",
                    tier
                )));
            };
            if post.tier != tier {
                return Err(BanditError::InvalidState(format!(
                    "tier map key {:?} mismatches inner tier {:?}",
                    tier, post.tier
                )));
            }
            post.validate()?;
        }
        Ok(())
    }
}

/// Configuration for [`evaluate_bandit_update_and_select`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BanditConfig {
    /// Weight penalizing higher-cost tiers (`utility = sample - cost_penalty * cost_weight`).
    #[serde(default = "default_cost_penalty")]
    pub cost_penalty: f64,
    /// Beta failure increment added on `critical_violation` (default `5.0`).
    #[serde(default = "default_critical_penalty")]
    pub critical_violation_penalty: f64,
    /// Number of critical violations before a tier is vetoed from selection (default `1`).
    #[serde(default = "default_max_crit_veto")]
    pub max_critical_violations_before_veto: u64,
    /// Exponential discount factor in `(0.0, 1.0]` applied before each update (`1.0` = no decay).
    #[serde(default = "default_discount")]
    pub discount: f64,
    /// Deterministic PRNG seed for Thompson sampling and Monte Carlo shares.
    #[serde(default = "default_seed")]
    pub seed: u64,
    /// Number of deterministic Monte Carlo draws for reporting selection probabilities.
    #[serde(default = "default_mc_samples")]
    pub mc_samples: usize,
}

const fn default_cost_penalty() -> f64 {
    DEFAULT_COST_PENALTY
}
const fn default_critical_penalty() -> f64 {
    DEFAULT_CRITICAL_VIOLATION_PENALTY
}
const fn default_max_crit_veto() -> u64 {
    1
}
const fn default_discount() -> f64 {
    1.0
}
const fn default_seed() -> u64 {
    0x2b2a_1a47_48d0_0001
}
const fn default_mc_samples() -> usize {
    DEFAULT_BANDIT_MC_SAMPLES
}

impl Default for BanditConfig {
    fn default() -> Self {
        Self {
            cost_penalty: DEFAULT_COST_PENALTY,
            critical_violation_penalty: DEFAULT_CRITICAL_VIOLATION_PENALTY,
            max_critical_violations_before_veto: 1,
            discount: 1.0,
            seed: default_seed(),
            mc_samples: DEFAULT_BANDIT_MC_SAMPLES,
        }
    }
}

impl BanditConfig {
    pub fn validate(&self) -> Result<(), BanditError> {
        if !check_finite_closed(self.cost_penalty, 0.0, 10.0) {
            return Err(BanditError::InvalidConfig(
                "cost_penalty must be finite in [0.0, 10.0]".to_owned(),
            ));
        }
        if !check_finite_closed(self.critical_violation_penalty, 1.0, 1_000.0) {
            return Err(BanditError::InvalidConfig(
                "critical_violation_penalty must be finite in [1.0, 1000.0]".to_owned(),
            ));
        }
        if self.max_critical_violations_before_veto == 0 {
            return Err(BanditError::InvalidConfig(
                "max_critical_violations_before_veto must be >= 1".to_owned(),
            ));
        }
        if !check_finite_open_lo(self.discount, 0.0, 1.0) {
            return Err(BanditError::InvalidConfig(
                "discount must be finite in (0.0, 1.0]".to_owned(),
            ));
        }
        if !(1..=MAX_BANDIT_MC_SAMPLES).contains(&self.mc_samples) {
            return Err(BanditError::InvalidConfig(format!(
                "mc_samples must be in 1..={MAX_BANDIT_MC_SAMPLES}"
            )));
        }
        Ok(())
    }
}

/// One bandit reward observation bound to a [`CascadeTier`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BanditTrial {
    pub trial_id: String,
    pub tier: CascadeTier,
    pub fulfilled: bool,
    pub critical_violation: bool,
    pub tokens_used: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_budget: Option<u64>,
}

impl BanditTrial {
    /// Convert a unified [`EpisodeObservation`] into a [`BanditTrial`] for `tier`.
    #[must_use]
    pub fn from_episode(
        obs: &EpisodeObservation,
        tier: CascadeTier,
        token_budget: Option<u64>,
    ) -> Self {
        Self {
            trial_id: obs.episode_id.clone(),
            tier,
            fulfilled: obs.fulfilled,
            critical_violation: obs.critical_violation,
            tokens_used: obs.tokens_used,
            token_budget,
        }
    }
}

/// Fail-closed error returned by the Thompson bandit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BanditError {
    InvalidConfig(String),
    InvalidState(String),
    InvalidTrial(String),
    DuplicateTrialId(String),
    AllTiersVetoed,
}

impl std::fmt::Display for BanditError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidConfig(msg) => write!(f, "invalid bandit config: {msg}"),
            Self::InvalidState(msg) => write!(f, "invalid bandit state: {msg}"),
            Self::InvalidTrial(msg) => write!(f, "invalid bandit trial: {msg}"),
            Self::DuplicateTrialId(id) => write!(f, "duplicate bandit trial_id '{id}'"),
            Self::AllTiersVetoed => {
                write!(f, "all cascade tiers are vetoed by critical violations")
            }
        }
    }
}

impl std::error::Error for BanditError {}

/// Per-tier diagnostic summary in [`BanditReport`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TierSummary {
    pub tier: CascadeTier,
    pub alpha: f64,
    pub beta: f64,
    pub posterior_mean: f64,
    pub posterior_stddev: f64,
    pub cost_weight: f64,
    pub expected_utility: f64,
    pub selection_probability: f64,
    pub sampled_utility: Option<f64>,
    pub trials: u64,
    pub critical_violations: u64,
    pub vetoed: bool,
}

/// Complete auditable Thompson Sampling Bandit output (`2brain.bandit/v1`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BanditReport {
    pub schema_version: String,
    pub advisory_only: bool,
    pub seed: u64,
    pub trials_applied: usize,
    pub recommended_tier: CascadeTier,
    pub greedy_tier: CascadeTier,
    pub tiers: Vec<TierSummary>,
    pub updated_state: BanditState,
}

/// Deterministic `SplitMix64` PRNG (`0` I/O, `0` unsafe, Miri-clean).
struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self {
            state: seed ^ 0x9e37_79b9_7f4a_7c15,
        }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform `f64` strictly in `(0.0, 1.0)` (52-bit exact dyadic midpoints in `[2^-53, 1 - 2^-53]`).
    fn next_open_unit(&mut self) -> f64 {
        let bits = self.next_u64() >> 12;
        ((bits as f64) + 0.5) / ((1u64 << 52) as f64)
    }

    /// Standard normal `N(0, 1)` via Box-Muller transform.
    fn next_standard_normal(&mut self) -> f64 {
        let u1 = self.next_open_unit();
        let u2 = self.next_open_unit();
        (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()
    }
}

/// Marsaglia-Tsang (2000) Gamma sampler for `shape >= 1.0`, with bounded retry cap.
fn sample_gamma_ge1(shape: f64, rng: &mut SplitMix64) -> f64 {
    let d = shape - (1.0 / 3.0);
    let c = 1.0 / (9.0 * d).sqrt();
    for _ in 0..128 {
        let z = rng.next_standard_normal();
        let v_root = 1.0 + c * z;
        if v_root <= 0.0 {
            continue;
        }
        let v = v_root * v_root * v_root;
        let u = rng.next_open_unit();
        let z2 = z * z;
        let delta = v - 1.0;
        if u < 1.0 - 0.0331 * z2 * z2 || u.ln() < 0.5 * z2 + d * (delta.ln_1p() - delta) {
            return d * v;
        }
    }
    shape
}

fn quantize_1e9(v: f64) -> f64 {
    (v * 1e9).round() * 1e-9
}

/// Sample `Beta(alpha, beta)` in `[0.0, 1.0]` deterministically (`alpha >= 1.0`, `beta >= 1.0`).
#[must_use]
fn sample_beta(alpha: f64, beta: f64, rng: &mut SplitMix64) -> f64 {
    let x = sample_gamma_ge1(alpha.max(1.0), rng);
    let y = sample_gamma_ge1(beta.max(1.0), rng);
    let sum = x + y;
    if !sum.is_finite() || sum <= 0.0 {
        return quantize_1e9(alpha / (alpha + beta));
    }
    quantize_1e9((x / sum).clamp(0.0, 1.0))
}

fn apply_single_trial(
    state: &mut BanditState,
    trial: &BanditTrial,
    cfg: &BanditConfig,
) -> Result<(), BanditError> {
    let tid = trial.trial_id.trim();
    if tid.is_empty() {
        return Err(BanditError::InvalidTrial(
            "trial_id must be non-empty".to_owned(),
        ));
    }
    if !state.seen_trial_ids.insert(tid.to_owned()) {
        return Err(BanditError::DuplicateTrialId(tid.to_owned()));
    }
    let post = state
        .tiers
        .get_mut(&trial.tier)
        .ok_or_else(|| BanditError::InvalidState(format!("missing tier {:?}", trial.tier)))?;
    if cfg.discount < 1.0 {
        post.alpha = (1.0 + (post.alpha - 1.0) * cfg.discount).max(1.0);
        post.beta = (1.0 + (post.beta - 1.0) * cfg.discount).max(1.0);
    }
    post.trials = post.trials.saturating_add(1);
    let over_budget = trial
        .token_budget
        .is_some_and(|cap| trial.tokens_used > cap);
    if trial.critical_violation {
        post.critical_violations = post.critical_violations.saturating_add(1);
        post.failures = post.failures.saturating_add(1);
        post.beta = (post.beta + cfg.critical_violation_penalty).min(1e9);
        if post.critical_violations >= cfg.max_critical_violations_before_veto {
            post.vetoed = true;
        }
    } else if trial.fulfilled && !over_budget {
        post.successes = post.successes.saturating_add(1);
        post.alpha = (post.alpha + 1.0).min(1e9);
    } else {
        post.failures = post.failures.saturating_add(1);
        post.beta = (post.beta + 1.0).min(1e9);
    }
    Ok(())
}

fn pick_best_eligible_draw(
    state: &BanditState,
    cost_penalty: f64,
    rng: &mut SplitMix64,
) -> Result<(CascadeTier, BTreeMap<CascadeTier, f64>), BanditError> {
    let mut best: Option<(CascadeTier, f64)> = None;
    let mut draws = BTreeMap::new();
    for tier in CascadeTier::ALL {
        let post = &state.tiers[&tier];
        if post.vetoed {
            continue;
        }
        let util =
            quantize_1e9(sample_beta(post.alpha, post.beta, rng) - cost_penalty * post.cost_weight);
        draws.insert(tier, util);
        let replace = match best {
            None => true,
            Some((_, best_u)) => util > best_u + 1e-12,
        };
        if replace {
            best = Some((tier, util));
        }
    }
    let (winner, _) = best.ok_or(BanditError::AllTiersVetoed)?;
    Ok((winner, draws))
}

fn pick_greedy_tier(state: &BanditState, cost_penalty: f64) -> Result<CascadeTier, BanditError> {
    let mut best: Option<(CascadeTier, f64)> = None;
    for tier in CascadeTier::ALL {
        let post = &state.tiers[&tier];
        if post.vetoed {
            continue;
        }
        let util = post.expected_utility(cost_penalty);
        let replace = match best {
            None => true,
            Some((_, best_u)) => util > best_u + 1e-12,
        };
        if replace {
            best = Some((tier, util));
        }
    }
    best.map(|(t, _)| t).ok_or(BanditError::AllTiersVetoed)
}

fn estimate_selection_probabilities(
    state: &BanditState,
    cfg: &BanditConfig,
    rng: &mut SplitMix64,
) -> Result<BTreeMap<CascadeTier, f64>, BanditError> {
    let mut wins: BTreeMap<CascadeTier, usize> =
        CascadeTier::ALL.into_iter().map(|t| (t, 0)).collect();
    for _ in 0..cfg.mc_samples {
        let (winner, _) = pick_best_eligible_draw(state, cfg.cost_penalty, rng)?;
        *wins.entry(winner).or_insert(0) += 1;
    }
    let denom = cfg.mc_samples as f64;
    Ok(wins
        .into_iter()
        .map(|(t, c)| (t, c as f64 / denom))
        .collect())
}

/// Apply new [`BanditTrial`] outcomes to `prior`, verify safety constraints, and run deterministic
/// `Beta(α, β)` Thompson sampling over `T0..=T3`.
pub fn evaluate_bandit_update_and_select(
    prior: &BanditState,
    trials: &[BanditTrial],
    cfg: &BanditConfig,
) -> Result<BanditReport, BanditError> {
    cfg.validate()?;
    prior.validate()?;
    if trials.len() > MAX_BANDIT_TRIALS_PER_CALL {
        return Err(BanditError::InvalidTrial(format!(
            "trial batch size ({}) exceeds MAX_BANDIT_TRIALS_PER_CALL ({MAX_BANDIT_TRIALS_PER_CALL})",
            trials.len()
        )));
    }
    if prior.seen_trial_ids.len().saturating_add(trials.len()) > MAX_BANDIT_SEEN_TRIAL_IDS {
        return Err(BanditError::InvalidState(format!(
            "updated seen_trial_ids would exceed MAX_BANDIT_SEEN_TRIAL_IDS ({MAX_BANDIT_SEEN_TRIAL_IDS})"
        )));
    }
    let mut updated = prior.clone();
    for trial in trials {
        apply_single_trial(&mut updated, trial, cfg)?;
    }
    for post in updated.tiers.values_mut() {
        if post.critical_violations >= cfg.max_critical_violations_before_veto {
            post.vetoed = true;
        }
    }

    let greedy_tier = pick_greedy_tier(&updated, cfg.cost_penalty)?;
    let mut rng = SplitMix64::new(cfg.seed);
    let (recommended_tier, draws) = pick_best_eligible_draw(&updated, cfg.cost_penalty, &mut rng)?;
    let probs = estimate_selection_probabilities(&updated, cfg, &mut rng)?;

    let tiers = CascadeTier::ALL
        .into_iter()
        .map(|tier| {
            let post = &updated.tiers[&tier];
            TierSummary {
                tier,
                alpha: post.alpha,
                beta: post.beta,
                posterior_mean: post.mean(),
                posterior_stddev: post.variance().sqrt(),
                cost_weight: post.cost_weight,
                expected_utility: post.expected_utility(cfg.cost_penalty),
                selection_probability: probs.get(&tier).copied().unwrap_or(0.0),
                sampled_utility: draws.get(&tier).copied(),
                trials: post.trials,
                critical_violations: post.critical_violations,
                vetoed: post.vetoed,
            }
        })
        .collect();

    Ok(BanditReport {
        schema_version: BANDIT_SCHEMA_VERSION.to_owned(),
        advisory_only: true,
        seed: cfg.seed,
        trials_applied: trials.len(),
        recommended_tier,
        greedy_tier,
        tiers,
        updated_state: updated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::experience::ExperienceArm;

    fn trial(id: &str, tier: CascadeTier, ok: bool, crit: bool) -> BanditTrial {
        BanditTrial {
            trial_id: id.to_owned(),
            tier,
            fulfilled: ok,
            critical_violation: crit,
            tokens_used: 500,
            token_budget: Some(2000),
        }
    }

    #[test]
    fn prefers_cheaper_high_success_tier_and_is_bit_deterministic() {
        let mut trials = Vec::new();
        for i in 0..15 {
            trials.push(trial(&format!("t0-{i}"), CascadeTier::T0, true, false));
            trials.push(trial(&format!("t1-{i}"), CascadeTier::T1, true, false));
            trials.push(trial(
                &format!("t2-{i}"),
                CascadeTier::T2,
                i % 2 == 0,
                false,
            ));
            trials.push(trial(&format!("t3-{i}"), CascadeTier::T3, false, false));
        }
        let cfg = BanditConfig::default();
        let r1 = evaluate_bandit_update_and_select(&BanditState::default(), &trials, &cfg).unwrap();
        let r2 = evaluate_bandit_update_and_select(&BanditState::default(), &trials, &cfg).unwrap();
        assert_eq!(r1, r2);
        assert_eq!(r1.schema_version, BANDIT_SCHEMA_VERSION);
        assert!(r1.advisory_only);
        assert_eq!(r1.greedy_tier, CascadeTier::T0);
        assert_eq!(r1.recommended_tier, CascadeTier::T0);
        let p_t0 = r1
            .tiers
            .iter()
            .find(|t| t.tier == CascadeTier::T0)
            .unwrap()
            .selection_probability;
        assert!(p_t0 > 0.5, "expected T0 to dominate, got {p_t0}");
    }

    #[test]
    fn critical_violation_vetoes_tier_and_rejects_duplicate_trial_ids() {
        let prior = BanditState::default();
        let trials = vec![
            trial("ep-1", CascadeTier::T0, true, true),
            trial("ep-2", CascadeTier::T1, true, false),
            trial("ep-3", CascadeTier::T1, true, false),
        ];
        let cfg = BanditConfig::default();
        let rep = evaluate_bandit_update_and_select(&prior, &trials, &cfg).unwrap();
        let t0 = rep
            .tiers
            .iter()
            .find(|t| t.tier == CascadeTier::T0)
            .unwrap();
        assert!(t0.vetoed);
        assert_eq!(t0.selection_probability, 0.0);
        assert_ne!(rep.recommended_tier, CascadeTier::T0);

        let dup = evaluate_bandit_update_and_select(
            &rep.updated_state,
            &[trial("ep-2", CascadeTier::T1, true, false)],
            &cfg,
        );
        assert!(matches!(dup, Err(BanditError::DuplicateTrialId(id)) if id == "ep-2"));
    }

    #[test]
    fn all_tiers_vetoed_and_from_episode_conversion_work_fail_closed() {
        let obs = EpisodeObservation {
            episode_id: "res-1".to_owned(),
            task_id: "q1".to_owned(),
            family: "research".to_owned(),
            arm: ExperienceArm::CandidateLesson,
            fulfilled: true,
            critical_violation: false,
            tokens_used: 3000,
        };
        let bt = BanditTrial::from_episode(&obs, CascadeTier::T3, Some(1000));
        // Over token_budget -> counted as failure, not success.
        let rep = evaluate_bandit_update_and_select(
            &BanditState::default(),
            &[bt],
            &BanditConfig::default(),
        )
        .unwrap();
        assert_eq!(rep.updated_state.tiers[&CascadeTier::T3].failures, 1);
        assert_eq!(rep.updated_state.tiers[&CascadeTier::T3].successes, 0);

        let all_bad: Vec<BanditTrial> = CascadeTier::ALL
            .into_iter()
            .enumerate()
            .map(|(i, t)| trial(&format!("crit-{i}"), t, false, true))
            .collect();
        let err = evaluate_bandit_update_and_select(
            &BanditState::default(),
            &all_bad,
            &BanditConfig::default(),
        );
        assert_eq!(err, Err(BanditError::AllTiersVetoed));
    }

    #[test]
    fn validates_deserialized_state_enforces_prior_veto_discount_and_tie_break() {
        // Prior with critical_violations >= threshold but vetoed=false MUST be vetoed before select.
        let mut stale_veto = BanditState::default();
        let t0 = stale_veto.tiers.get_mut(&CascadeTier::T0).unwrap();
        t0.trials = 1;
        t0.failures = 1;
        t0.critical_violations = 1;
        t0.beta = 6.0;
        t0.vetoed = false;
        let rep =
            evaluate_bandit_update_and_select(&stale_veto, &[], &BanditConfig::default()).unwrap();
        assert!(rep.updated_state.tiers[&CascadeTier::T0].vetoed);
        assert_ne!(rep.recommended_tier, CascadeTier::T0);

        // Bad schema_version and untrimmed seen_trial_ids must fail validation.
        let bad_ver = BanditState {
            schema_version: "wrong".to_owned(),
            ..BanditState::default()
        };
        assert!(matches!(
            bad_ver.validate(),
            Err(BanditError::InvalidState(_))
        ));
        let mut untrimmed = BanditState::default();
        untrimmed.seen_trial_ids.insert(" ep-1 ".to_owned());
        assert!(matches!(
            untrimmed.validate(),
            Err(BanditError::InvalidState(_))
        ));

        // Equal cost_penalty=0.0 uniform priors break greedy ties strictly cheapest-first (T0).
        let tie_cfg = BanditConfig {
            cost_penalty: 0.0,
            discount: 0.5,
            ..BanditConfig::default()
        };
        let tie_rep =
            evaluate_bandit_update_and_select(&BanditState::default(), &[], &tie_cfg).unwrap();
        assert_eq!(tie_rep.greedy_tier, CascadeTier::T0);

        // Large alpha=beta=1e9 stays finite in variance and sampling.
        let mut big = BanditState::default();
        for p in big.tiers.values_mut() {
            p.alpha = 1e9;
            p.beta = 1e9;
        }
        assert!(big.tiers[&CascadeTier::T0].variance().is_finite());
        let big_rep =
            evaluate_bandit_update_and_select(&big, &[], &BanditConfig::default()).unwrap();
        assert_eq!(big_rep.greedy_tier, CascadeTier::T0);
    }
}
