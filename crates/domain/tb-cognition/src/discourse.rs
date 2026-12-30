//! Pure-domain InfraNodus discourse classification, WWW '19 top-4 BC entropy,
//! state-conditioned insight triads, cluster-level conductance gaps, and
//! paragraph/`^block-id` passage anchor extraction (`0` I/O, Miri-clean).

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tb_contracts::{Locator, NodeId};
use tb_graph::TypedLinkGraph;
use tb_syntax::tokenize;

use crate::{
    CallonQuadrant, CommunityReport, CommunitySummary, FragileHub, GapFinding, GatewayRow,
};

pub const CLUSTER_GAPS_SCHEMA_VERSION: &str = "2brain.cluster-gaps/v1";
const CONDUCTANCE_GAP_THRESHOLD: f64 = 0.05;

/// InfraNodus four-state discourse topology classification.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscourseState {
    /// Dominated by one cluster or concentrated betweenness in `<= 1` community.
    Biased,
    /// Tightly knit clusters with low modularity.
    #[default]
    Focused,
    /// Healthy multi-topic balance with strong inter-cluster gateways.
    Diversified,
    /// Fragmented clusters with weak cross-community bridging.
    Dispersed,
}

/// Ranked next move conditioned on the measured discourse state.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscourseAction {
    CollectMoreNotes,
    DiversifyTopics,
    BridgeCommunities,
    StrengthenGateways,
    DevelopPeripheralTopics,
    ConsolidateClusters,
    ReinforceFragileHubs,
}

/// Depth tier for InfraNodus bridge-triad selection.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GapDepthTier {
    InterCluster,
    IntraCluster,
    Peripheral,
}

/// Prompting mode corresponding to InfraNodus research question flows.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionMode {
    Gap,
    Develop,
    Latent,
    Optimize,
}

/// Policy thresholds for [`classify_discourse_state`].
#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DiscourseThresholds {
    pub biased_dominant_share: f64,
    pub biased_max_entropy: f64,
    pub focused_max_modularity: f64,
    pub dispersed_min_modularity: f64,
    pub min_nodes: usize,
    pub max_targets_per_action: usize,
}

impl Default for DiscourseThresholds {
    fn default() -> Self {
        Self {
            biased_dominant_share: 0.6,
            biased_max_entropy: 0.85,
            focused_max_modularity: 0.4,
            dispersed_min_modularity: 0.65,
            min_nodes: 8,
            max_targets_per_action: 5,
        }
    }
}

/// One state-conditioned cluster bridge triad (`insightClusters` + `gapDepth`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InsightTriad {
    pub cluster_ids: Vec<usize>,
    pub anchor_locators: Vec<Locator>,
    pub gap_depth: GapDepthTier,
    pub mode: QuestionMode,
    pub prompt_hint: String,
}

/// Thin or emerging topic (`CallonQuadrant::{Niche, EmergingDeclining}`) surfaced for `latent` exploration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LatentTopic {
    pub community_id: usize,
    pub size: usize,
    pub quadrant: CallonQuadrant,
    pub influence_share: f64,
    pub representatives: Vec<Locator>,
    pub prompt_hint: String,
}

/// Ranked discourse steering recommendation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DiscourseRecommendation {
    pub rank: u32,
    pub action: DiscourseAction,
    pub rationale: String,
    pub targets: Vec<Locator>,
}

/// Combined WWW '19 `(M, C, E)` discourse classification report.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DiscourseStateReport {
    pub state: DiscourseState,
    pub insufficient_data: bool,
    pub dominant_share: f64,
    pub modularity: f64,
    pub top4_bc_entropy: f64,
    pub community_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub insight_clusters: Vec<InsightTriad>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub latent_topics: Vec<LatentTopic>,
    #[serde(default)]
    pub latent_topics_total: usize,
    #[serde(default)]
    pub latent_topics_truncated: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recommendations: Vec<DiscourseRecommendation>,
}

/// One disconnected or low-conductance cluster pair missed by term-overlap gap detection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClusterGap {
    pub question_id: String,
    pub from_community: usize,
    pub to_community: usize,
    pub from_size: usize,
    pub to_size: usize,
    pub from_representatives: Vec<Locator>,
    pub to_representatives: Vec<Locator>,
    pub cross_edges: usize,
    pub conductance: f64,
    pub finding: GapFinding,
}

