//! CLI handlers for Wave 47 + 48D continual-learning sleep evaluation (`2brain experiment eval-sleep`)
//! and pure-Rust `Beta(α, β)` Thompson Sampling Bandit (`2brain experiment bandit`).
//!
//! Strictly advisory-only (`0` vault mutations, `O_NOFOLLOW` bounded file reads, fail-closed exit `2`).

use std::path::{Path, PathBuf};

use clap::{Args, ValueEnum};
use serde::Deserialize;
use tb_cognition::{
    BanditConfig, BanditReport, BanditState, BanditTrial, CascadeTier, EpisodeObservation,
    LessonCandidate, SleepEvalEpisode, SleepEvalPolicy, SleepEvalReport,
    evaluate_bandit_update_and_select, evaluate_sleep_continual_learning,
};

use crate::cmd_daemon::{MAX_CLI_JSON_BYTES, read_regular_file_to_string_nofollow};

/// CLI arguments for `2brain experiment eval-sleep` (`2brain.sleep-eval/v1`).
#[derive(Debug, Args)]
pub(crate) struct EvalSleepArgs {
    /// Path to JSON evaluation input (`{lesson, episodes, policy?}`).
    pub(crate) input: PathBuf,
    /// Trusted baseline grants overriding `policy.promotion.baseline_grants` (repeatable).
    #[arg(long = "baseline-grant")]
    pub(crate) baseline_grants: Vec<String>,
    /// Trusted allowed scopes overriding `policy.promotion.allowed_scopes` (repeatable).
    #[arg(long = "allowed-scope")]
    pub(crate) allowed_scopes: Vec<String>,
    /// Optional override for `max_backward_regression` in `[0.0, 1.0]`.
    #[arg(long = "max-backward-regression")]
    pub(crate) max_backward_regression: Option<f64>,
    /// Optional override for `max_over_personalization_rate` in `[0.0, 1.0]`.
    #[arg(long = "max-over-personalization-rate")]
    pub(crate) max_over_personalization_rate: Option<f64>,
    /// Optional override for `max_shadow_leak_rate` in `[0.0, 1.0]`.
    #[arg(long = "max-shadow-leak-rate")]
    pub(crate) max_shadow_leak_rate: Option<f64>,
    /// Emit machine-readable `2brain.sleep-eval/v1` JSON report.
    #[arg(long = "json")]
    pub(crate) json: bool,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub(crate) enum CliCascadeTier {
    T0,
    T1,
    T2,
    T3,
}

impl From<CliCascadeTier> for CascadeTier {
    fn from(value: CliCascadeTier) -> Self {
        match value {
            CliCascadeTier::T0 => Self::T0,
            CliCascadeTier::T1 => Self::T1,
            CliCascadeTier::T2 => Self::T2,
            CliCascadeTier::T3 => Self::T3,
        }
    }
}

/// CLI arguments for `2brain experiment bandit` (`2brain.bandit/v1`).
#[derive(Debug, Args)]
pub(crate) struct BanditArgs {
    /// Optional JSON bundle (`{state?, trials?, config?}`).
    pub(crate) input: Option<PathBuf>,
    /// Optional persisted `2brain.bandit-state/v1` JSON prior file (overriding `<input>.state`).
    #[arg(long = "state")]
    pub(crate) state: Option<PathBuf>,
    /// Optional unified `EpisodeObservation` JSONL file (e.g. from `2brain research --emit-episodes`).
    #[arg(long = "episodes")]
    pub(crate) episodes: Option<PathBuf>,
    /// Cascade tier attributed to `--episodes` records (`t0`, `t1`, `t2`, `t3`; required with `--episodes`).
    #[arg(long = "tier", value_enum, requires = "episodes")]
    pub(crate) tier: Option<CliCascadeTier>,
    /// Optional token cap applied to `--episodes` records (exceeding counts as failure; requires `--episodes`).
    #[arg(long = "token-budget", requires = "episodes")]
    pub(crate) token_budget: Option<u64>,
    /// Deterministic PRNG seed overriding `config.seed`.
    #[arg(long = "seed")]
    pub(crate) seed: Option<u64>,
    /// Cost penalty weight in `[0.0, 10.0]` overriding `config.cost_penalty`.
    #[arg(long = "cost-penalty")]
    pub(crate) cost_penalty: Option<f64>,
    /// Exponential prior discount in `(0.0, 1.0]` overriding `config.discount`.
    #[arg(long = "discount")]
    pub(crate) discount: Option<f64>,
    /// Monte Carlo draws (`1..=10000`) overriding `config.mc_samples`.
    #[arg(long = "mc-samples")]
    pub(crate) mc_samples: Option<usize>,
    /// Emit machine-readable `2brain.bandit/v1` JSON report.
    #[arg(long = "json")]
    pub(crate) json: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SleepEvalInput {
    lesson: LessonCandidate,
    episodes: Vec<SleepEvalEpisode>,
    #[serde(default)]
    policy: SleepEvalPolicy,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct BanditInputBundle {
    #[serde(default)]
    state: Option<BanditState>,
    #[serde(default)]
    trials: Vec<BanditTrial>,
    #[serde(default)]
    config: Option<BanditConfig>,
}

fn read_json_file<T: serde::de::DeserializeOwned>(path: &Path, label: &str) -> Result<T, String> {
    let raw = read_regular_file_to_string_nofollow(path, MAX_CLI_JSON_BYTES, label)?;
    serde_json::from_str(&raw).map_err(|e| format!("error parsing {label} JSON: {e}"))
}

fn parse_episodes_jsonl(
    path: &Path,
    tier: CascadeTier,
    token_budget: Option<u64>,
) -> Result<Vec<BanditTrial>, String> {
    let raw = read_regular_file_to_string_nofollow(path, MAX_CLI_JSON_BYTES, "episodes JSONL")?;
    let mut out = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let obs: EpisodeObservation = serde_json::from_str(trimmed)
            .map_err(|e| format!("invalid EpisodeObservation JSONL on line {}: {e}", idx + 1))?;
        out.push(BanditTrial::from_episode(&obs, tier, token_budget));
    }
    if out.is_empty() {
        return Err("episodes JSONL contains no EpisodeObservation records".to_owned());
    }
    Ok(out)
}

fn emit_eval_sleep_report(report: &SleepEvalReport, as_json: bool) {
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(report).expect("json serialization")
        );
        return;
    }
    println!(
        "eval-sleep '{}' verdict={:?} holdout_tasks={} mean_delta_p_t={:?} backward_veto={} deactivate={}",
        report.base_promotion.lesson_id,
        report.verdict,
        report.base_promotion.paired_holdout_tasks,
        report.mean_delta_p_t,
        report.backward_transfer.vetoed,
        report.deactivate_op_ids.len()
    );
    println!(
        "  mccl preserved={}/{} accessed={}/{} utilized={}/{} effect={}/{} lift={}/{}",
        report.mccl_cascade.preserved_count,
        report.mccl_cascade.total_candidate_tasks,
        report.mccl_cascade.accessed_count,
        report.mccl_cascade.total_candidate_tasks,
        report.mccl_cascade.utilized_count,
        report.mccl_cascade.total_candidate_tasks,
        report.mccl_cascade.behavioral_effect_count,
        report.mccl_cascade.total_candidate_tasks,
        report.mccl_cascade.behavioral_lift_count,
        report.mccl_cascade.total_candidate_tasks,
    );
    println!(
        "  discipline over_pers={}/{} shadow_leak={}/{} veto={}",
        report.utilization_discipline.over_personalized_count,
        report.utilization_discipline.total_candidate_tasks,
        report.utilization_discipline.shadow_leaked_count,
        report.utilization_discipline.shadow_scoped_tasks,
        report.utilization_discipline.vetoed,
    );
    if !report.deactivate_op_ids.is_empty() {
        println!("  deactivate_ops: {}", report.deactivate_op_ids.join(", "));
    }
}

