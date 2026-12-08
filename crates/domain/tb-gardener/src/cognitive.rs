//! Cognitive hygiene: `InfraNodus` four-state routing, freshness decay and source-hash staleness.
//!
//! Every output is a recommendation. Nothing here deletes, rewrites or demotes a note.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use tb_cognition::{CommunitySummary, TopologyReport};
use tb_contracts::Locator;

use crate::policy::{CognitiveStateThresholds, HygienePolicy};

/// Cap on the reinforcement exponent so the half-life stays finite.
const MAX_REINFORCEMENTS: u32 = 64;

/// `InfraNodus` discourse state of a knowledge graph.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CognitiveState {
    /// One community dominates.
    Biased,
    /// Few tightly knit topics, low modularity.
    Focused,
    /// Several connected topics: the healthy middle.
    Diversified,
    /// Many weakly connected clusters.
    Dispersed,
}

/// Suggested next move for the gardener.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CognitiveAction {
    /// The graph is too small to judge; keep capturing notes.
    CollectMoreNotes,
    /// Introduce topics outside the dominant community.
    DiversifyTopics,
    /// Add links between separate communities.
    BridgeCommunities,
    /// Keep reinforcing existing conceptual gateways.
    StrengthenGateways,
    /// Grow thin outlying communities.
    DevelopPeripheralTopics,
    /// Merge or cross-link scattered small clusters.
    ConsolidateClusters,
    /// Add redundant links around single-point-of-failure hubs.
    ReinforceFragileHubs,
}

/// One ranked recommendation (rank 1 is most urgent).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CognitiveRecommendation {
    /// 1-based rank.
    pub rank: u32,
    /// Suggested action.
    pub action: CognitiveAction,
    /// Why this action fits the measured state.
    pub rationale: String,
    /// Representative notes to start from (bounded by policy).
    pub targets: Vec<Locator>,
}

/// Result of [`classify_cognitive_state`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CognitiveStateReport {
    /// Routed state.
    pub state: CognitiveState,
    /// `true` when the graph is below `min_nodes` or has no communities.
    pub insufficient_data: bool,
    /// Largest-community node share in `0..=1`.
    pub dominant_share: f64,
    /// Modularity copied from the topology report.
    pub modularity: f64,
    /// Community count copied from the topology report.
    pub community_count: usize,
    /// Ranked recommendations.
    pub recommendations: Vec<CognitiveRecommendation>,
}

fn first_representatives<'a>(
    communities: impl Iterator<Item = &'a CommunitySummary>,
    limit: usize,
) -> Vec<Locator> {
    communities
        .filter_map(|c| c.representatives.first().cloned())
        .take(limit)
        .collect()
}

#[expect(
    clippy::cast_precision_loss,
    reason = "node and community sizes are far below 2^52"
)]
fn share(part: usize, whole: usize) -> f64 {
    if whole == 0 {
        0.0
    } else {
        (part as f64 / whole as f64).clamp(0.0, 1.0)
    }
}