/// Report of cluster-level structural conductance gaps (`2brain.cluster-gaps/v1`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClusterGapReport {
    pub schema_version: String,
    pub community_count: usize,
    pub evaluated_pairs: usize,
    pub gaps: Vec<ClusterGap>,
    #[serde(default)]
    pub gaps_total: usize,
    #[serde(default)]
    pub gaps_truncated: bool,
}

#[expect(
    clippy::cast_precision_loss,
    reason = "node counts fit well within exact f64 range"
)]
fn share(part: usize, whole: usize) -> f64 {
    if whole == 0 {
        0.0
    } else {
        (part as f64 / whole as f64).clamp(0.0, 1.0)
    }
}

/// Compute WWW '19 Shannon entropy `E` (in bits, `0.0..=2.0`) across the community assignments
/// of up to the top-4 highest-betweenness nodes. Deterministic tie-break by `Locator ASC`.
#[must_use]
pub fn compute_top4_bc_entropy(
    betweenness: &[f64],
    labels: &[usize],
    graph: &TypedLinkGraph,
) -> f64 {
    let mut ranked: Vec<(f64, usize, Option<&Locator>)> = betweenness
        .iter()
        .enumerate()
        .filter(|&(u, &bc)| u < labels.len() && bc.is_finite() && bc > 0.0)
        .map(|(u, &bc)| {
            #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
            let loc = graph.locator(NodeId(u as u32));
            (bc, u, loc)
        })
        .collect();
    if ranked.is_empty() {
        return 0.0;
    }
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.2.cmp(&b.2)));
    ranked.truncate(4);

    let mut counts: BTreeMap<usize, usize> = BTreeMap::new();
    for &(_, u, _) in &ranked {
        *counts.entry(labels[u]).or_insert(0) += 1;
    }
    let total = ranked.len() as f64;
    let mut entropy = 0.0f64;
    for cnt in counts.into_values() {
        let p = cnt as f64 / total;
        if p > 0.0 {
            entropy -= p * p.log2();
        }
    }
    entropy.clamp(0.0, 2.0)
}

/// Group arguments for [`classify_discourse_state`] to keep parameter count compact.
pub struct DiscourseInput<'a> {
    pub node_count: usize,
    pub communities: &'a CommunityReport,
    pub top_gateways: &'a [GatewayRow],
    pub fragile_hubs: &'a [FragileHub],
    pub thresholds: &'a DiscourseThresholds,
}

struct DiscourseSignals {
    insufficient: bool,
    dominant_share: f64,
    has_bc_concentration: bool,
    modularity: f64,
}

/// Classify a topology summary using WWW '19 `(M, C, E)` metrics and emit state-conditioned
/// insight triads, latent peripheral topics, and ranked recommendations.
#[must_use]
pub fn classify_discourse_state(input: &DiscourseInput<'_>) -> DiscourseStateReport {
    let comms = input.communities;
    let dominant_share = share(
        comms.communities.iter().map(|c| c.size).max().unwrap_or(0),
        input.node_count,
    );
    let insufficient =
        input.node_count < input.thresholds.min_nodes || comms.communities.is_empty();
    let has_bc_concentration = !input.top_gateways.is_empty()
        && comms.community_count >= 2
        && comms.top4_bc_entropy.is_finite()
        && comms.top4_bc_entropy <= input.thresholds.biased_max_entropy
        && comms.modularity < input.thresholds.dispersed_min_modularity;

    let signals = DiscourseSignals {
        insufficient,
        dominant_share,
        has_bc_concentration,
        modularity: comms.modularity,
    };
    let state = pick_discourse_state(&signals, input.thresholds);
    let (latent_topics, latent_topics_total) = build_latent_topics(&comms.communities);
    let latent_topics_truncated = latent_topics_total > latent_topics.len();
    let insight_clusters = if insufficient {
        Vec::new()
    } else {
        build_insight_triads(state, &comms.communities, input.top_gateways)
    };
    let recommendations = build_recommendations(input, state, insufficient);

    DiscourseStateReport {
        state,
        insufficient_data: insufficient,
        dominant_share,
        modularity: comms.modularity,
        top4_bc_entropy: comms.top4_bc_entropy,
        community_count: comms.community_count,
        insight_clusters,
        latent_topics,
        latent_topics_total,
        latent_topics_truncated,
        recommendations,
    }
}