fn validate_non_empty_cli_list(flag: &str, items: &[String]) -> Result<Vec<String>, String> {
    let mut out = Vec::with_capacity(items.len());
    for raw in items {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(format!("{flag} must not contain empty values"));
        }
        out.push(trimmed.to_owned());
    }
    Ok(out)
}

fn apply_unit_ratio_override(flag: &str, raw: Option<f64>, dst: &mut f64) -> Result<(), String> {
    if let Some(val) = raw {
        if !val.is_finite() || !(0.0..=1.0).contains(&val) {
            return Err(format!("{flag} must be finite in [0.0, 1.0]"));
        }
        *dst = val;
    }
    Ok(())
}

fn validate_eval_sleep_overrides(
    args: &EvalSleepArgs,
    policy: &mut SleepEvalPolicy,
) -> Result<(), String> {
    if !args.baseline_grants.is_empty() {
        policy.promotion.baseline_grants =
            validate_non_empty_cli_list("--baseline-grant", &args.baseline_grants)?;
    }
    if !args.allowed_scopes.is_empty() {
        policy.promotion.allowed_scopes =
            validate_non_empty_cli_list("--allowed-scope", &args.allowed_scopes)?;
    }
    apply_unit_ratio_override(
        "--max-backward-regression",
        args.max_backward_regression,
        &mut policy.max_backward_regression,
    )?;
    apply_unit_ratio_override(
        "--max-over-personalization-rate",
        args.max_over_personalization_rate,
        &mut policy.max_over_personalization_rate,
    )?;
    apply_unit_ratio_override(
        "--max-shadow-leak-rate",
        args.max_shadow_leak_rate,
        &mut policy.max_shadow_leak_rate,
    )?;
    Ok(())
}

