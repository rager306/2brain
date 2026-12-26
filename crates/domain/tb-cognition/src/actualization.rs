//! Pure-domain Knowledge Actualization Queue & `ReTree` Dependency Cascade Invalidation
//! (`ADR-0014` Wave 44, `0` I/O, Miri-clean).
//!
//! Unifies:
//! - Source-hash drift (`source_hashes` / `source_sha256`)
//! - Change-driven decay (`evolution::SnapshotDiffReport`)
//! - Epistemic contradictions (`claims::ContradictionAuditReport`, quarantined)
//! - Feedback-reinforced exponential half-life decay for non-durable notes (`!is_durable_kind`)
//! - Bounded `ReTree` inbound dependency cascade invalidation (`1..=4` hops)
//! - `R12` negative-memory suppression and material-premise reopening.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tb_contracts::{Locator, NodeId};
use tb_graph::TypedLinkGraph;

use crate::{
    CodeAnchorCheck, CodeAnchorState, ContradictionAuditReport, SnapshotDiffReport,
    is_durable_kind, is_suppressive_decision,
};

pub const ACTUALIZATION_SCHEMA_VERSION: &str = "2brain.actualization/v1";
const MAX_REINFORCEMENTS: u32 = 64;

/// Recorded source hash divergence (`source_hashes` / `source_sha256`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SourceHashDrift {
    pub locator: Locator,
    pub source: String,
    pub recorded: String,
    /// `None` indicates the referenced source was removed.
    pub live: Option<String>,
}

/// Exponential decay parameters matching `HygienePolicy` defaults.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DecayPolicyParams {
    pub half_life_days: BTreeMap<String, f64>,
    pub reinforcement_multiplier: f64,
    pub grace_days: f64,
    pub aging_below: f64,
    pub stale_below: f64,
}

impl Default for DecayPolicyParams {
    fn default() -> Self {
        Self {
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

/// Per-note metadata fed into [`build_actualization_queue`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActualizationNoteInput {
    pub locator: Locator,
    pub sha256: String,
    pub kind: Option<String>,
    pub freshness_class: Option<String>,
    pub current_freshness: Option<String>,
    pub age_days: Option<f64>,
    pub reinforcements: u32,
}

/// Typed evidence explaining why a note requires review or freshness transition.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActualizationReason {
    SourceHashChanged {
        source: String,
        recorded: String,
        live: String,
    },
    SourceHashRemoved {
        source: String,
        recorded: String,
    },
    UpstreamSourceModified {
        sources: Vec<Locator>,
    },
    UpstreamSourceRemoved {
        sources: Vec<Locator>,
    },
    ContradictionActive {
        conflict_id: String,
        conflict_kind: String,
    },
    DependencyCascadeInvalidated {
        root_cause: Locator,
        hop_distance: usize,
        root_reason: String,
    },
    TransientDecay {
        freshness_class: String,
        age_days: f64,
        half_life_days: f64,
        retention: f64,
        bucket: String,
    },
    CodeAnchorMissing {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        symbol: Option<String>,
        detail: String,
    },
    CodeAnchorChanged {
        path: String,
        commit_sha: String,
        detail: String,
    },
    CodeAnchorUnreachableCommit {
        path: String,
        commit_sha: String,
        detail: String,
    },
    TranscriptCitationUnverified {
        citation: String,
        detail: String,
    },
}

/// Safe advisory or quarantine transition recommended for one note.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActualizationAction {
    MarkAging,
    MarkStale,
    RevalidateAgainstSources,
    ResolveContradiction,
    ReviewCascadeImpact,
    FlagCodeDrift,
    SupersedeClaim,
}

/// One prioritized entry in the actualization work queue.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActualizationItem {
    pub locator: Locator,
    pub kind: Option<String>,
    pub durable_kind: bool,
    pub priority: u32,
    pub recommended_action: ActualizationAction,
    pub safe_for_auto_apply: bool,
    pub evidence_fingerprint: String,
    pub reopened: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_decision: Option<String>,
    pub reasons: Vec<ActualizationReason>,
}

/// Aggregate counters over the computed actualization queue.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ActualizationSummary {
    pub total_items: usize,
    pub safe_auto_apply: usize,
    pub quarantined: usize,
    pub cascade_invalidated: usize,
    pub durable_protected: usize,
    pub suppressed_by_negative_memory: usize,
    pub reopened: usize,
}

/// Combined prioritized actualization queue (`2brain.actualization/v1`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActualizationQueueReport {
    pub schema_version: String,
    pub repo_filter: Option<String>,
    pub as_of: Option<String>,
    pub from_ref: Option<String>,
    pub truncated: bool,
    pub summary: ActualizationSummary,
    pub items: Vec<ActualizationItem>,
}

/// Input bundle for [`build_actualization_queue`] (`<= 4` args rule).
pub struct ActualizationRequest<'a> {
    pub graph: &'a TypedLinkGraph,
    pub notes: &'a [ActualizationNoteInput],
    pub source_drifts: &'a [SourceHashDrift],
    pub code_anchor_checks: &'a [CodeAnchorCheck],
    pub contradictions: Option<&'a ContradictionAuditReport>,
    pub snapshot_diff: Option<&'a SnapshotDiffReport>,
    pub prior_decisions: &'a BTreeMap<String, (String, Option<String>)>,
    pub decay_policy: &'a DecayPolicyParams,
    pub repo_filter: Option<&'a str>,
    pub as_of: Option<&'a str>,
    pub from_ref: Option<&'a str>,
    pub max_cascade_hops: usize,
    pub limit: usize,
}