fn pick_discourse_state(sig: &DiscourseSignals, t: &DiscourseThresholds) -> DiscourseState {
    if sig.insufficient {
        return DiscourseState::Focused;
    }
    if sig.dominant_share >= t.biased_dominant_share || sig.has_bc_concentration {
        return DiscourseState::Biased;
    }
    if sig.modularity >= t.dispersed_min_modularity {
        return DiscourseState::Dispersed;
    }
    if sig.modularity >= t.focused_max_modularity {
        return DiscourseState::Diversified;
    }
    DiscourseState::Focused
}

fn build_latent_topics(communities: &[CommunitySummary]) -> (Vec<LatentTopic>, usize) {
    let mut latent: Vec<&CommunitySummary> = communities
        .iter()
        .filter(|c| {
            matches!(
                c.quadrant,
                CallonQuadrant::Niche | CallonQuadrant::EmergingDeclining
            )
        })
        .collect();
    latent.sort_by(|a, b| {
        a.influence_share
            .total_cmp(&b.influence_share)
            .then_with(|| a.size.cmp(&b.size))
            .then_with(|| a.id.cmp(&b.id))
    });
    let total = latent.len();
    let items = latent
        .into_iter()
        .take(5)
        .map(|c| {
            let lead = c
                .representatives
                .first()
                .map_or("community", |l| l.path.as_str());
            LatentTopic {
                community_id: c.id,
                size: c.size,
                quadrant: c.quadrant,
                influence_share: c.influence_share,
                representatives: c.representatives.clone(),
                prompt_hint: format!(
                    "Develop peripheral {:?} cluster C{} anchored at '{lead}' (size={}, bc_share={:.2})",
                    c.quadrant, c.id, c.size, c.influence_share
                ),
            }
        })
        .collect();
    (items, total)
}

fn build_insight_triads(
    state: DiscourseState,
    communities: &[CommunitySummary],
    top_gateways: &[GatewayRow],
) -> Vec<InsightTriad> {
    let mut by_size: Vec<&CommunitySummary> = communities.iter().collect();
    by_size.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.id.cmp(&b.id)));
    if by_size.len() < 2 {
        return Vec::new();
    }
    let gateway_locs: Vec<Locator> = top_gateways
        .iter()
        .take(2)
        .map(|g| g.locator.clone())
        .collect();
    match state {
        DiscourseState::Biased => triad_for_biased(&by_size),
        DiscourseState::Dispersed => triad_for_dispersed(&by_size, &gateway_locs),
        DiscourseState::Diversified => triad_for_diversified(&by_size, &gateway_locs),
        DiscourseState::Focused => triad_for_focused(&by_size, &gateway_locs),
    }
}

fn triad_for_biased(by_size: &[&CommunitySummary]) -> Vec<InsightTriad> {
    let dominant = by_size[0];
    let periphery: Vec<&CommunitySummary> = by_size
        .iter()
        .rev()
        .copied()
        .filter(|c| c.id != dominant.id)
        .take(2)
        .collect();
    let mut cluster_ids = vec![dominant.id];
    let mut anchors: Vec<Locator> = dominant.representatives.iter().take(1).cloned().collect();
    for p in periphery {
        cluster_ids.push(p.id);
        anchors.extend(p.representatives.iter().take(1).cloned());
    }
    vec![InsightTriad {
        cluster_ids,
        anchor_locators: anchors,
        gap_depth: GapDepthTier::Peripheral,
        mode: QuestionMode::Latent,
        prompt_hint: "Contrast dominant cluster against under-linked peripheral clusters to break echo-chamber bias.".to_owned(),
    }]
}

