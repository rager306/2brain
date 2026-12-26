//! Pure-domain Repository Sleep Policy (`2brain.sleep-policy/v1`) and deterministic
//! `SleepCycleBudget` + wiki-to-corpus cap enforcement (`ADR-0015` / `spec/04` C4, `0` I/O, Miri-clean).

use std::collections::BTreeSet;

use saphyr::{LoadableYamlNode, Scalar, Yaml};
use serde::{Deserialize, Serialize};

use crate::policy::{PolicyError, invalid};
use crate::policy_yaml::reject_duplicate_block_keys;

/// Normative schema identifier for `.2brain/sleep-policy.yaml`.
pub const SLEEP_POLICY_SCHEMA: &str = "2brain.sleep-policy/v1";

pub const DEFAULT_MAX_NEW_NOTES_PER_CYCLE: usize = 5;
pub const DEFAULT_MAX_EDITED_NOTES_PER_CYCLE: usize = 15;
pub const DEFAULT_MAX_CHURN_RATIO: f64 = 0.10;
pub const DEFAULT_MAX_REPO_MEMORY_BYTES: u64 = 5 * 1024 * 1024;
pub const DEFAULT_MAX_WIKI_TO_CORPUS_RATIO: f64 = 0.25;
pub const DEFAULT_MAX_INDEX_LINES: usize = 200;
pub const DEFAULT_MAX_INDEX_BYTES: usize = 25 * 1024;
pub const DEFAULT_MAX_SHRINK_RATIO: f64 = 0.50;
pub const DEFAULT_MAX_REMOVED_LINKS: usize = 3;

/// Target branch strategy for `--mode safe-auto` sleep execution.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplyTarget {
    /// Default: isolated worktree commit onto `2brain/sleep/<repo>/<cycle-id>`.
    #[default]
    Branch,
    /// Opt-in: path-scoped commit directly on the live branch (`-- .2brain/memory/`).
    Live,
}

impl ApplyTarget {
    pub fn parse(raw: &str) -> Result<Self, PolicyError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "branch" => Ok(Self::Branch),
            "live" => Ok(Self::Live),
            other => Err(invalid(
                "apply_target",
                format!("expected 'branch' or 'live', got '{other}'"),
            )),
        }
    }
}

/// Fail-closed policy & cycle budgets loaded from `.2brain/sleep-policy.yaml` (`spec/04` §4.3).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SleepPolicy {
    pub schema: String,
    pub max_new_notes_per_cycle: usize,
    pub max_edited_notes_per_cycle: usize,
    pub max_churn_ratio: f64,
    pub max_repo_memory_bytes: u64,
    pub max_wiki_to_corpus_ratio: f64,
    pub max_index_lines: usize,
    pub max_index_bytes: usize,
    pub max_shrink_ratio: f64,
    pub max_removed_links: usize,
    pub apply_target: ApplyTarget,
    pub exclude_proposed_in_recall: bool,
    /// Fail closed with `E_UNGROUNDED_CLAIMS` when any draft contains ungrounded numeric claims.
    #[serde(default)]
    pub strict_grounding: bool,
    /// Optional minimum idle window (ms) before background `2brain sleep` runs (`Issue #12`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_ms: Option<u64>,
    /// Opt-in quota-protection gate deferring optional LLM triage when quota is low (`Issue #12`).
    #[serde(default)]
    pub cli_quota_protected: bool,
}

impl Default for SleepPolicy {
    fn default() -> Self {
        Self {
            schema: SLEEP_POLICY_SCHEMA.to_owned(),
            max_new_notes_per_cycle: DEFAULT_MAX_NEW_NOTES_PER_CYCLE,
            max_edited_notes_per_cycle: DEFAULT_MAX_EDITED_NOTES_PER_CYCLE,
            max_churn_ratio: DEFAULT_MAX_CHURN_RATIO,
            max_repo_memory_bytes: DEFAULT_MAX_REPO_MEMORY_BYTES,
            max_wiki_to_corpus_ratio: DEFAULT_MAX_WIKI_TO_CORPUS_RATIO,
            max_index_lines: DEFAULT_MAX_INDEX_LINES,
            max_index_bytes: DEFAULT_MAX_INDEX_BYTES,
            max_shrink_ratio: DEFAULT_MAX_SHRINK_RATIO,
            max_removed_links: DEFAULT_MAX_REMOVED_LINKS,
            apply_target: ApplyTarget::Branch,
            exclude_proposed_in_recall: false,
            strict_grounding: false,
            idle_ms: None,
            cli_quota_protected: false,
        }
    }
}