/// Route a topology report to one of four states and rank follow-up actions.
///
/// Order of rules: insufficient data → `Focused` + `CollectMoreNotes`; dominant share
/// `>= biased_dominant_share` → `Biased`; modularity `>= dispersed_min_modularity` → `Dispersed`;
/// modularity `>= focused_max_modularity` → `Diversified`; otherwise `Focused`.
#[must_use]
pub fn classify_cognitive_state(
    topology: &TopologyReport,
    thresholds: &CognitiveStateThresholds,
) -> CognitiveStateReport {
    let communities = &topology.communities;
    let largest = communities
        .communities
        .iter()
        .map(|c| c.size)
        .max()
        .unwrap_or(0);
    let dominant_share = share(largest, topology.node_count);
    let insufficient =
        topology.node_count < thresholds.min_nodes || communities.communities.is_empty();
    let limit = thresholds.max_targets_per_action;

    let mut by_size_desc: Vec<&CommunitySummary> = communities.communities.iter().collect();
    by_size_desc.sort_by(|a, b| b.size.cmp(&a.size).then(a.id.cmp(&b.id)));
    let largest_targets = first_representatives(by_size_desc.iter().copied(), limit);
    let smallest_targets = first_representatives(by_size_desc.iter().rev().copied(), limit);
    let gateway_targets: Vec<Locator> = topology
        .top_gateways
        .iter()
        .map(|g| g.locator.clone())
        .take(limit)
        .collect();

    let state;
    let mut plan: Vec<(u8, CognitiveAction, &str, Vec<Locator>)> = Vec::new();
    if insufficient {
        state = CognitiveState::Focused;
        plan.push((
            0,
            CognitiveAction::CollectMoreNotes,
            "graph is too small or has no communities to classify reliably",
            Vec::new(),
        ));
    } else if dominant_share >= thresholds.biased_dominant_share {
        state = CognitiveState::Biased;
        plan.push((
            1,
            CognitiveAction::DiversifyTopics,
            "one community holds most notes; introduce topics outside it",
            Vec::new(),
        ));
        plan.push((
            2,
            CognitiveAction::DevelopPeripheralTopics,
            "grow the smaller communities to rebalance the graph",
            smallest_targets,
        ));
    } else if communities.modularity >= thresholds.dispersed_min_modularity {
        state = CognitiveState::Dispersed;
        plan.push((
            1,
            CognitiveAction::BridgeCommunities,
            "communities are weakly connected; link the largest ones first",
            largest_targets,
        ));
        plan.push((
            2,
            CognitiveAction::ConsolidateClusters,
            "scattered small clusters could be merged or cross-linked",
            smallest_targets,
        ));
    } else if communities.modularity >= thresholds.focused_max_modularity {
        state = CognitiveState::Diversified;
        plan.push((
            1,
            CognitiveAction::StrengthenGateways,
            "healthy balance; keep reinforcing the conceptual gateways",
            gateway_targets,
        ));
    } else {
        state = CognitiveState::Focused;
        plan.push((
            1,
            CognitiveAction::BridgeCommunities,
            "few tightly knit topics; bridge them through gateway notes",
            gateway_targets,
        ));
        plan.push((
            2,
            CognitiveAction::DevelopPeripheralTopics,
            "extend the periphery to widen coverage",
            smallest_targets,
        ));
    }
    if !insufficient && !topology.fragile_hubs.is_empty() {
        plan.push((
            3,
            CognitiveAction::ReinforceFragileHubs,
            "hub notes are single points of failure for connectivity",
            topology
                .fragile_hubs
                .iter()
                .map(|h| h.locator.clone())
                .take(limit)
                .collect(),
        ));
    }
    plan.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    let recommendations = plan
        .into_iter()
        .zip(1_u32..)
        .map(
            |((_, action, rationale, targets), rank)| CognitiveRecommendation {
                rank,
                action,
                rationale: rationale.to_owned(),
                targets,
            },
        )
        .collect();

    CognitiveStateReport {
        state,
        insufficient_data: insufficient,
        dominant_share,
        modularity: communities.modularity,
        community_count: communities.community_count,
        recommendations,
    }
}

/// Freshness recommendation. Advisory only: a note is never deleted on this basis.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecayRecommendation {
    /// Fresh enough.
    Current,
    /// Worth re-checking soon.
    Aging,
    /// Queue for human or agent review.
    Stale,
}