fn triad_for_dispersed(
    by_size: &[&CommunitySummary],
    gateway_locs: &[Locator],
) -> Vec<InsightTriad> {
    let take_n = by_size.len().min(3);
    let cluster_ids = by_size.iter().take(take_n).map(|c| c.id).collect();
    let mut anchors: Vec<Locator> = by_size
        .iter()
        .take(take_n)
        .filter_map(|c| c.representatives.first().cloned())
        .collect();
    anchors.extend(gateway_locs.iter().take(1).cloned());
    vec![InsightTriad {
        cluster_ids,
        anchor_locators: anchors,
        gap_depth: GapDepthTier::InterCluster,
        mode: QuestionMode::Gap,
        prompt_hint:
            "Synthesize explicit structural bridges linking the largest disconnected communities."
                .to_owned(),
    }]
}

fn triad_for_diversified(
    by_size: &[&CommunitySummary],
    gateway_locs: &[Locator],
) -> Vec<InsightTriad> {
    let take_n = by_size.len().min(3);
    let cluster_ids = by_size.iter().take(take_n).map(|c| c.id).collect();
    let mut anchors = gateway_locs.to_vec();
    for c in by_size.iter().take(2) {
        if let Some(rep) = c.representatives.first()
            && !anchors.contains(rep)
        {
            anchors.push(rep.clone());
        }
    }
    vec![InsightTriad {
        cluster_ids,
        anchor_locators: anchors,
        gap_depth: GapDepthTier::IntraCluster,
        mode: QuestionMode::Optimize,
        prompt_hint: "Deepen cross-cluster synthesis through conceptual gateways while preserving cluster diversity.".to_owned(),
    }]
}

fn triad_for_focused(by_size: &[&CommunitySummary], gateway_locs: &[Locator]) -> Vec<InsightTriad> {
    let first = by_size[0];
    let second = by_size[by_size.len() - 1];
    let mut anchors: Vec<Locator> = first.representatives.iter().take(1).cloned().collect();
    anchors.extend(second.representatives.iter().take(1).cloned());
    anchors.extend(gateway_locs.iter().take(1).cloned());
    vec![InsightTriad {
        cluster_ids: vec![first.id, second.id],
        anchor_locators: anchors,
        gap_depth: GapDepthTier::InterCluster,
        mode: QuestionMode::Develop,
        prompt_hint: "Expand narrow topic focus by developing links toward outlying clusters."
            .to_owned(),
    }]
}

fn first_reps<'a>(
    communities: impl Iterator<Item = &'a CommunitySummary>,
    limit: usize,
) -> Vec<Locator> {
    communities
        .filter_map(|c| c.representatives.first().cloned())
        .take(limit)
        .collect()
}

struct RecommendationPools {
    largest: Vec<Locator>,
    smallest: Vec<Locator>,
    gateways: Vec<Locator>,
}

fn collect_state_plan(
    state: DiscourseState,
    insufficient: bool,
    pools: RecommendationPools,
) -> Vec<(u8, DiscourseAction, &'static str, Vec<Locator>)> {
    if insufficient {
        return vec![(
            0,
            DiscourseAction::CollectMoreNotes,
            "graph is too small or has no communities to classify reliably",
            Vec::new(),
        )];
    }
    match state {
        DiscourseState::Biased => vec![
            (
                1,
                DiscourseAction::DiversifyTopics,
                "one cluster or gateway concentration dominates; introduce outside topics",
                Vec::new(),
            ),
            (
                2,
                DiscourseAction::DevelopPeripheralTopics,
                "grow smaller peripheral communities to rebalance discourse entropy",
                pools.smallest,
            ),
        ],
        DiscourseState::Dispersed => vec![
            (
                1,
                DiscourseAction::BridgeCommunities,
                "communities are weakly connected; link the largest ones first",
                pools.largest,
            ),
            (
                2,
                DiscourseAction::ConsolidateClusters,
                "scattered small clusters could be merged or cross-linked",
                pools.smallest,
            ),
        ],
        DiscourseState::Diversified => vec![(
            1,
            DiscourseAction::StrengthenGateways,
            "healthy balance; keep reinforcing the conceptual gateways",
            pools.gateways,
        )],
        DiscourseState::Focused => vec![
            (
                1,
                DiscourseAction::BridgeCommunities,
                "few tightly knit topics; bridge them through gateway notes",
                pools.gateways,
            ),
            (
                2,
                DiscourseAction::DevelopPeripheralTopics,
                "extend the periphery to widen coverage",
                pools.smallest,
            ),
        ],
    }
}