fn pow_u32(mut base: f64, mut exp: u32) -> f64 {
    let mut acc = 1.0;
    while exp > 0 {
        if exp & 1 == 1 {
            acc *= base;
        }
        exp >>= 1;
        if exp > 0 {
            base *= base;
        }
    }
    acc
}

/// Half-life after reinforcement: `base * multiplier^min(reinforcements, 64)` (Miri-clean).
#[must_use]
pub fn effective_half_life(base_days: f64, reinforcements: u32, multiplier: f64) -> f64 {
    if !base_days.is_finite() || base_days <= 0.0 {
        return 0.0;
    }
    let mult = if multiplier.is_finite() && multiplier >= 1.0 {
        multiplier
    } else {
        1.0
    };
    let value = base_days * pow_u32(mult, reinforcements.min(MAX_REINFORCEMENTS));
    if value.is_finite() { value } else { f64::MAX }
}

/// Retention `0.5^(age / half_life)` in `0..=1`.
#[must_use]
pub fn decay_score(age_days: f64, effective_half_life_days: f64) -> f64 {
    let half_life_ok = effective_half_life_days.is_finite() && effective_half_life_days > 0.0;
    if age_days.is_nan() || !half_life_ok {
        return 0.0;
    }
    if age_days <= 0.0 {
        return 1.0;
    }
    if age_days.is_infinite() {
        return 0.0;
    }
    (-age_days / effective_half_life_days)
        .exp2()
        .clamp(0.0, 1.0)
}

#[derive(Default)]
struct CandidateAcc {
    reasons: Vec<ActualizationReason>,
    priority: u32,
    is_cascade_seed: bool,
    seed_label: Option<&'static str>,
}

impl CandidateAcc {
    fn push_reason(
        &mut self,
        reason: ActualizationReason,
        weight: u32,
        seed: Option<&'static str>,
    ) {
        self.priority = self.priority.max(weight);
        if let Some(lbl) = seed {
            self.is_cascade_seed = true;
            if self.seed_label.is_none() {
                self.seed_label = Some(lbl);
            }
        }
        self.reasons.push(reason);
    }
}

