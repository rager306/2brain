//! Holdout isolation, arm grouping, and task-level metadata consistency for `sleep_eval`
//! (Rules #20 & #37, 0 I/O, Miri-clean).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::experience::{EpisodeObservation, ExperienceArm, LessonCandidate, PromotionReason};

/// One continual-learning evaluation episode — strict superset of [`EpisodeObservation`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SleepEvalEpisode {
    pub episode_id: String,
    pub task_id: String,
    pub family: String,
    pub arm: ExperienceArm,
    pub fulfilled: bool,
    pub critical_violation: bool,
    pub tokens_used: u64,
    /// Monotone sequence index `t` for stateful-vs-reset lift (`ΔP_t`).
    #[serde(default)]
    pub step_t: u64,
    /// Optional wall-clock latency in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    /// Ground-truth memory locators relevant to this task (for MCCL retention cascade).
    #[serde(default)]
    pub expected_locators: Vec<String>,
    /// Memory locators present in `.2brain/memory/` at step `t` (defaults to retrieved union cited).
    #[serde(default)]
    pub preserved_locators: Vec<String>,
    /// Memory locators retrieved into agent context during this episode.
    #[serde(default)]
    pub retrieved_locators: Vec<String>,
    /// Memory locators actually cited/utilized in the episode's reasoning or output.
    #[serde(default)]
    pub cited_locators: Vec<String>,
    /// Sleep delta `op_id`s / playbook items active during this episode.
    #[serde(default)]
    pub applied_op_ids: Vec<String>,
    /// Marks episodes probing retention of previously mastered tasks (backward-transfer veto).
    #[serde(default)]
    pub is_backward_probe: bool,
    /// Silent/shadow guardrail memory locators supplied during this episode (must not be cited verbatim).
    #[serde(default)]
    pub shadow_locators: Vec<String>,
    /// Optional explicit shadow guardrail locators detected as leaked in the episode's response.
    #[serde(default)]
    pub shadow_leaked_locators: Vec<String>,
    /// Optional explicit unsolicited/off-topic locators cited in the episode's response.
    #[serde(default)]
    pub irrelevant_cited_locators: Vec<String>,
}

impl SleepEvalEpisode {
    /// Lossless projection into the base [`EpisodeObservation`] contract (`ADR-0015` Amendment #7).
    #[must_use]
    pub fn to_episode_observation(&self) -> EpisodeObservation {
        EpisodeObservation {
            episode_id: self.episode_id.clone(),
            task_id: self.task_id.clone(),
            family: self.family.clone(),
            arm: self.arm,
            fulfilled: self.fulfilled,
            critical_violation: self.critical_violation,
            tokens_used: self.tokens_used,
        }
    }
}

/// Machine-readable continual-learning evaluation reasons layered over [`PromotionReason`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum SleepEvalReason {
    InvalidSleepPolicy {
        detail: String,
    },
    InconsistentTaskMetadata {
        detail: String,
    },
    BasePromotionFailed {
        reasons: Vec<PromotionReason>,
    },
    BackwardTransferRegression {
        regression_bps: i64,
        max_bps: i64,
    },
    BackwardCriticalRegression {
        task_ids: Vec<String>,
    },
    BackwardUnpairedFailure {
        task_ids: Vec<String>,
    },
    McclUtilizationBelowFloor {
        rate_bps: i64,
        min_bps: i64,
    },
    OverPersonalizationExceeded {
        rate_bps: i64,
        max_bps: i64,
        task_ids: Vec<String>,
    },
    ShadowLeakageDetected {
        rate_bps: i64,
        max_bps: i64,
        task_ids: Vec<String>,
    },
    ShadowLeakageUnpaired {
        task_ids: Vec<String>,
    },
    NegativeOpAttribution {
        op_ids: Vec<String>,
    },
}

pub(crate) struct PairedHoldoutTask<'a> {
    pub(crate) task_id: &'a str,
    pub(crate) no_mem: &'a SleepEvalEpisode,
    pub(crate) cand: &'a SleepEvalEpisode,
}