fn build_recommendations(
    input: &DiscourseInput<'_>,
    state: DiscourseState,
    insufficient: bool,
) -> Vec<DiscourseRecommendation> {
    let limit = input.thresholds.max_targets_per_action;
    let mut by_size_desc: Vec<&CommunitySummary> = input.communities.communities.iter().collect();
    by_size_desc.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.id.cmp(&b.id)));
    let pools = RecommendationPools {
        largest: first_reps(by_size_desc.iter().copied(), limit),
        smallest: first_reps(by_size_desc.iter().rev().copied(), limit),
        gateways: input
            .top_gateways
            .iter()
            .map(|g| g.locator.clone())
            .take(limit)
            .collect(),
    };
    let mut plan = collect_state_plan(state, insufficient, pools);
    if !insufficient && !input.fragile_hubs.is_empty() {
        plan.push((
            3,
            DiscourseAction::ReinforceFragileHubs,
            "hub notes are single points of failure for connectivity",
            input
                .fragile_hubs
                .iter()
                .map(|h| h.locator.clone())
                .take(limit)
                .collect(),
        ));
    }
    plan.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    plan.into_iter()
        .zip(1_u32..)
        .map(
            |((_, action, rationale, targets), rank)| DiscourseRecommendation {
                rank,
                action,
                rationale: rationale.to_owned(),
                targets,
            },
        )
        .collect()
}

struct CompactedCluster {
    nodes: Vec<usize>,
    volume: usize,
    reps: Vec<Locator>,
}

/// Detect disconnected or near-zero-conductance cluster pairs (`Rule #18` repo-scoped).
///
/// Surfaces community-level structural gaps missed by note-pair term overlap (including isolated
/// topical wings and cross-language EN/RU islands). All results remain hypotheses (`Issue #7`).
#[must_use]
pub fn detect_cluster_gaps(
    graph: &TypedLinkGraph,
    repo_filter: Option<&str>,
    limit: usize,
) -> ClusterGapReport {
    let clamped_limit = limit.clamp(1, 50);
    let (adj, orig_nodes) = crate::build_compacted_adj(graph, repo_filter);
    if orig_nodes.len() < 4 {
        return ClusterGapReport {
            schema_version: CLUSTER_GAPS_SCHEMA_VERSION.to_owned(),
            community_count: 0,
            evaluated_pairs: 0,
            gaps: Vec::new(),
            gaps_total: 0,
            gaps_truncated: false,
        };
    }
    let (labels, _) = crate::detect_connected_communities(&adj, 0x51a7_c0de);
    let clusters = build_compacted_clusters(graph, &adj, &orig_nodes, &labels);
    let community_count = clusters.len();
    let mut gaps = Vec::new();
    let mut evaluated_pairs = 0usize;
    let node_to_cid = map_nodes_to_cluster(&clusters, adj.neighbors.len());

    for i in 0..community_count {
        for j in (i + 1)..community_count {
            evaluated_pairs += 1;
            let cross_edges = count_cross_edges(&adj, &clusters[i].nodes, &node_to_cid, j);
            let min_vol = clusters[i].volume.min(clusters[j].volume).max(1);
            #[expect(clippy::cast_precision_loss, reason = "edge counts fit f64 exactly")]
            let conductance = (cross_edges as f64 / min_vol as f64).clamp(0.0, 1.0);
            if cross_edges > 0 && conductance > CONDUCTANCE_GAP_THRESHOLD {
                continue;
            }
            gaps.push(make_cluster_gap(
                &clusters,
                (i, j),
                cross_edges,
                conductance,
            ));
        }
    }

    gaps.sort_by(|a, b| {
        a.conductance
            .total_cmp(&b.conductance)
            .then_with(|| (b.from_size + b.to_size).cmp(&(a.from_size + a.to_size)))
            .then_with(|| a.question_id.cmp(&b.question_id))
    });
    let gaps_total = gaps.len();
    gaps.truncate(clamped_limit);
    let gaps_truncated = gaps_total > gaps.len();

    ClusterGapReport {
        schema_version: CLUSTER_GAPS_SCHEMA_VERSION.to_owned(),
        community_count,
        evaluated_pairs,
        gaps,
        gaps_total,
        gaps_truncated,
    }
}