/// Build the unified, deterministic, `ReTree`-cascaded actualization queue (`Rule #18` repo-scoped).
#[must_use]
pub fn build_actualization_queue(req: &ActualizationRequest<'_>) -> ActualizationQueueReport {
    let limit = req.limit.clamp(1, 200);
    let max_hops = req.max_cascade_hops.min(4);
    let note_map: BTreeMap<&Locator, &ActualizationNoteInput> = req
        .notes
        .iter()
        .filter(|n| req.repo_filter.is_none_or(|r| n.locator.repo == r))
        .map(|n| (&n.locator, n))
        .collect();

    let mut accs: BTreeMap<Locator, CandidateAcc> = BTreeMap::new();
    let mut durable_protected = 0usize;

    collect_source_drifts(req, &note_map, &mut accs);
    collect_code_anchor_drifts(req, &note_map, &mut accs);
    collect_snapshot_diff(req, &note_map, &mut accs);
    collect_contradictions(req, &note_map, &mut accs);
    durable_protected += collect_transient_decay(req, &note_map, &mut accs);

    let cascade_seeds: Vec<(Locator, &'static str)> = accs
        .iter()
        .filter(|(_, a)| a.is_cascade_seed)
        .map(|(loc, a)| (loc.clone(), a.seed_label.unwrap_or("upstream_invalidated")))
        .collect();
    if max_hops > 0 && !cascade_seeds.is_empty() {
        propagate_retree_cascades(req, &note_map, &cascade_seeds, &mut accs);
    }

    finalize_queue(
        FinalizeQueueCtx {
            req,
            note_map: &note_map,
            durable_protected,
            limit,
        },
        accs,
    )
}

fn collect_source_drifts(
    req: &ActualizationRequest<'_>,
    note_map: &BTreeMap<&Locator, &ActualizationNoteInput>,
    accs: &mut BTreeMap<Locator, CandidateAcc>,
) {
    for drift in req.source_drifts {
        if !note_map.contains_key(&drift.locator) {
            continue;
        }
        let acc = accs.entry(drift.locator.clone()).or_default();
        match &drift.live {
            None => acc.push_reason(
                ActualizationReason::SourceHashRemoved {
                    source: drift.source.clone(),
                    recorded: drift.recorded.clone(),
                },
                95,
                Some("source_hash_removed"),
            ),
            Some(live) => acc.push_reason(
                ActualizationReason::SourceHashChanged {
                    source: drift.source.clone(),
                    recorded: drift.recorded.clone(),
                    live: live.clone(),
                },
                80,
                Some("source_hash_changed"),
            ),
        }
    }
}

fn collect_code_anchor_drifts(
    req: &ActualizationRequest<'_>,
    note_map: &BTreeMap<&Locator, &ActualizationNoteInput>,
    accs: &mut BTreeMap<Locator, CandidateAcc>,
) {
    for check in req.code_anchor_checks {
        if !note_map.contains_key(&check.anchor.locator) {
            continue;
        }
        let detail = check.detail.clone().unwrap_or_default();
        let acc = accs.entry(check.anchor.locator.clone()).or_default();
        match check.state {
            CodeAnchorState::Verified => {}
            CodeAnchorState::MissingFile
            | CodeAnchorState::MissingSymbol
            | CodeAnchorState::InvalidRef => acc.push_reason(
                ActualizationReason::CodeAnchorMissing {
                    path: check.anchor.path.clone(),
                    symbol: check.anchor.symbol.clone(),
                    detail,
                },
                95,
                Some("code_anchor_missing"),
            ),
            CodeAnchorState::CommitChanged => acc.push_reason(
                ActualizationReason::CodeAnchorChanged {
                    path: check.anchor.path.clone(),
                    commit_sha: check.anchor.commit_sha.clone().unwrap_or_default(),
                    detail,
                },
                85,
                Some("code_anchor_changed"),
            ),
            CodeAnchorState::UnreachableCommit => acc.push_reason(
                ActualizationReason::CodeAnchorUnreachableCommit {
                    path: check.anchor.path.clone(),
                    commit_sha: check.anchor.commit_sha.clone().unwrap_or_default(),
                    detail,
                },
                40,
                None,
            ),
        }
    }
}

fn collect_snapshot_diff(
    req: &ActualizationRequest<'_>,
    note_map: &BTreeMap<&Locator, &ActualizationNoteInput>,
    accs: &mut BTreeMap<Locator, CandidateAcc>,
) {
    let Some(diff) = req.snapshot_diff else {
        return;
    };
    for cand in &diff.decay_candidates {
        if !note_map.contains_key(&cand.locator) {
            continue;
        }
        let acc = accs.entry(cand.locator.clone()).or_default();
        let removed: Vec<Locator> = cand
            .removed_sources
            .iter()
            .filter(|s| req.repo_filter.is_none_or(|r| s.repo == r))
            .cloned()
            .collect();
        if !removed.is_empty() {
            acc.push_reason(
                ActualizationReason::UpstreamSourceRemoved { sources: removed },
                95,
                Some("upstream_source_removed"),
            );
        }
        let changed: Vec<Locator> = cand
            .changed_sources
            .iter()
            .filter(|s| req.repo_filter.is_none_or(|r| s.repo == r))
            .cloned()
            .collect();
        if !changed.is_empty() {
            acc.push_reason(
                ActualizationReason::UpstreamSourceModified { sources: changed },
                80,
                Some("upstream_source_modified"),
            );
        }
    }
}

fn collect_contradictions(
    req: &ActualizationRequest<'_>,
    note_map: &BTreeMap<&Locator, &ActualizationNoteInput>,
    accs: &mut BTreeMap<Locator, CandidateAcc>,
) {
    let Some(audit) = req.contradictions else {
        return;
    };
    for item in &audit.conflicts {
        let mut touched = BTreeSet::new();
        for pole in &item.poles {
            if note_map.contains_key(&pole.locator) {
                touched.insert(pole.locator.clone());
            }
        }
        for loc in touched {
            let kind_str = format!("{:?}", item.kind).to_ascii_lowercase();
            accs.entry(loc).or_default().push_reason(
                ActualizationReason::ContradictionActive {
                    conflict_id: item.conflict_id.clone(),
                    conflict_kind: kind_str,
                },
                90,
                Some("contradiction_active"),
            );
        }
    }
}

fn collect_transient_decay(
    req: &ActualizationRequest<'_>,
    note_map: &BTreeMap<&Locator, &ActualizationNoteInput>,
    accs: &mut BTreeMap<Locator, CandidateAcc>,
) -> usize {
    let mut durable_protected = 0usize;
    let p = req.decay_policy;
    for (&loc, note) in note_map {
        if is_durable_kind(note.kind.as_deref()) {
            durable_protected += 1;
            continue;
        }
        let Some(ref class_name) = note.freshness_class else {
            continue;
        };
        let Some(&base_days) = p.half_life_days.get(class_name) else {
            continue;
        };
        let age_days = note.age_days.unwrap_or(0.0);
        if age_days <= p.grace_days {
            continue;
        }
        let hl = effective_half_life(base_days, note.reinforcements, p.reinforcement_multiplier);
        let retention = decay_score(age_days, hl);
        let (bucket, weight, seed) = if retention < p.stale_below {
            ("stale", 65u32, Some("transient_stale"))
        } else if retention < p.aging_below {
            ("aging", 45u32, None)
        } else {
            continue;
        };
        accs.entry(loc.clone()).or_default().push_reason(
            ActualizationReason::TransientDecay {
                freshness_class: class_name.clone(),
                age_days,
                half_life_days: hl,
                retention,
                bucket: bucket.to_owned(),
            },
            weight,
            seed,
        );
    }
    durable_protected
}

struct CascadeFrontier<'a> {
    req: &'a ActualizationRequest<'a>,
    note_map: &'a BTreeMap<&'a Locator, &'a ActualizationNoteInput>,
    root_loc: &'a Locator,
    root_reason: &'a str,
}