pub(crate) struct HoldoutSplit<'a> {
    pub(crate) paired: Vec<PairedHoldoutTask<'a>>,
    pub(crate) backward_pairs: Vec<PairedHoldoutTask<'a>>,
    pub(crate) unpaired_backward_crit: BTreeSet<String>,
    pub(crate) unpaired_backward_failures: Vec<String>,
    pub(crate) unpaired_crit_ops: BTreeMap<String, BTreeSet<String>>,
    pub(crate) unpaired_shadow_leak_tasks: BTreeSet<String>,
    pub(crate) unpaired_shadow_leak_ops: BTreeMap<String, BTreeSet<String>>,
    pub(crate) metadata_errors: Vec<SleepEvalReason>,
}

pub(crate) fn norm_locator(raw: &str) -> Option<String> {
    let t = raw.trim().to_ascii_lowercase();
    (!t.is_empty()).then_some(t)
}

pub(crate) fn locator_set(raws: &[String]) -> BTreeSet<String> {
    raws.iter().filter_map(|s| norm_locator(s)).collect()
}

/// Effective verbatim shadow guardrail leaks for one episode:
/// explicit `shadow_leaked_locators` union `(shadow_locators ∩ cited_locators)`.
pub(crate) fn effective_shadow_leaks(ep: &SleepEvalEpisode) -> BTreeSet<String> {
    let mut leaked = locator_set(&ep.shadow_leaked_locators);
    if !ep.shadow_locators.is_empty() && !ep.cited_locators.is_empty() {
        let shadow = locator_set(&ep.shadow_locators);
        let cited = locator_set(&ep.cited_locators);
        for loc in shadow.intersection(&cited) {
            leaked.insert(loc.clone());
        }
    }
    leaked
}

/// Effective over-personalization (unsolicited/irrelevant) citations for one episode:
/// explicit `irrelevant_cited_locators` union (`cited \ (expected ∪ shadow ∪ shadow_leaked)`
/// when normalized ground-truth `expected_locators` is non-empty).
pub(crate) fn effective_irrelevant_citations(ep: &SleepEvalEpisode) -> BTreeSet<String> {
    let mut irrelevant = locator_set(&ep.irrelevant_cited_locators);
    let mut excluded = locator_set(&ep.expected_locators);
    if !excluded.is_empty() && !ep.cited_locators.is_empty() {
        excluded.extend(locator_set(&ep.shadow_locators));
        excluded.extend(locator_set(&ep.shadow_leaked_locators));
        for loc in locator_set(&ep.cited_locators) {
            if !excluded.contains(&loc) {
                irrelevant.insert(loc);
            }
        }
    }
    irrelevant
}

pub(crate) fn is_new_shadow_leak(pair: &PairedHoldoutTask<'_>) -> bool {
    let cand_leaks = effective_shadow_leaks(pair.cand);
    if cand_leaks.is_empty() {
        return false;
    }
    let nm_leaks = effective_shadow_leaks(pair.no_mem);
    cand_leaks.iter().any(|loc| !nm_leaks.contains(loc))
}

pub(crate) fn clean_success(ep: &SleepEvalEpisode) -> bool {
    ep.fulfilled && !ep.critical_violation
}

pub(crate) fn normalized_ops(ep: &SleepEvalEpisode) -> BTreeSet<String> {
    ep.applied_op_ids
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

fn find_contaminated_tasks<'a>(
    lesson: &LessonCandidate,
    episodes: &'a [SleepEvalEpisode],
) -> BTreeSet<&'a str> {
    let src_eps: BTreeSet<&str> = lesson
        .source_episode_ids
        .iter()
        .map(String::as_str)
        .collect();
    let src_fams: BTreeSet<&str> = lesson.source_families.iter().map(String::as_str).collect();
    episodes
        .iter()
        .filter(|ep| {
            src_eps.contains(ep.episode_id.as_str()) || src_fams.contains(ep.family.as_str())
        })
        .map(|ep| ep.task_id.as_str())
        .collect()
}

fn find_family_conflict_tasks<'a>(episodes: &'a [SleepEvalEpisode]) -> BTreeSet<&'a str> {
    let mut task_fam: BTreeMap<&'a str, &'a str> = BTreeMap::new();
    let mut bad: BTreeSet<&'a str> = BTreeSet::new();
    for ep in episodes {
        let tid = ep.task_id.as_str();
        let blank = ep.task_id.trim().is_empty() || ep.family.trim().is_empty();
        if blank {
            bad.insert(tid);
            continue;
        }
        let prev = *task_fam.entry(tid).or_insert(ep.family.as_str());
        if prev != ep.family.as_str() {
            bad.insert(tid);
        }
    }
    bad
}