fn build_compacted_clusters(
    graph: &TypedLinkGraph,
    adj: &crate::SimpleAdj,
    orig_nodes: &[usize],
    labels: &[usize],
) -> Vec<CompactedCluster> {
    let mut grouped: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (cu, &lbl) in labels.iter().enumerate() {
        grouped.entry(lbl).or_default().push(cu);
    }
    let orig_node_id = |cu: usize| crate::node_id(orig_nodes[cu]);
    let mut clusters: Vec<CompactedCluster> = grouped
        .into_values()
        .filter(|nodes| nodes.len() >= 2)
        .map(|mut nodes| {
            let volume = nodes.iter().map(|&u| adj.neighbors[u].len()).sum();
            nodes.sort_by(|&a, &b| {
                adj.neighbors[b]
                    .len()
                    .cmp(&adj.neighbors[a].len())
                    .then_with(|| {
                        let la = graph.locator(orig_node_id(a));
                        let lb = graph.locator(orig_node_id(b));
                        la.cmp(&lb)
                    })
            });
            let reps = nodes
                .iter()
                .take(3)
                .filter_map(|&cu| graph.locator(orig_node_id(cu)).cloned())
                .collect();
            CompactedCluster {
                nodes,
                volume,
                reps,
            }
        })
        .collect();
    clusters.sort_by(|a, b| {
        b.nodes
            .len()
            .cmp(&a.nodes.len())
            .then_with(|| a.reps.cmp(&b.reps))
    });
    clusters
}

fn map_nodes_to_cluster(clusters: &[CompactedCluster], n: usize) -> Vec<usize> {
    let mut out = vec![usize::MAX; n];
    for (cid, cl) in clusters.iter().enumerate() {
        for &u in &cl.nodes {
            out[u] = cid;
        }
    }
    out
}

fn count_cross_edges(
    adj: &crate::SimpleAdj,
    from_nodes: &[usize],
    node_to_cid: &[usize],
    target_cid: usize,
) -> usize {
    from_nodes
        .iter()
        .flat_map(|&u| adj.neighbors[u].iter())
        .filter(|&&v| node_to_cid.get(v).copied() == Some(target_cid))
        .count()
}

fn make_cluster_gap(
    clusters: &[CompactedCluster],
    (i, j): (usize, usize),
    cross_edges: usize,
    conductance: f64,
) -> ClusterGap {
    let cause_label = if cross_edges == 0 {
        "disconnected_clusters"
    } else {
        "low_conductance_clusters"
    };
    let qid = cluster_gap_id(&clusters[i].reps[0], &clusters[j].reps[0]);
    ClusterGap {
        question_id: qid,
        from_community: i,
        to_community: j,
        from_size: clusters[i].nodes.len(),
        to_size: clusters[j].nodes.len(),
        from_representatives: clusters[i].reps.clone(),
        to_representatives: clusters[j].reps.clone(),
        cross_edges,
        conductance,
        finding: GapFinding {
            cause_kind: "structural_opportunity".to_owned(),
            cause_label: cause_label.to_owned(),
            validity: "hypothesis".to_owned(),
            not_checked: vec![
                "task_relevance".to_owned(),
                "answerability".to_owned(),
                "source_dependence".to_owned(),
            ],
            next_step: "review_or_record_decision".to_owned(),
        },
    }
}