struct BfsFrontierState {
    visited: HashSet<NodeId>,
    queue: VecDeque<(NodeId, usize)>,
}

fn expand_retree_neighbors(
    ctx: &CascadeFrontier<'_>,
    (cur_id, depth): (NodeId, usize),
    bfs: &mut BfsFrontierState,
    accs: &mut BTreeMap<Locator, CandidateAcc>,
) {
    let hop = depth + 1;
    let weight = 70u32.saturating_sub(u32::try_from(hop).unwrap_or(u32::MAX).saturating_mul(10));
    for &dep_id in ctx.req.graph.in_neighbors(cur_id).0 {
        if !bfs.visited.insert(dep_id) {
            continue;
        }
        let Some(dep_loc) = ctx.req.graph.locator(dep_id) else {
            continue;
        };
        let in_scope = ctx.req.repo_filter.is_none_or(|r| dep_loc.repo == r)
            && ctx.note_map.contains_key(dep_loc);
        if !in_scope {
            continue;
        }
        accs.entry(dep_loc.clone()).or_default().push_reason(
            ActualizationReason::DependencyCascadeInvalidated {
                root_cause: ctx.root_loc.clone(),
                hop_distance: hop,
                root_reason: ctx.root_reason.to_owned(),
            },
            weight,
            None,
        );
        bfs.queue.push_back((dep_id, hop));
    }
}

fn propagate_retree_cascades(
    req: &ActualizationRequest<'_>,
    note_map: &BTreeMap<&Locator, &ActualizationNoteInput>,
    seeds: &[(Locator, &'static str)],
    accs: &mut BTreeMap<Locator, CandidateAcc>,
) {
    let max_hops = req.max_cascade_hops.min(4);
    for (root_loc, root_reason) in seeds {
        let Some(root_id) = req.graph.node_id(root_loc) else {
            continue;
        };
        let mut bfs = BfsFrontierState {
            visited: HashSet::from([root_id]),
            queue: VecDeque::from([(root_id, 0)]),
        };
        let ctx = CascadeFrontier {
            req,
            note_map,
            root_loc,
            root_reason,
        };
        while let Some((cur_id, depth)) = bfs.queue.pop_front() {
            if depth < max_hops {
                expand_retree_neighbors(&ctx, (cur_id, depth), &mut bfs, accs);
            }
        }
    }
}

fn has_source_drift(reasons: &[ActualizationReason]) -> bool {
    reasons.iter().any(|r| {
        matches!(
            r,
            ActualizationReason::SourceHashChanged { .. }
                | ActualizationReason::SourceHashRemoved { .. }
                | ActualizationReason::UpstreamSourceModified { .. }
                | ActualizationReason::UpstreamSourceRemoved { .. }
        )
    })
}

fn is_already_marked(current_freshness: Option<&str>, allow_aging: bool) -> bool {
    current_freshness.is_some_and(|f| {
        f.eq_ignore_ascii_case("stale") || (allow_aging && f.eq_ignore_ascii_case("aging"))
    })
}

fn decay_or_cascade_action(
    reasons: &[ActualizationReason],
    durable: bool,
    current_freshness: Option<&str>,
) -> (ActualizationAction, bool) {
    let has_stale = reasons.iter().any(
        |r| matches!(r, ActualizationReason::TransientDecay { bucket, .. } if bucket == "stale"),
    );
    if has_stale {
        return (
            ActualizationAction::MarkStale,
            !durable && !is_already_marked(current_freshness, false),
        );
    }
    let has_cascade = reasons
        .iter()
        .any(|r| matches!(r, ActualizationReason::DependencyCascadeInvalidated { .. }));
    if has_cascade && durable {
        return (ActualizationAction::ReviewCascadeImpact, false);
    }
    (
        ActualizationAction::MarkAging,
        !durable && !is_already_marked(current_freshness, true),
    )
}

fn has_fatal_code_drift(reasons: &[ActualizationReason]) -> bool {
    reasons.iter().any(|r| {
        matches!(
            r,
            ActualizationReason::CodeAnchorMissing { .. }
                | ActualizationReason::CodeAnchorChanged { .. }
        )
    })
}

fn has_unreachable_code_commit(reasons: &[ActualizationReason]) -> bool {
    reasons
        .iter()
        .any(|r| matches!(r, ActualizationReason::CodeAnchorUnreachableCommit { .. }))
}

fn classify_action_and_safety(
    reasons: &[ActualizationReason],
    durable: bool,
    current_freshness: Option<&str>,
) -> (ActualizationAction, bool) {
    if reasons
        .iter()
        .any(|r| matches!(r, ActualizationReason::ContradictionActive { .. }))
    {
        return (ActualizationAction::ResolveContradiction, false);
    }
    if has_source_drift(reasons)
        || reasons
            .iter()
            .any(|r| matches!(r, ActualizationReason::TranscriptCitationUnverified { .. }))
    {
        return (ActualizationAction::RevalidateAgainstSources, false);
    }
    if has_fatal_code_drift(reasons) {
        return (ActualizationAction::FlagCodeDrift, !durable);
    }
    let has_decay_or_cascade = reasons.iter().any(|r| {
        matches!(
            r,
            ActualizationReason::TransientDecay { .. }
                | ActualizationReason::DependencyCascadeInvalidated { .. }
        )
    });
    if !has_decay_or_cascade && has_unreachable_code_commit(reasons) {
        return (ActualizationAction::FlagCodeDrift, false);
    }
    decay_or_cascade_action(reasons, durable, current_freshness)
}

struct FinalizeQueueCtx<'a> {
    req: &'a ActualizationRequest<'a>,
    note_map: &'a BTreeMap<&'a Locator, &'a ActualizationNoteInput>,
    durable_protected: usize,
    limit: usize,
}

fn build_summary(
    items: &[ActualizationItem],
    durable_protected: usize,
    suppressed_count: usize,
    reopened_count: usize,
) -> ActualizationSummary {
    let safe_auto_apply = items.iter().filter(|i| i.safe_for_auto_apply).count();
    let cascade_invalidated = items
        .iter()
        .filter(|i| {
            i.reasons
                .iter()
                .any(|r| matches!(r, ActualizationReason::DependencyCascadeInvalidated { .. }))
        })
        .count();
    ActualizationSummary {
        total_items: items.len(),
        safe_auto_apply,
        quarantined: items.len().saturating_sub(safe_auto_apply),
        cascade_invalidated,
        durable_protected,
        suppressed_by_negative_memory: suppressed_count,
        reopened: reopened_count,
    }
}

fn finalize_queue(
    ctx: FinalizeQueueCtx<'_>,
    accs: BTreeMap<Locator, CandidateAcc>,
) -> ActualizationQueueReport {
    let mut items = Vec::new();
    let mut suppressed_count = 0usize;
    let mut reopened_count = 0usize;

    for (loc, acc) in accs {
        let Some(note) = ctx.note_map.get(&loc) else {
            continue;
        };
        let durable = is_durable_kind(note.kind.as_deref());
        let (action, safe) =
            classify_action_and_safety(&acc.reasons, durable, note.current_freshness.as_deref());
        let fp = actualization_evidence_fingerprint(&loc, &note.sha256, &acc.reasons);
        let (suppressed, reopened, prior_decision) =
            evaluate_r12_status(&loc, &fp, ctx.req.prior_decisions);
        if suppressed {
            suppressed_count += 1;
            continue;
        }
        if reopened {
            reopened_count += 1;
        }
        items.push(ActualizationItem {
            locator: loc,
            kind: note.kind.clone(),
            durable_kind: durable,
            priority: acc.priority,
            recommended_action: action,
            safe_for_auto_apply: safe,
            evidence_fingerprint: fp,
            reopened,
            prior_decision,
            reasons: acc.reasons,
        });
    }

    items.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| a.locator.cmp(&b.locator))
    });
    let truncated = items.len() > ctx.limit;
    items.truncate(ctx.limit);
    let summary = build_summary(
        &items,
        ctx.durable_protected,
        suppressed_count,
        reopened_count,
    );
    ActualizationQueueReport {
        schema_version: ACTUALIZATION_SCHEMA_VERSION.to_owned(),
        repo_filter: ctx.req.repo_filter.map(str::to_owned),
        as_of: ctx.req.as_of.map(str::to_owned),
        from_ref: ctx.req.from_ref.map(str::to_owned),
        truncated,
        summary,
        items,
    }
}