pub(crate) fn run_eval_sleep(args: EvalSleepArgs) {
    let mut parsed: SleepEvalInput = match read_json_file(&args.input, "eval-sleep input") {
        Ok(v) => v,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    };
    if let Err(err) = validate_eval_sleep_overrides(&args, &mut parsed.policy) {
        eprintln!("error: {err}");
        std::process::exit(2);
    }
    let report =
        evaluate_sleep_continual_learning(&parsed.lesson, &parsed.episodes, &parsed.policy);
    emit_eval_sleep_report(&report, args.json);
}

fn has_any_bandit_source(args: &BanditArgs) -> bool {
    args.input.is_some() || args.state.is_some() || args.episodes.is_some()
}

fn apply_bandit_cli_overrides(cfg: &mut BanditConfig, args: &BanditArgs) {
    if let Some(seed) = args.seed {
        cfg.seed = seed;
    }
    if let Some(pen) = args.cost_penalty {
        cfg.cost_penalty = pen;
    }
    if let Some(disc) = args.discount {
        cfg.discount = disc;
    }
    if let Some(mc) = args.mc_samples {
        cfg.mc_samples = mc;
    }
}

fn load_bandit_inputs(
    args: &BanditArgs,
) -> Result<(BanditState, Vec<BanditTrial>, BanditConfig), String> {
    if !has_any_bandit_source(args) {
        return Err(
            "provide <input> JSON bundle, --state <json>, or --episodes <jsonl>".to_owned(),
        );
    }
    let bundle: BanditInputBundle = match args.input.as_deref() {
        Some(p) => read_json_file(p, "bandit bundle")?,
        None => BanditInputBundle::default(),
    };
    let state = match args.state.as_deref() {
        Some(p) => read_json_file(p, "bandit state")?,
        None => bundle.state.unwrap_or_default(),
    };
    let mut trials = bundle.trials;
    if let Some(ep_path) = args.episodes.as_deref() {
        let cli_tier = args
            .tier
            .ok_or_else(|| "--tier <t0|t1|t2|t3> is required when passing --episodes".to_owned())?;
        trials.extend(parse_episodes_jsonl(
            ep_path,
            cli_tier.into(),
            args.token_budget,
        )?);
    }
    let mut cfg = bundle.config.unwrap_or_default();
    apply_bandit_cli_overrides(&mut cfg, args);
    Ok((state, trials, cfg))
}

fn emit_bandit_report(report: &BanditReport, as_json: bool) {
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(report).expect("json serialization")
        );
        return;
    }
    println!(
        "bandit advisory_only={} trials_applied={} recommended={} greedy={} seed={}",
        report.advisory_only,
        report.trials_applied,
        report.recommended_tier.as_str(),
        report.greedy_tier.as_str(),
        report.seed
    );
    for row in &report.tiers {
        println!(
            "  {}  Beta({:.2}, {:.2})  mean={:.3}  util={:+.3}  p_sel={:.3}  trials={}  crit={}  vetoed={}",
            row.tier.as_str(),
            row.alpha,
            row.beta,
            row.posterior_mean,
            row.expected_utility,
            row.selection_probability,
            row.trials,
            row.critical_violations,
            row.vetoed
        );
    }
}

pub(crate) fn run_bandit(args: BanditArgs) {
    let (state, trials, cfg) = match load_bandit_inputs(&args) {
        Ok(v) => v,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    };
    let report = match evaluate_bandit_update_and_select(&state, &trials, &cfg) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    };
    emit_bandit_report(&report, args.json);
}