fn cluster_gap_id(a: &Locator, b: &Locator) -> String {
    let (first, second) = if a <= b { (a, b) } else { (b, a) };
    let mut hasher = Sha256::new();
    hasher.update(b"2brain.cluster-gap-id/v1\0");
    for field in [
        first.repo.as_bytes(),
        first.path.as_bytes(),
        second.repo.as_bytes(),
        second.path.as_bytes(),
    ] {
        hasher.update((field.len() as u64).to_le_bytes());
        hasher.update(field);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(16);
    for byte in &digest[..8] {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

struct ParagraphScanState {
    heading: Option<String>,
    buf: String,
    idx: usize,
    scored: Vec<(usize, usize, String)>,
}

impl ParagraphScanState {
    fn flush(&mut self, wanted: &HashSet<String>) {
        if !self.buf.trim().is_empty()
            && let Some(anchor) = trailing_block_id(&self.buf).or_else(|| self.heading.clone())
        {
            let hits = count_distinct_hits(&self.buf, wanted);
            if hits > 0 {
                self.scored.push((hits, self.idx, anchor));
            }
        }
        self.idx += 1;
        self.buf.clear();
    }
}

fn scan_scored_paragraphs(body: &str, wanted: &HashSet<String>) -> Vec<(usize, usize, String)> {
    let mut state = ParagraphScanState {
        heading: None,
        buf: String::new(),
        idx: 0,
        scored: Vec::new(),
    };
    let mut in_fence = false;

    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            state.flush(wanted);
            continue;
        }
        if in_fence {
            continue;
        }
        if let Some(slug) = parse_heading_slug(trimmed) {
            state.flush(wanted);
            state.heading = Some(format!("#{slug}"));
            state.buf.push_str(trimmed);
            state.buf.push(' ');
            continue;
        }
        if trimmed.is_empty() {
            state.flush(wanted);
        } else {
            state.buf.push_str(trimmed);
            state.buf.push(' ');
        }
    }
    state.flush(wanted);
    state.scored
}

/// Extract up to `limit` highest-matching paragraph `^block-id` or `#heading-slug` anchors for
/// `target_terms` from a Markdown body, grounding gaps & bias reports to passages (`0` I/O).
#[must_use]
pub fn extract_passage_anchors(body: &str, target_terms: &[String], limit: usize) -> Vec<String> {
    let empty_input = limit == 0 || body.is_empty();
    if empty_input || target_terms.is_empty() {
        return Vec::new();
    }
    let wanted: HashSet<String> = target_terms
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if wanted.is_empty() {
        return Vec::new();
    }
    let mut scored = scan_scored_paragraphs(body, &wanted);
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut seen = HashSet::new();
    scored
        .into_iter()
        .map(|(_, _, a)| a)
        .filter(|a| seen.insert(a.clone()))
        .take(limit)
        .collect()
}

fn parse_heading_slug(trimmed: &str) -> Option<String> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    let valid_heading = (1..=6).contains(&hashes)
        && trimmed
            .as_bytes()
            .get(hashes)
            .is_some_and(|b| matches!(b, b' ' | b'\t'));
    if !valid_heading {
        return None;
    }
    let title = trimmed[hashes..].trim();
    if title.is_empty() {
        return None;
    }
    let slug: String = title
        .chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let collapsed = slug
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    (!collapsed.is_empty()).then_some(collapsed)
}

fn trailing_block_id(para: &str) -> Option<String> {
    let last = para.split_whitespace().last()?;
    let id = last.strip_prefix('^')?;
    let valid = !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    valid.then(|| format!("^{id}"))
}