fn is_valid_unit_ratio(value: f64) -> bool {
    value.is_finite() && value > 0.0 && value <= 1.0
}

fn check_unit_ratio(name: &str, value: f64) -> Result<(), PolicyError> {
    if !is_valid_unit_ratio(value) {
        return Err(invalid(
            name,
            format!("must be finite in (0.0, 1.0], got {value}"),
        ));
    }
    Ok(())
}

fn check_min_u64(name: &str, value: u64, min: u64) -> Result<(), PolicyError> {
    if value < min {
        return Err(invalid(name, format!("must be >= {min}")));
    }
    Ok(())
}

impl SleepPolicy {
    /// Validate every numeric bound fail-closed (`PolicyError::Invalid`).
    pub fn validate(&self) -> Result<(), PolicyError> {
        if self.schema != SLEEP_POLICY_SCHEMA {
            return Err(invalid(
                "schema",
                format!("must be '{SLEEP_POLICY_SCHEMA}', got '{}'", self.schema),
            ));
        }
        check_min_u64(
            "max_new_notes_per_cycle",
            self.max_new_notes_per_cycle as u64,
            1,
        )?;
        check_min_u64(
            "max_edited_notes_per_cycle",
            self.max_edited_notes_per_cycle as u64,
            1,
        )?;
        check_min_u64("max_repo_memory_bytes", self.max_repo_memory_bytes, 1024)?;
        check_min_u64("max_index_lines", self.max_index_lines as u64, 10)?;
        check_min_u64("max_index_bytes", self.max_index_bytes as u64, 512)?;
        check_unit_ratio("max_churn_ratio", self.max_churn_ratio)?;
        check_unit_ratio("max_wiki_to_corpus_ratio", self.max_wiki_to_corpus_ratio)?;
        check_unit_ratio("max_shrink_ratio", self.max_shrink_ratio)?;
        Ok(())
    }
}

fn yaml_as_usize(key: &str, v: &Yaml<'_>) -> Result<usize, PolicyError> {
    let raw = yaml_as_u64(key, v)?;
    usize::try_from(raw).map_err(|_| invalid(key, format!("integer overflow: {raw}")))
}

fn yaml_as_u64(key: &str, v: &Yaml<'_>) -> Result<u64, PolicyError> {
    match v {
        Yaml::Value(Scalar::Integer(i)) if *i < 0 => {
            Err(invalid(key, format!("must be non-negative, got {i}")))
        }
        Yaml::Value(Scalar::Integer(i)) => Ok(i.cast_unsigned()),
        _ => Err(PolicyError::WrongType {
            path: key.to_owned(),
            expected: "an integer",
        }),
    }
}

fn yaml_as_f64(key: &str, v: &Yaml<'_>) -> Result<f64, PolicyError> {
    match v {
        Yaml::Value(Scalar::FloatingPoint(f)) => Ok(f.into_inner()),
        Yaml::Value(Scalar::Integer(i)) => Ok(*i as f64),
        _ => Err(PolicyError::WrongType {
            path: key.to_owned(),
            expected: "a number",
        }),
    }
}

fn yaml_as_bool(key: &str, v: &Yaml<'_>) -> Result<bool, PolicyError> {
    match v {
        Yaml::Value(Scalar::Boolean(b)) => Ok(*b),
        _ => Err(PolicyError::WrongType {
            path: key.to_owned(),
            expected: "a boolean",
        }),
    }
}

fn yaml_as_str<'a>(key: &str, v: &'a Yaml<'a>) -> Result<&'a str, PolicyError> {
    match v {
        Yaml::Value(Scalar::String(s)) => Ok(s.as_ref()),
        _ => Err(PolicyError::WrongType {
            path: key.to_owned(),
            expected: "a string",
        }),
    }
}

fn is_yaml_preamble(t: &str) -> bool {
    t.is_empty() || t.starts_with('#') || t == "---"
}

fn reject_flow_root_mapping(source: &str) -> Result<(), PolicyError> {
    for line in source.lines() {
        let t = line.trim();
        if is_yaml_preamble(t) {
            continue;
        }
        if t.starts_with('{') {
            return Err(invalid(
                "",
                "flow-style root YAML mappings are not supported in sleep-policy.yaml",
            ));
        }
        break;
    }
    Ok(())
}