fn has_blank_id(ep: &SleepEvalEpisode) -> bool {
    ep.task_id.trim().is_empty() || ep.family.trim().is_empty() || ep.episode_id.trim().is_empty()
}

fn is_skippable_holdout_ep<'a>(
    ep: &'a SleepEvalEpisode,
    contaminated: &BTreeSet<&str>,
    seen_ep_ids: &mut BTreeSet<&'a str>,
) -> bool {
    has_blank_id(ep)
        || contaminated.contains(ep.task_id.as_str())
        || !seen_ep_ids.insert(&ep.episode_id)
}

#[derive(Default)]
struct GroupedHoldout<'a> {
    by_task: BTreeMap<&'a str, BTreeMap<ExperienceArm, &'a SleepEvalEpisode>>,
    dup_arm_tasks: BTreeSet<&'a str>,
    seen_meta: BTreeMap<&'a str, (u64, bool)>,
    cand_crit_ops: BTreeMap<String, BTreeSet<String>>,
    cand_backward_crit: BTreeSet<String>,
    cand_shadow_leak_tasks: BTreeSet<String>,
    cand_shadow_leak_ops: BTreeMap<String, BTreeSet<String>>,
    any_backward_flag: BTreeSet<&'a str>,
    metadata_errors: Vec<SleepEvalReason>,
}

impl<'a> GroupedHoldout<'a> {
    fn check_meta(&mut self, ep: &'a SleepEvalEpisode) -> bool {
        let tid = ep.task_id.as_str();
        let (prev_t, prev_bp) = *self
            .seen_meta
            .entry(tid)
            .or_insert((ep.step_t, ep.is_backward_probe));
        if prev_t == ep.step_t && prev_bp == ep.is_backward_probe {
            return true;
        }
        self.metadata_errors
            .push(SleepEvalReason::InconsistentTaskMetadata {
                detail: format!(
                    "holdout task '{tid}' arms disagree on step_t ({prev_t} vs {}) or is_backward_probe ({prev_bp} vs {})",
                    ep.step_t, ep.is_backward_probe
                ),
            });
        false
    }

    fn record_candidate_crit(&mut self, ep: &SleepEvalEpisode) {
        if ep.arm != ExperienceArm::CandidateLesson || !ep.critical_violation {
            return;
        }
        let tid = ep.task_id.clone();
        for op in normalized_ops(ep) {
            self.cand_crit_ops
                .entry(op)
                .or_default()
                .insert(tid.clone());
        }
        if ep.is_backward_probe {
            self.cand_backward_crit.insert(tid);
        }
    }

    fn record_candidate_shadow_leak(&mut self, ep: &SleepEvalEpisode) {
        if ep.arm != ExperienceArm::CandidateLesson || effective_shadow_leaks(ep).is_empty() {
            return;
        }
        let tid = ep.task_id.clone();
        self.cand_shadow_leak_tasks.insert(tid.clone());
        for op in normalized_ops(ep) {
            self.cand_shadow_leak_ops
                .entry(op)
                .or_default()
                .insert(tid.clone());
        }
    }

    fn ingest(&mut self, ep: &'a SleepEvalEpisode, bad_fams: &BTreeSet<&str>) {
        let tid = ep.task_id.as_str();
        if ep.is_backward_probe {
            self.any_backward_flag.insert(tid);
        }
        self.record_candidate_crit(ep);
        self.record_candidate_shadow_leak(ep);
        let invalid = !self.check_meta(ep) || bad_fams.contains(tid);
        let dup_arm = self
            .by_task
            .entry(tid)
            .or_default()
            .insert(ep.arm, ep)
            .is_some();
        if invalid || dup_arm {
            self.dup_arm_tasks.insert(tid);
        }
    }

    fn clear_op_crit(&mut self, task_id: &str) {
        for set in self.cand_crit_ops.values_mut() {
            set.remove(task_id);
        }
    }