impl DecayRecommendation {
    /// Bucket a retention score.
    #[must_use]
    pub fn from_retention(retention: f64, aging_below: f64, stale_below: f64) -> Self {
        if retention < stale_below {
            Self::Stale
        } else if retention < aging_below {
            Self::Aging
        } else {
            Self::Current
        }
    }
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

/// Half-life after reinforcement: `base * multiplier^min(reinforcements, 64)`.
///
/// Uses deterministic pure-Rust exponentiation by squaring so identical inputs are bit-exact
/// across native targets and Miri. Invalid inputs fail safe: a non-positive or non-finite
/// `base_days` yields `0.0` (everything decays immediately), a multiplier below 1 or non-finite
/// is treated as 1.
#[must_use]
pub fn effective_half_life(base_days: f64, reinforcements: u32, multiplier: f64) -> f64 {
    if !base_days.is_finite() || base_days <= 0.0 {
        return 0.0;
    }
    let multiplier = if multiplier.is_finite() && multiplier >= 1.0 {
        multiplier
    } else {
        1.0
    };
    let exponent = reinforcements.min(MAX_REINFORCEMENTS);
    let value = base_days * pow_u32(multiplier, exponent);
    if value.is_finite() { value } else { f64::MAX }
}

/// Retention `0.5^(age / half_life)` in `0..=1`.
///
/// Age `<= 0` (including future-dated notes) retains `1.0`; a non-finite age or a non-positive
/// half-life retains `0.0`.
#[must_use]
pub fn decay_score(age_days: f64, effective_half_life: f64) -> f64 {
    if age_days.is_nan() || !effective_half_life.is_finite() || effective_half_life <= 0.0 {
        return 0.0;
    }
    if age_days <= 0.0 {
        return 1.0;
    }
    if age_days.is_infinite() {
        return 0.0;
    }
    (-age_days / effective_half_life).exp2().clamp(0.0, 1.0)
}

/// Decay verdict for one note.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DecayAssessment {
    /// Freshness class that matched the policy.
    pub freshness_class: String,
    /// Effective half-life in days after reinforcement.
    pub half_life_days: f64,
    /// Retention in `0..=1`.
    pub retention: f64,
    /// Advisory bucket.
    pub recommendation: DecayRecommendation,
}

/// Assess one note. Classes without a policy half-life (durable notes) return `None`.
#[must_use]
pub fn assess_decay(
    freshness_class: &str,
    age_days: f64,
    reinforcements: u32,
    policy: &HygienePolicy,
) -> Option<DecayAssessment> {
    let base = *policy.half_life_days.get(freshness_class)?;
    let half_life = effective_half_life(base, reinforcements, policy.reinforcement_multiplier);
    let retention = decay_score(age_days, half_life);
    let within_grace = age_days <= policy.grace_days;
    let recommendation = if within_grace {
        DecayRecommendation::Current
    } else {
        DecayRecommendation::from_retention(retention, policy.aging_below, policy.stale_below)
    };
    Some(DecayAssessment {
        freshness_class: freshness_class.to_owned(),
        half_life_days: half_life,
        retention,
        recommendation,
    })
}

/// One source whose recorded hash no longer matches the live state.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(tag = "change", rename_all = "snake_case")]
pub enum StalenessChange {
    /// Present in both with different hashes.
    Changed {
        /// Source identifier.
        source: String,
        /// Hash recorded in the note.
        recorded: String,
        /// Hash of the live source.
        live: String,
    },
    /// Recorded but no longer present live.
    Removed {
        /// Source identifier.
        source: String,
        /// Hash recorded in the note.
        recorded: String,
    },
    /// Present live but never recorded.
    Added {
        /// Source identifier.
        source: String,
        /// Hash of the live source.
        live: String,
    },
}

impl StalenessChange {
    /// Source identifier of the change.
    #[must_use]
    pub fn source(&self) -> &str {
        match self {
            Self::Changed { source, .. }
            | Self::Removed { source, .. }
            | Self::Added { source, .. } => source,
        }
    }
}

/// Compare recorded source hashes with live ones. Hex digests compare ASCII-case-insensitively.
/// Output is ordered by source identifier.
#[must_use]
pub fn diff_source_hashes(
    recorded: &BTreeMap<String, String>,
    live: &BTreeMap<String, String>,
) -> Vec<StalenessChange> {
    let sources: BTreeSet<&String> = recorded.keys().chain(live.keys()).collect();
    let mut changes = Vec::new();
    for source in sources {
        match (recorded.get(source), live.get(source)) {
            (Some(old), Some(new)) if !old.trim().eq_ignore_ascii_case(new.trim()) => {
                changes.push(StalenessChange::Changed {
                    source: source.clone(),
                    recorded: old.clone(),
                    live: new.clone(),
                });
            }
            (Some(old), None) => changes.push(StalenessChange::Removed {
                source: source.clone(),
                recorded: old.clone(),
            }),
            (None, Some(new)) => changes.push(StalenessChange::Added {
                source: source.clone(),
                live: new.clone(),
            }),
            _ => {}
        }
    }
    changes
}