/// Parse `.2brain/sleep-policy.yaml` strictly and fail-closed on duplicate/unknown keys or bad values.
pub fn parse_sleep_policy_yaml(yaml: &str) -> Result<SleepPolicy, PolicyError> {
    reject_flow_root_mapping(yaml)?;
    reject_duplicate_block_keys(yaml)?;
    let docs = Yaml::load_from_str(yaml).map_err(|e| PolicyError::Yaml(e.to_string()))?;
    let mut docs = docs.into_iter();
    let Some(root) = docs.next() else {
        return Err(PolicyError::Yaml("empty document".to_owned()));
    };
    if docs.next().is_some() {
        return Err(PolicyError::Yaml(
            "expected a single YAML document".to_owned(),
        ));
    }
    let Yaml::Mapping(map) = root else {
        return Err(PolicyError::WrongType {
            path: String::new(),
            expected: "a YAML mapping",
        });
    };
    let mut policy = SleepPolicy::default();
    for (k, v) in &map {
        let key = yaml_as_str("sleep-policy key", k)?;
        apply_sleep_policy_field(&mut policy, key, v)?;
    }
    policy.validate()?;
    Ok(policy)
}

fn apply_sleep_policy_field(
    policy: &mut SleepPolicy,
    key: &str,
    v: &Yaml<'_>,
) -> Result<(), PolicyError> {
    match key {
        "schema" => policy.schema = yaml_as_str(key, v)?.to_owned(),
        "max_new_notes_per_cycle" => policy.max_new_notes_per_cycle = yaml_as_usize(key, v)?,
        "max_edited_notes_per_cycle" => policy.max_edited_notes_per_cycle = yaml_as_usize(key, v)?,
        "max_churn_ratio" => policy.max_churn_ratio = yaml_as_f64(key, v)?,
        "max_repo_memory_bytes" => policy.max_repo_memory_bytes = yaml_as_u64(key, v)?,
        "max_wiki_to_corpus_ratio" => policy.max_wiki_to_corpus_ratio = yaml_as_f64(key, v)?,
        "max_index_lines" => policy.max_index_lines = yaml_as_usize(key, v)?,
        "max_index_bytes" => policy.max_index_bytes = yaml_as_usize(key, v)?,
        "max_shrink_ratio" => policy.max_shrink_ratio = yaml_as_f64(key, v)?,
        "max_removed_links" => policy.max_removed_links = yaml_as_usize(key, v)?,
        "apply_target" => policy.apply_target = ApplyTarget::parse(yaml_as_str(key, v)?)?,
        "exclude_proposed_in_recall" => {
            policy.exclude_proposed_in_recall = yaml_as_bool(key, v)?;
        }
        "strict_grounding" => {
            policy.strict_grounding = yaml_as_bool(key, v)?;
        }
        "idle_ms" => {
            policy.idle_ms = Some(yaml_as_u64(key, v)?);
        }
        "cli_quota_protected" => {
            policy.cli_quota_protected = yaml_as_bool(key, v)?;
        }
        other => {
            return Err(PolicyError::UnknownKey {
                path: String::new(),
                key: other.to_owned(),
            });
        }
    }
    Ok(())
}

/// One candidate sleep operation presented to [`evaluate_sleep_cycle_budget`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SleepBudgetCandidate {
    pub op_id: String,
    pub target_path: String,
    pub is_create: bool,
    /// Net signed byte delta on repository memory (clamped to `>= 0` for `is_create`).
    pub delta_bytes: i64,
    /// Higher priority ops are admitted first; ties break by `(target_path ASC, op_id ASC)`.
    pub priority: u32,
}

/// Current repository memory & corpus measurements fed into [`evaluate_sleep_cycle_budget`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct SleepBudgetInput {
    pub existing_memory_notes: usize,
    pub existing_memory_bytes: u64,
    /// Total bytes of tracked non-memory source files under `code_root`, if measured.
    pub tracked_corpus_bytes: Option<u64>,
    pub safe_auto_mode: bool,
}

/// Reason a candidate operation was deferred by [`evaluate_sleep_cycle_budget`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SleepBudgetDeferredReason {
    MaxNewNotesExceeded,
    MaxEditedNotesExceeded,
    MaxRepoMemoryBytesExceeded,
    WikiToCorpusCapExceeded,
    ChurnCircuitBreaker,
}