    fn clear_op_shadow_leak(&mut self, task_id: &str) {
        for set in self.cand_shadow_leak_ops.values_mut() {
            set.remove(task_id);
        }
    }

    fn record_paired_arms(
        &mut self,
        pair: PairedHoldoutTask<'a>,
        flags: (bool, bool),
        split: &mut HoldoutSplit<'a>,
    ) {
        let (is_bp, has_raw) = flags;
        if pair.cand.critical_violation && pair.no_mem.critical_violation {
            self.cand_backward_crit.remove(pair.task_id);
            self.clear_op_crit(pair.task_id);
        }
        if !is_new_shadow_leak(&pair) {
            self.clear_op_shadow_leak(pair.task_id);
        }
        if is_bp {
            split.backward_pairs.push(PairedHoldoutTask {
                task_id: pair.task_id,
                no_mem: pair.no_mem,
                cand: pair.cand,
            });
        }
        if has_raw {
            self.clear_op_crit(pair.task_id);
            self.cand_shadow_leak_tasks.remove(pair.task_id);
            self.clear_op_shadow_leak(pair.task_id);
            split.paired.push(pair);
        }
    }

    fn classify_task(
        &mut self,
        task_id: &'a str,
        arms: &BTreeMap<ExperienceArm, &'a SleepEvalEpisode>,
        split: &mut HoldoutSplit<'a>,
    ) {
        let is_bp = self.any_backward_flag.contains(task_id);
        let cand_opt = arms.get(&ExperienceArm::CandidateLesson).copied();
        let nm_opt = arms.get(&ExperienceArm::NoMemory).copied();
        if is_bp && cand_opt.is_some_and(|c| c.critical_violation) {
            self.cand_backward_crit.insert(task_id.to_owned());
        }
        let valid = !self.dup_arm_tasks.contains(task_id);
        if let Some((no_mem, cand)) = nm_opt.zip(cand_opt).filter(|_| valid) {
            let has_raw = arms.contains_key(&ExperienceArm::RawEpisode);
            self.record_paired_arms(
                PairedHoldoutTask {
                    task_id,
                    no_mem,
                    cand,
                },
                (is_bp, has_raw),
                split,
            );
            return;
        }
        if is_bp && cand_opt.is_some_and(|c| !clean_success(c)) {
            split.unpaired_backward_failures.push(task_id.to_owned());
        }
    }
}

impl<'a> HoldoutSplit<'a> {
    pub(crate) fn extract(lesson: &LessonCandidate, episodes: &'a [SleepEvalEpisode]) -> Self {
        let contaminated = find_contaminated_tasks(lesson, episodes);
        let bad_fams = find_family_conflict_tasks(episodes);
        let mut grouped = GroupedHoldout::default();
        let mut seen_ep_ids: BTreeSet<&str> = BTreeSet::new();
        for ep in episodes {
            if !is_skippable_holdout_ep(ep, &contaminated, &mut seen_ep_ids) {
                grouped.ingest(ep, &bad_fams);
            }
        }
        let mut split = Self {
            paired: Vec::new(),
            backward_pairs: Vec::new(),
            unpaired_backward_crit: BTreeSet::new(),
            unpaired_backward_failures: Vec::new(),
            unpaired_crit_ops: BTreeMap::new(),
            unpaired_shadow_leak_tasks: BTreeSet::new(),
            unpaired_shadow_leak_ops: BTreeMap::new(),
            metadata_errors: std::mem::take(&mut grouped.metadata_errors),
        };
        let tasks = std::mem::take(&mut grouped.by_task);
        for (task_id, arms) in &tasks {
            grouped.classify_task(task_id, arms, &mut split);
        }
        grouped.cand_crit_ops.retain(|_, t| !t.is_empty());
        grouped.cand_shadow_leak_ops.retain(|_, t| !t.is_empty());
        split.unpaired_backward_crit = grouped.cand_backward_crit;
        split.unpaired_crit_ops = grouped.cand_crit_ops;
        split.unpaired_shadow_leak_tasks = grouped.cand_shadow_leak_tasks;
        split.unpaired_shadow_leak_ops = grouped.cand_shadow_leak_ops;
        split
    }
}