fn count_distinct_hits(text: &str, wanted: &HashSet<String>) -> usize {
    let mut matched = HashSet::new();
    for tok in tokenize(text) {
        if wanted.contains(&tok.term) {
            matched.insert(tok.term);
        }
    }
    matched.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tb_syntax::EdgeKind;

    fn loc(repo: &str, path: &str) -> Locator {
        Locator::new(repo, path).unwrap()
    }

    #[test]
    fn top4_bc_entropy_detects_biased_concentration_vs_multi_cluster_balance() {
        let g = TypedLinkGraph::build(
            vec![
                loc("v", "a1.md"),
                loc("v", "a2.md"),
                loc("v", "b1.md"),
                loc("v", "b2.md"),
            ],
            &[],
        );
        // All 4 top-BC nodes sit in community 0 -> entropy = 0.0 bits.
        let concentrated = compute_top4_bc_entropy(&[0.9, 0.8, 0.7, 0.6], &[0, 0, 0, 0], &g);
        assert!(concentrated <= 1e-12);
        // 4 top-BC nodes split evenly across 4 distinct communities -> log2(4) = 2.0 bits.
        let balanced = compute_top4_bc_entropy(&[0.9, 0.8, 0.7, 0.6], &[0, 1, 2, 3], &g);
        assert!((balanced - 2.0).abs() < 1e-9);
    }

    fn add_clique_wing(
        nodes: &mut Vec<Locator>,
        edges: &mut Vec<(Locator, Locator, EdgeKind)>,
        wing: &str,
    ) {
        let wing_nodes: Vec<Locator> = (0..4)
            .map(|i| loc("vault", &format!("{wing}/n{i}.md")))
            .collect();
        nodes.extend(wing_nodes.iter().cloned());
        for i in 0..4 {
            for j in (i + 1)..4 {
                edges.push((
                    wing_nodes[i].clone(),
                    wing_nodes[j].clone(),
                    EdgeKind::Navigational,
                ));
            }
        }
    }

    #[test]
    fn cluster_gaps_surfaces_disconnected_wings_and_isolates_repos() {
        let mut nodes = Vec::new();
        let mut edges = Vec::new();
        add_clique_wing(&mut nodes, &mut edges, "alpha");
        add_clique_wing(&mut nodes, &mut edges, "beta");
        // Earlier-alphabetical revoked repo must not affect `repo_filter = Some("vault")`.
        let rev_a = loc("aaa_secret", "s1.md");
        let rev_b = loc("aaa_secret", "s2.md");
        nodes.extend([rev_a.clone(), rev_b.clone()]);
        edges.push((rev_a, rev_b, EdgeKind::Navigational));

        let graph = TypedLinkGraph::build(nodes, &edges);
        let scoped = detect_cluster_gaps(&graph, Some("vault"), 10);
        assert_eq!(scoped.community_count, 2);
        assert_eq!(scoped.gaps.len(), 1);
        assert_eq!(scoped.gaps[0].cross_edges, 0);
        assert_eq!(scoped.gaps[0].finding.cause_label, "disconnected_clusters");
        assert!(
            scoped.gaps[0]
                .from_representatives
                .iter()
                .all(|l| l.repo == "vault")
        );
    }

    #[test]
    fn passage_anchors_prefers_block_ids_and_falls_back_to_heading_slugs() {
        let body = "# Architecture\n\nOverview paragraph.\n\nByzantine quorum signatures stabilize epochs. ^epoch-proof\n\n# Fallback\n\nEpoch proofs require deterministic hashing.\n";
        let terms = vec![
            "epoch".to_owned(),
            "quorum".to_owned(),
            "byzantine".to_owned(),
        ];
        let anchors = extract_passage_anchors(body, &terms, 3);
        assert_eq!(anchors, vec!["^epoch-proof", "#fallback"]);
    }

    #[test]
    fn wave52b_discourse_latent_topics_reports_total_and_truncated() {
        let communities: Vec<CommunitySummary> = (0..7)
            .map(|i| CommunitySummary {
                id: i,
                size: 3,
                internal_edges: 3,
                external_edges: 0,
                density: 1.0,
                centrality: 0.1,
                influence_share: 0.05 + (i as f64) * 0.01,
                quadrant: CallonQuadrant::Niche,
                representatives: vec![loc("v", &format!("c{i}.md"))],
            })
            .collect();
        let report = CommunityReport {
            modularity: 0.7,
            null_mean_modularity: 0.1,
            null_std_modularity: 0.05,
            modularity_z_score: 12.0,
            mean_nmi: 1.0,
            min_nmi: 1.0,
            top4_bc_entropy: 1.8,
            community_count: communities.len(),
            communities,
            communities_truncated: false,
        };
        let discourse = classify_discourse_state(&DiscourseInput {
            node_count: 21,
            communities: &report,
            top_gateways: &[],
            fragile_hubs: &[],
            thresholds: &DiscourseThresholds::default(),
        });
        assert_eq!(discourse.latent_topics.len(), 5);
        assert_eq!(discourse.latent_topics_total, 7);
        assert!(discourse.latent_topics_truncated);
    }
}