/// Deterministic cycle-budget admission report (`C4`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SleepBudgetDecision {
    pub admitted_op_ids: Vec<String>,
    pub deferred: Vec<(String, SleepBudgetDeferredReason)>,
    pub churn_circuit_broken: bool,
    pub wiki_to_corpus_ratio: Option<f64>,
    pub wiki_to_corpus_warning: bool,
    pub projected_memory_bytes: u64,
    pub projected_mutated_notes: usize,
}

fn apply_byte_delta(base: u64, delta: i64, is_create: bool) -> u64 {
    let eff = if is_create { delta.max(0) } else { delta };
    if eff >= 0 {
        base.saturating_add(eff.cast_unsigned())
    } else {
        base.saturating_sub(eff.unsigned_abs())
    }
}

fn compute_ratio(memory_bytes: u64, corpus_bytes: Option<u64>) -> Option<f64> {
    let corpus = corpus_bytes?;
    (corpus > 0).then(|| (memory_bytes as f64) / (corpus as f64))
}

fn ratio_exceeds_cap(ratio: Option<f64>, cap: f64) -> bool {
    let Some(r) = ratio else {
        return false;
    };
    !is_valid_unit_ratio(cap) || r > cap
}

struct BudgetAccumulator<'a> {
    admitted: Vec<String>,
    deferred: Vec<(String, SleepBudgetDeferredReason)>,
    created_notes: BTreeSet<&'a str>,
    edited_notes: BTreeSet<&'a str>,
    projected_bytes: u64,
}

impl<'a> BudgetAccumulator<'a> {
    fn try_admit(
        &mut self,
        policy: &SleepPolicy,
        input: &SleepBudgetInput,
        cand: &'a SleepBudgetCandidate,
    ) {
        let next_bytes = apply_byte_delta(self.projected_bytes, cand.delta_bytes, cand.is_create);
        if cand.is_create {
            if let Some(reason) = self.check_create_limits(policy, input, (cand, next_bytes)) {
                self.deferred.push((cand.op_id.clone(), reason));
                return;
            }
            self.created_notes.insert(cand.target_path.as_str());
        } else {
            let is_new_edit = !self.edited_notes.contains(cand.target_path.as_str())
                && !self.created_notes.contains(cand.target_path.as_str());
            if is_new_edit && self.edited_notes.len() >= policy.max_edited_notes_per_cycle {
                self.deferred.push((
                    cand.op_id.clone(),
                    SleepBudgetDeferredReason::MaxEditedNotesExceeded,
                ));
                return;
            }
            if !self.created_notes.contains(cand.target_path.as_str()) {
                self.edited_notes.insert(cand.target_path.as_str());
            }
        }
        self.projected_bytes = next_bytes;
        self.admitted.push(cand.op_id.clone());
    }

    fn check_create_limits(
        &self,
        policy: &SleepPolicy,
        input: &SleepBudgetInput,
        (cand, next_bytes): (&SleepBudgetCandidate, u64),
    ) -> Option<SleepBudgetDeferredReason> {
        let is_new_target = !self.created_notes.contains(cand.target_path.as_str());
        if is_new_target && self.created_notes.len() >= policy.max_new_notes_per_cycle {
            return Some(SleepBudgetDeferredReason::MaxNewNotesExceeded);
        }
        if next_bytes > policy.max_repo_memory_bytes {
            return Some(SleepBudgetDeferredReason::MaxRepoMemoryBytesExceeded);
        }
        let ratio = compute_ratio(next_bytes, input.tracked_corpus_bytes);
        if ratio_exceeds_cap(ratio, policy.max_wiki_to_corpus_ratio) {
            return Some(SleepBudgetDeferredReason::WikiToCorpusCapExceeded);
        }
        None
    }

    fn distinct_mutated_notes(&self) -> usize {
        self.created_notes.len() + self.edited_notes.len()
    }
}

fn is_churn_broken(policy: &SleepPolicy, input: &SleepBudgetInput, mutated_notes: usize) -> bool {
    if !input.safe_auto_mode || mutated_notes == 0 {
        return false;
    }
    if !policy.max_churn_ratio.is_finite() || policy.max_churn_ratio <= 0.0 {
        return true;
    }
    if input.existing_memory_notes == 0 {
        return false;
    }
    ((mutated_notes as f64) / (input.existing_memory_notes as f64)) > policy.max_churn_ratio
}

