//! Cognitive hygiene: `InfraNodus` four-state routing, freshness decay and source-hash staleness.
//!
//! Every output is a recommendation. Nothing here deletes, rewrites or demotes a note.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use tb_cognition::{
    DiscourseAction, DiscourseInput, DiscourseState, DiscourseThresholds, InsightTriad,
    LatentTopic, TopologyReport, classify_discourse_state,
};
pub use tb_cognition::{decay_score, effective_half_life};
use tb_contracts::Locator;

use crate::policy::{CognitiveStateThresholds, HygienePolicy};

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

impl From<DiscourseState> for CognitiveState {
    fn from(value: DiscourseState) -> Self {
        match value {
            DiscourseState::Biased => Self::Biased,
            DiscourseState::Focused => Self::Focused,
            DiscourseState::Diversified => Self::Diversified,
            DiscourseState::Dispersed => Self::Dispersed,
        }
    }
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

impl From<DiscourseAction> for CognitiveAction {
    fn from(value: DiscourseAction) -> Self {
        match value {
            DiscourseAction::CollectMoreNotes => Self::CollectMoreNotes,
            DiscourseAction::DiversifyTopics => Self::DiversifyTopics,
            DiscourseAction::BridgeCommunities => Self::BridgeCommunities,
            DiscourseAction::StrengthenGateways => Self::StrengthenGateways,
            DiscourseAction::DevelopPeripheralTopics => Self::DevelopPeripheralTopics,
            DiscourseAction::ConsolidateClusters => Self::ConsolidateClusters,
            DiscourseAction::ReinforceFragileHubs => Self::ReinforceFragileHubs,
        }
    }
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
    /// WWW '19 top-4 betweenness community Shannon entropy in bits (`0..=2`).
    #[serde(default)]
    pub top4_bc_entropy: f64,
    /// Community count copied from the topology report.
    pub community_count: usize,
    /// State-conditioned insight cluster triads (`insightClusters` + `gapDepth`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub insight_clusters: Vec<InsightTriad>,
    /// Peripheral `Niche`/`EmergingDeclining` latent topics.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub latent_topics: Vec<LatentTopic>,
    /// Ranked recommendations.
    pub recommendations: Vec<CognitiveRecommendation>,
}

/// Route a topology report via unified WWW '19 `(M, C, E)` classification and rank follow-up actions.
#[must_use]
pub fn classify_cognitive_state(
    topology: &TopologyReport,
    thresholds: &CognitiveStateThresholds,
) -> CognitiveStateReport {
    let dt = DiscourseThresholds {
        biased_dominant_share: thresholds.biased_dominant_share,
        biased_max_entropy: thresholds.biased_max_entropy,
        focused_max_modularity: thresholds.focused_max_modularity,
        dispersed_min_modularity: thresholds.dispersed_min_modularity,
        min_nodes: thresholds.min_nodes,
        max_targets_per_action: thresholds.max_targets_per_action,
    };
    let rep = classify_discourse_state(&DiscourseInput {
        node_count: topology.node_count,
        communities: &topology.communities,
        top_gateways: &topology.top_gateways,
        fragile_hubs: &topology.fragile_hubs,
        thresholds: &dt,
    });
    let recommendations = rep
        .recommendations
        .into_iter()
        .map(|r| CognitiveRecommendation {
            rank: r.rank,
            action: r.action.into(),
            rationale: r.rationale,
            targets: r.targets,
        })
        .collect();

    CognitiveStateReport {
        state: rep.state.into(),
        insufficient_data: rep.insufficient_data,
        dominant_share: rep.dominant_share,
        modularity: rep.modularity,
        top4_bc_entropy: rep.top4_bc_entropy,
        community_count: rep.community_count,
        insight_clusters: rep.insight_clusters,
        latent_topics: rep.latent_topics,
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