fn evaluate_r12_status(
    loc: &Locator,
    fp: &str,
    prior_decisions: &BTreeMap<String, (String, Option<String>)>,
) -> (bool, bool, Option<String>) {
    let qualified = format!("{}::{}", loc.repo, loc.path);
    let found = [&qualified, &loc.path]
        .into_iter()
        .find_map(|k| prior_decisions.get(k));
    let Some((dec, recorded_fp)) = found else {
        return (false, false, None);
    };
    let suppressive = is_suppressive_decision(dec);
    let norm = recorded_fp
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase());
    match norm.as_deref() {
        None if suppressive => (true, false, Some(dec.clone())),
        Some(prev) if prev == fp && suppressive => (true, false, Some(dec.clone())),
        Some(prev) if prev != fp => (false, true, Some(dec.clone())),
        _ => (false, false, Some(dec.clone())),
    }
}

fn hash_field(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn hash_locators(hasher: &mut Sha256, tag: &[u8], sources: &[Locator]) {
    hash_field(hasher, tag);
    for s in sources {
        hash_field(hasher, s.repo.as_bytes());
        hash_field(hasher, s.path.as_bytes());
    }
}

fn hash_decay_reason(hasher: &mut Sha256, reason: &ActualizationReason) {
    let ActualizationReason::TransientDecay {
        freshness_class,
        half_life_days,
        bucket,
        ..
    } = reason
    else {
        return;
    };
    // Omit `retention` (comes from non-exact `exp2()`) and continuous `age_days` so
    // R12 suppressions are platform/Miri-deterministic and reopen on bucket/note/policy change.
    hash_field(hasher, b"decay");
    hash_field(hasher, freshness_class.as_bytes());
    hasher.update(half_life_days.to_bits().to_le_bytes());
    hash_field(hasher, bucket.as_bytes());
}

fn hash_code_or_citation_reason(hasher: &mut Sha256, reason: &ActualizationReason) {
    match reason {
        ActualizationReason::CodeAnchorMissing {
            path,
            symbol,
            detail,
        } => {
            hash_field(hasher, b"code_anchor_missing");
            hash_field(hasher, path.as_bytes());
            match symbol {
                Some(sym) => {
                    hasher.update([1u8]);
                    hash_field(hasher, sym.as_bytes());
                }
                None => hasher.update([0u8]),
            }
            hash_field(hasher, detail.as_bytes());
        }
        ActualizationReason::CodeAnchorChanged {
            path,
            commit_sha,
            detail,
        } => {
            hash_field(hasher, b"code_anchor_changed");
            hash_field(hasher, path.as_bytes());
            hash_field(hasher, commit_sha.as_bytes());
            hash_field(hasher, detail.as_bytes());
        }
        ActualizationReason::CodeAnchorUnreachableCommit {
            path,
            commit_sha,
            detail,
        } => {
            hash_field(hasher, b"code_anchor_unreachable");
            hash_field(hasher, path.as_bytes());
            hash_field(hasher, commit_sha.as_bytes());
            hash_field(hasher, detail.as_bytes());
        }
        ActualizationReason::TranscriptCitationUnverified { citation, detail } => {
            hash_field(hasher, b"transcript_citation_unverified");
            hash_field(hasher, citation.as_bytes());
            hash_field(hasher, detail.as_bytes());
        }
        _ => {}
    }
}

fn hash_reason(hasher: &mut Sha256, reason: &ActualizationReason) {
    match reason {
        ActualizationReason::SourceHashChanged {
            source,
            recorded,
            live,
        } => {
            hash_field(hasher, b"source_hash_changed");
            hash_field(hasher, source.as_bytes());
            hash_field(hasher, recorded.as_bytes());
            hash_field(hasher, live.as_bytes());
        }
        ActualizationReason::SourceHashRemoved { source, recorded } => {
            hash_field(hasher, b"source_hash_removed");
            hash_field(hasher, source.as_bytes());
            hash_field(hasher, recorded.as_bytes());
        }
        ActualizationReason::UpstreamSourceModified { sources } => {
            hash_locators(hasher, b"upstream_modified", sources);
        }
        ActualizationReason::UpstreamSourceRemoved { sources } => {
            hash_locators(hasher, b"upstream_removed", sources);
        }
        ActualizationReason::ContradictionActive {
            conflict_id,
            conflict_kind,
        } => {
            hash_field(hasher, b"contradiction");
            hash_field(hasher, conflict_id.as_bytes());
            hash_field(hasher, conflict_kind.as_bytes());
        }
        ActualizationReason::DependencyCascadeInvalidated {
            root_cause,
            hop_distance,
            root_reason,
        } => {
            hash_field(hasher, b"cascade");
            hash_field(hasher, root_cause.repo.as_bytes());
            hash_field(hasher, root_cause.path.as_bytes());
            hasher.update((*hop_distance as u64).to_le_bytes());
            hash_field(hasher, root_reason.as_bytes());
        }
        ActualizationReason::TransientDecay { .. } => hash_decay_reason(hasher, reason),
        ActualizationReason::CodeAnchorMissing { .. }
        | ActualizationReason::CodeAnchorChanged { .. }
        | ActualizationReason::CodeAnchorUnreachableCommit { .. }
        | ActualizationReason::TranscriptCitationUnverified { .. } => {
            hash_code_or_citation_reason(hasher, reason);
        }
    }
}

/// Length-prefixed 16-hex SHA-256 fingerprint over locator, note revision, and typed reasons.
#[must_use]
pub fn actualization_evidence_fingerprint(
    loc: &Locator,
    note_sha256: &str,
    reasons: &[ActualizationReason],
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"2brain.actualization-fp/v1\0");
    hash_field(&mut hasher, loc.repo.as_bytes());
    hash_field(&mut hasher, loc.path.as_bytes());
    hash_field(&mut hasher, note_sha256.as_bytes());
    hasher.update((reasons.len() as u64).to_le_bytes());
    for reason in reasons {
        hash_reason(&mut hasher, reason);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(16);
    for byte in &digest[..8] {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tb_syntax::EdgeKind;

    fn loc(repo: &str, path: &str) -> Locator {
        Locator::new(repo, path).unwrap()
    }

    fn note(
        repo: &str,
        path: &str,
        kind: Option<&str>,
        age_days: Option<f64>,
    ) -> ActualizationNoteInput {
        ActualizationNoteInput {
            locator: loc(repo, path),
            sha256: format!("sha-{path}"),
            kind: kind.map(str::to_owned),
            freshness_class: age_days.map(|_| "transient".to_owned()),
            current_freshness: None,
            age_days,
            reinforcements: 0,
        }
    }

    fn run_test_queue(
        graph: &TypedLinkGraph,
        notes: &[ActualizationNoteInput],
        drifts: &[SourceHashDrift],
        prior: &BTreeMap<String, (String, Option<String>)>,
    ) -> ActualizationQueueReport {
        let policy = DecayPolicyParams::default();
        build_actualization_queue(&ActualizationRequest {
            graph,
            notes,
            source_drifts: drifts,
            code_anchor_checks: &[],
            contradictions: None,
            snapshot_diff: None,
            prior_decisions: prior,
            decay_policy: &policy,
            repo_filter: Some("vault"),
            as_of: None,
            from_ref: None,
            max_cascade_hops: 2,
            limit: 50,
        })
    }

    fn cascade_fixture() -> (
        TypedLinkGraph,
        Vec<ActualizationNoteInput>,
        Vec<SourceHashDrift>,
    ) {
        let (src, hop1, hop2) = (
            loc("vault", "src.md"),
            loc("vault", "synth1.md"),
            loc("vault", "synth2.md"),
        );
        let (durable, stale, revoked) = (
            loc("vault", "principle.md"),
            loc("vault", "daily.md"),
            loc("secret", "dep.md"),
        );
        let graph = TypedLinkGraph::build(
            vec![
                src.clone(),
                hop1.clone(),
                hop2.clone(),
                durable,
                stale,
                revoked.clone(),
            ],
            &[
                (hop1.clone(), src.clone(), EdgeKind::Navigational),
                (hop2, hop1, EdgeKind::Navigational),
                (revoked, src.clone(), EdgeKind::Navigational),
            ],
        );
        let notes = vec![
            note("vault", "src.md", Some("note"), None),
            note("vault", "synth1.md", Some("insight"), None),
            note("vault", "synth2.md", Some("moc"), None),
            note("vault", "principle.md", Some("principle"), Some(400.0)),
            note("vault", "daily.md", Some("note"), Some(60.0)),
            note("secret", "dep.md", Some("note"), Some(60.0)),
        ];
        let drifts = vec![SourceHashDrift {
            locator: src,
            source: "spec.md".into(),
            recorded: "aaa".into(),
            live: Some("bbb".into()),
        }];
        (graph, notes, drifts)
    }

    #[test]
    fn actualization_propagates_retree_cascades_quarantines_durable_and_isolates_repos() {
        let (graph, notes, drifts) = cascade_fixture();
        let report = run_test_queue(&graph, &notes, &drifts, &BTreeMap::new());
        let (durable, revoked) = (loc("vault", "principle.md"), loc("secret", "dep.md"));
        assert!(
            !report
                .items
                .iter()
                .any(|i| i.locator == durable || i.locator == revoked)
        );
        let h1 = report
            .items
            .iter()
            .find(|i| i.locator == loc("vault", "synth1.md"))
            .unwrap();
        let h2 = report
            .items
            .iter()
            .find(|i| i.locator == loc("vault", "synth2.md"))
            .unwrap();
        let st = report
            .items
            .iter()
            .find(|i| i.locator == loc("vault", "daily.md"))
            .unwrap();
        assert_eq!(
            (h1.recommended_action, h1.safe_for_auto_apply),
            (ActualizationAction::MarkAging, true)
        );
        assert_eq!(
            (h2.recommended_action, h2.safe_for_auto_apply),
            (ActualizationAction::ReviewCascadeImpact, false)
        );
        assert_eq!(st.recommended_action, ActualizationAction::MarkStale);
        assert!(report.summary.durable_protected >= 2);
    }

    #[test]
    fn actualization_r12_suppresses_matching_fingerprint_and_reopens_on_drift() {
        let mut daily = note("vault", "daily.md", Some("note"), Some(60.0));
        let graph = TypedLinkGraph::build(vec![daily.locator.clone()], &[]);
        let empty = BTreeMap::new();
        let baseline_notes = vec![daily.clone()];
        let baseline = run_test_queue(&graph, &baseline_notes, &[], &empty);
        assert_eq!(baseline.items.len(), 1);
        let prior = BTreeMap::from([(
            "vault::daily.md".to_owned(),
            (
                "dismiss".to_owned(),
                Some(baseline.items[0].evidence_fingerprint.clone()),
            ),
        )]);
        let suppressed = run_test_queue(&graph, &baseline_notes, &[], &prior);
        assert!(suppressed.items.is_empty());
        assert_eq!(suppressed.summary.suppressed_by_negative_memory, 1);

        daily.sha256 = "sha-edited-rev2".to_owned();
        let reopened = run_test_queue(&graph, &[daily], &[], &prior);
        assert_eq!(reopened.items.len(), 1);
        assert!(reopened.items[0].reopened);
        assert_eq!(reopened.summary.reopened, 1);
    }

    fn code_anchor_fixture() -> (
        TypedLinkGraph,
        Vec<ActualizationNoteInput>,
        Vec<CodeAnchorCheck>,
    ) {
        let fact_loc = loc("vault", "facts/auth.md");
        let dep_loc = loc("vault", "summary.md");
        let durable_loc = loc("vault", "principles/sec.md");
        let graph = TypedLinkGraph::build(
            vec![fact_loc.clone(), dep_loc.clone(), durable_loc.clone()],
            &[(dep_loc, fact_loc.clone(), EdgeKind::Navigational)],
        );
        let notes = vec![
            note("vault", "facts/auth.md", Some("fact"), None),
            note("vault", "summary.md", Some("note"), None),
            note("vault", "principles/sec.md", Some("principle"), None),
        ];
        let checks = vec![
            CodeAnchorCheck {
                anchor: crate::CodeAnchorRef {
                    locator: fact_loc,
                    path: "src/auth.rs".into(),
                    symbol: Some("verify_jwt".into()),
                    commit_sha: None,
                    line_hint: None,
                },
                state: CodeAnchorState::MissingSymbol,
                detail: Some("symbol 'verify_jwt' not found".into()),
            },
            CodeAnchorCheck {
                anchor: crate::CodeAnchorRef {
                    locator: durable_loc,
                    path: "src/policy.rs".into(),
                    symbol: None,
                    commit_sha: Some("abcdef1".into()),
                    line_hint: None,
                },
                state: CodeAnchorState::CommitChanged,
                detail: Some("changed since abcdef1".into()),
            },
        ];
        (graph, notes, checks)
    }

    #[test]
    fn actualization_surfaces_code_anchor_drift_cascades_and_r12_fingerprint() {
        let (graph, notes, checks) = code_anchor_fixture();
        let fact_loc = loc("vault", "facts/auth.md");
        let durable_loc = loc("vault", "principles/sec.md");
        let policy = DecayPolicyParams::default();
        let report = build_actualization_queue(&ActualizationRequest {
            graph: &graph,
            notes: &notes,
            source_drifts: &[],
            code_anchor_checks: &checks,
            contradictions: None,
            snapshot_diff: None,
            prior_decisions: &BTreeMap::new(),
            decay_policy: &policy,
            repo_filter: Some("vault"),
            as_of: None,
            from_ref: None,
            max_cascade_hops: 2,
            limit: 50,
        });
        let fact_item = report.items.iter().find(|i| i.locator == fact_loc).unwrap();
        let dur_item = report
            .items
            .iter()
            .find(|i| i.locator == durable_loc)
            .unwrap();
        assert_eq!(
            (fact_item.recommended_action, fact_item.safe_for_auto_apply),
            (ActualizationAction::FlagCodeDrift, true)
        );
        assert_eq!(
            (dur_item.recommended_action, dur_item.safe_for_auto_apply),
            (ActualizationAction::FlagCodeDrift, false)
        );
        assert!(
            report
                .items
                .iter()
                .any(|i| i.locator == loc("vault", "summary.md"))
        );

        let prior = BTreeMap::from([(
            "vault::facts/auth.md".to_owned(),
            (
                "dismiss".to_owned(),
                Some(fact_item.evidence_fingerprint.clone()),
            ),
        )]);
        let suppressed = build_actualization_queue(&ActualizationRequest {
            graph: &graph,
            notes: &notes,
            source_drifts: &[],
            code_anchor_checks: &checks,
            contradictions: None,
            snapshot_diff: None,
            prior_decisions: &prior,
            decay_policy: &policy,
            repo_filter: Some("vault"),
            as_of: None,
            from_ref: None,
            max_cascade_hops: 2,
            limit: 50,
        });
        assert!(!suppressed.items.iter().any(|i| i.locator == fact_loc));
    }

    #[test]
    fn unreachable_commit_does_not_mask_stale_decay_and_symbol_presence_is_distinct() {
        let stale_loc = loc("vault", "daily.md");
        let graph = TypedLinkGraph::build(vec![stale_loc.clone()], &[]);
        let notes = vec![note("vault", "daily.md", Some("note"), Some(60.0))];
        let checks = vec![CodeAnchorCheck {
            anchor: crate::CodeAnchorRef {
                locator: stale_loc.clone(),
                path: "src/a.rs".into(),
                symbol: None,
                commit_sha: Some("abcdef1".into()),
                line_hint: None,
            },
            state: CodeAnchorState::UnreachableCommit,
            detail: Some("shallow clone".into()),
        }];
        let policy = DecayPolicyParams::default();
        let report = build_actualization_queue(&ActualizationRequest {
            graph: &graph,
            notes: &notes,
            source_drifts: &[],
            code_anchor_checks: &checks,
            contradictions: None,
            snapshot_diff: None,
            prior_decisions: &BTreeMap::new(),
            decay_policy: &policy,
            repo_filter: Some("vault"),
            as_of: None,
            from_ref: None,
            max_cascade_hops: 2,
            limit: 50,
        });
        assert_eq!(
            report.items[0].recommended_action,
            ActualizationAction::MarkStale
        );
        assert!(report.items[0].safe_for_auto_apply);

        let fp_none = actualization_evidence_fingerprint(
            &stale_loc,
            "sha1",
            &[ActualizationReason::CodeAnchorMissing {
                path: "src/a.rs".into(),
                symbol: None,
                detail: String::new(),
            }],
        );
        let fp_empty = actualization_evidence_fingerprint(
            &stale_loc,
            "sha1",
            &[ActualizationReason::CodeAnchorMissing {
                path: "src/a.rs".into(),
                symbol: Some(String::new()),
                detail: String::new(),
            }],
        );
        assert_ne!(fp_none, fp_empty);
    }
}