/// Evaluate cycle-wide `SleepPolicy` budgets deterministically (`C4`).
///
/// Guarantees:
/// - Excess ops are deferred deterministically by `(priority DESC, target_path ASC, op_id ASC)`.
/// - Multiple incremental ops targeting the same `target_path` count as ONE mutated note.
/// - `max_repo_memory_bytes` and `max_wiki_to_corpus_ratio` block `CreateNote` growth once over cap.
/// - In `safe_auto_mode`, if distinct mutated notes exceed `max_churn_ratio` of
///   `existing_memory_notes` (or `max_churn_ratio` is invalid/NaN), the circuit breaker trips.
#[must_use]
pub fn evaluate_sleep_cycle_budget(
    policy: &SleepPolicy,
    input: &SleepBudgetInput,
    candidates: &[SleepBudgetCandidate],
) -> SleepBudgetDecision {
    let mut ordered: Vec<&SleepBudgetCandidate> = candidates.iter().collect();
    ordered.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| a.target_path.cmp(&b.target_path))
            .then_with(|| a.op_id.cmp(&b.op_id))
    });

    let mut acc = BudgetAccumulator {
        admitted: Vec::new(),
        deferred: Vec::new(),
        created_notes: BTreeSet::new(),
        edited_notes: BTreeSet::new(),
        projected_bytes: input.existing_memory_bytes,
    };
    for cand in ordered {
        acc.try_admit(policy, input, cand);
    }

    let mutated = acc.distinct_mutated_notes();
    if is_churn_broken(policy, input, mutated) {
        for op_id in acc.admitted.drain(..) {
            acc.deferred
                .push((op_id, SleepBudgetDeferredReason::ChurnCircuitBreaker));
        }
        let base_ratio = compute_ratio(input.existing_memory_bytes, input.tracked_corpus_bytes);
        return SleepBudgetDecision {
            admitted_op_ids: acc.admitted,
            deferred: acc.deferred,
            churn_circuit_broken: true,
            wiki_to_corpus_ratio: base_ratio,
            wiki_to_corpus_warning: ratio_exceeds_cap(base_ratio, policy.max_wiki_to_corpus_ratio),
            projected_memory_bytes: input.existing_memory_bytes,
            projected_mutated_notes: 0,
        };
    }

    let ratio = compute_ratio(acc.projected_bytes, input.tracked_corpus_bytes);
    SleepBudgetDecision {
        admitted_op_ids: acc.admitted,
        deferred: acc.deferred,
        churn_circuit_broken: false,
        wiki_to_corpus_ratio: ratio,
        wiki_to_corpus_warning: ratio_exceeds_cap(ratio, policy.max_wiki_to_corpus_ratio),
        projected_memory_bytes: acc.projected_bytes,
        projected_mutated_notes: mutated,
    }
}

/// Enforce `max_index_lines` and `max_index_bytes` on `MEMORY.md` (`spec/04` §4.3).
pub fn validate_memory_index_caps(policy: &SleepPolicy, content: &str) -> Result<(), String> {
    let line_count = content.lines().count();
    if line_count > policy.max_index_lines {
        return Err(format!(
            "MEMORY.md has {line_count} lines, exceeding max_index_lines ({})",
            policy.max_index_lines
        ));
    }
    if content.len() > policy.max_index_bytes {
        return Err(format!(
            "MEMORY.md is {} bytes, exceeding max_index_bytes ({})",
            content.len(),
            policy.max_index_bytes
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_cand(
        id: &str,
        path: &str,
        is_create: bool,
        (delta_bytes, priority): (i64, u32),
    ) -> SleepBudgetCandidate {
        SleepBudgetCandidate {
            op_id: id.to_owned(),
            target_path: path.to_owned(),
            is_create,
            delta_bytes,
            priority,
        }
    }

    fn test_policy() -> SleepPolicy {
        SleepPolicy {
            max_new_notes_per_cycle: 2,
            max_repo_memory_bytes: 2_000,
            max_wiki_to_corpus_ratio: 0.25,
            ..SleepPolicy::default()
        }
    }

    #[test]
    fn parse_sleep_policy_yaml_validates_defaults_duplicates_and_negatives() {
        let p = parse_sleep_policy_yaml(
            "schema: 2brain.sleep-policy/v1\nmax_new_notes_per_cycle: 3\napply_target: live\n",
        )
        .unwrap();
        assert_eq!(p.max_new_notes_per_cycle, 3);
        assert_eq!(p.apply_target, ApplyTarget::Live);

        assert!(matches!(
            parse_sleep_policy_yaml("max_new_notes_per_cycle: -1\n"),
            Err(PolicyError::Invalid { .. })
        ));
        assert!(parse_sleep_policy_yaml("apply_target: branch\napply_target: live\n").is_err());
        assert!(parse_sleep_policy_yaml("{apply_target: live}\n").is_err());
        assert!(parse_sleep_policy_yaml("max_churn_ratio: 1.5\n").is_err());
        assert!(parse_sleep_policy_yaml("unknown_key: 1\n").is_err());
    }

    #[test]
    fn evaluate_budget_dedups_note_counts_clamps_create_bytes_and_trips_churn() {
        let policy = test_policy();
        let input = SleepBudgetInput {
            existing_memory_notes: 20,
            existing_memory_bytes: 1_500,
            tracked_corpus_bytes: Some(8_000),
            safe_auto_mode: true,
        };
        // 3 incremental edits on the SAME note count as 1 mutated note (5% <= 10%).
        let same_note_edits = vec![
            make_cand("e1", "facts/a.md", false, (10, 90)),
            make_cand("e2", "facts/a.md", false, (10, 80)),
            make_cand("e3", "facts/a.md", false, (10, 70)),
        ];
        let same_dec = evaluate_sleep_cycle_budget(&policy, &input, &same_note_edits);
        assert!(!same_dec.churn_circuit_broken);
        assert_eq!(same_dec.admitted_op_ids.len(), 3);
        assert_eq!(same_dec.projected_mutated_notes, 1);

        // Negative delta_bytes on CreateNote never reduces projected bytes.
        let neg_create = evaluate_sleep_cycle_budget(
            &policy,
            &input,
            &[make_cand("c1", "facts/neg.md", true, (-500, 90))],
        );
        assert_eq!(neg_create.projected_memory_bytes, 1_500);

        // NaN max_churn_ratio fails closed.
        let nan_policy = SleepPolicy {
            max_churn_ratio: f64::NAN,
            ..policy
        };
        let nan_dec = evaluate_sleep_cycle_budget(
            &nan_policy,
            &input,
            &[make_cand("e1", "facts/a.md", false, (10, 90))],
        );
        assert!(nan_dec.churn_circuit_broken);
        assert!(nan_dec.admitted_op_ids.is_empty());
    }

    #[test]
    fn evaluate_budget_enforces_caps_and_wiki_to_corpus_ratio() {
        let policy = test_policy();
        let input = SleepBudgetInput {
            existing_memory_notes: 50,
            existing_memory_bytes: 1_500,
            tracked_corpus_bytes: Some(8_000),
            safe_auto_mode: true,
        };
        let cands = vec![
            make_cand("c1", "facts/a.md", true, (400, 90)),
            make_cand("c2", "facts/b.md", true, (300, 80)),
            make_cand("c3", "facts/c.md", true, (50, 70)),
            make_cand("c4", "facts/d.md", true, (10, 60)),
        ];
        let dec = evaluate_sleep_cycle_budget(&policy, &input, &cands);
        assert_eq!(dec.admitted_op_ids, vec!["c1", "c3"]);
        assert_eq!(
            dec.deferred,
            vec![
                (
                    "c2".into(),
                    SleepBudgetDeferredReason::MaxRepoMemoryBytesExceeded
                ),
                ("c4".into(), SleepBudgetDeferredReason::MaxNewNotesExceeded),
            ]
        );

        let small_corpus = SleepBudgetInput {
            existing_memory_notes: 50,
            existing_memory_bytes: 900,
            tracked_corpus_bytes: Some(4_000),
            safe_auto_mode: false,
        };
        let ratio_dec = evaluate_sleep_cycle_budget(
            &policy,
            &small_corpus,
            &[make_cand("c1", "facts/x.md", true, (200, 90))],
        );
        assert_eq!(
            ratio_dec.deferred,
            vec![(
                "c1".into(),
                SleepBudgetDeferredReason::WikiToCorpusCapExceeded
            )]
        );
    }

    #[test]
    fn validate_memory_index_caps_enforces_lines_and_bytes() {
        let policy = SleepPolicy::default();
        assert!(validate_memory_index_caps(&policy, "# Memory\n- a\n").is_ok());
        let too_many_lines = "line\n".repeat(policy.max_index_lines + 1);
        assert!(validate_memory_index_caps(&policy, &too_many_lines).is_err());
        let too_many_bytes = "x".repeat(policy.max_index_bytes + 1);
        assert!(validate_memory_index_caps(&policy, &too_many_bytes).is_err());
    }
}
