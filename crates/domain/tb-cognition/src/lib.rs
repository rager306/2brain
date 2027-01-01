//! Pure-domain InfraNodus & cognitive analytics over `u32` CSR graphs (0 I/O, Miri-clean).
//!
//! All structural signals are hypotheses, never proof of truth or authorization to mutate
//! (Issue #7). Algorithms implemented:
//! - Exact Brandes betweenness centrality on CSR + Conceptual Gateways (`bc / degree`)
//! - Peel-the-Onion hub masking (`masked: &[bool]`, zero graph mutation)
//! - Deterministic multi-seed connected modularity (Leiden-style refinement) + NMI stability
//! - Configuration null-model Z-score (Maslov-Sneppen degree-preserving double-edge swaps)
//! - Callon Strategic Diagram quadrants (`Motor`, `BasicTransversal`, `Niche`, `EmergingDeclining`)
//! - Dual-Layer Discrepancy (`TypedLinkGraph ⊕ CoWord/Rare-IDF`) + Template Detector +
//!   Anti-Tautology filter + deterministic `QuestionId`
//! - LLM Bias Audit (`audit_response_bias`: source-cluster coverage vs omitted blind spots)

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tb_contracts::{FxHashMap, FxHashSet, Locator, NodeId, fx_hash_map, fx_hash_set_with_capacity};
use tb_graph::TypedLinkGraph;
use tb_search::SearchIndex;
use tb_syntax::tokenize;

pub mod actualization;
pub mod bandit;
pub mod cache;
pub mod claims;
pub mod cochange;
pub mod code_anchors;
pub mod criterion;
pub mod dedup;
pub mod discourse;
pub mod doctor;
pub mod evolution;
pub mod experience;
pub mod experiment;
pub mod extract_errors;
pub mod extract_transcripts;
pub mod health;
pub mod investigation;
pub mod mentions;
pub mod reasoning;
pub mod replay;
pub mod sleep_eval;
mod sleep_eval_discipline;
mod sleep_eval_holdout;
pub mod surprising;

pub use actualization::{
    ACTUALIZATION_SCHEMA_VERSION, ActualizationAction, ActualizationItem, ActualizationNoteInput,
    ActualizationQueueReport, ActualizationReason, ActualizationRequest, ActualizationSummary,
    DecayPolicyParams, SourceHashDrift, actualization_evidence_fingerprint,
    build_actualization_queue, decay_score, effective_half_life,
};
pub use discourse::{
    CLUSTER_GAPS_SCHEMA_VERSION, ClusterGap, ClusterGapReport, DiscourseAction, DiscourseInput,
    DiscourseRecommendation, DiscourseState, DiscourseStateReport, DiscourseThresholds,
    GapDepthTier, InsightTriad, LatentTopic, QuestionMode, classify_discourse_state,
    compute_top4_bc_entropy, detect_cluster_gaps, extract_passage_anchors,
};
pub use extract_errors::{
    DEFAULT_ERROR_FIX, DEFAULT_ERROR_ROOT_CAUSE, ERROR_FIX_EXTRACT_SCHEMA_VERSION, ErrorFixAtom,
    ExtractedErrorEvent, aggregate_error_fix_atoms, is_error_log_level, match_builtin_error_line,
    normalize_error_signature,
};
pub use extract_transcripts::{
    AggregatedTranscriptCorrection, RejectedApproachCandidate,
    TRANSCRIPT_CORRECTIONS_SCHEMA_VERSION, TranscriptDetectionHit, TranscriptDetectorSpec,
    TranscriptStepInput, aggregate_transcript_hits, extract_rejected_approaches,
    is_validation_prose_false_positive, render_correction_markdown,
    render_rejected_approach_markdown, scan_transcript_steps, transcript_detector_specs,
};
pub use reasoning::{
    CrossLayerDiff, REASONING_SCHEMA_VERSION, ReasoningSteeringMode, ReasoningSteeringReport,
    optimize_reasoning,
};

pub use bandit::{
    BANDIT_SCHEMA_VERSION, BANDIT_STATE_SCHEMA_VERSION, BanditConfig, BanditError, BanditReport,
    BanditState, BanditTrial, CascadeTier, DEFAULT_BANDIT_MC_SAMPLES, DEFAULT_COST_PENALTY,
    DEFAULT_CRITICAL_VIOLATION_PENALTY, MAX_BANDIT_MC_SAMPLES, MAX_BANDIT_SEEN_TRIAL_IDS,
    MAX_BANDIT_TRIALS_PER_CALL, TierPosterior, TierSummary, evaluate_bandit_update_and_select,
};
pub use cache::{
    CommunityUpdateMode, DEFAULT_PPR_CACHE_CAPACITY, DEFAULT_PPR_LAZY_CULL_MAX_AGE,
    IncrementalCommunityState, IncrementalCommunityUpdate, PprCacheStats, PprWalkCache,
    compute_ppr_merkle_key, folder_merkle_fingerprints, node_local_fingerprint,
    update_communities_incremental,
};
pub use cochange::{CochangeConfig, CochangeEdge, compute_cochange_edges};
pub use code_anchors::{
    CodeAnchorCheck, CodeAnchorRef, CodeAnchorState, MAX_CODE_ANCHOR_BYTES,
    MAX_CODE_ANCHOR_PATH_BYTES, contains_symbol_identifier, validate_code_anchor_path,
    validate_commit_sha_hex,
};
pub use dedup::{
    DEFAULT_MIN_DUPLICATE_JACCARD, DUPLICATES_SCHEMA_VERSION, DuplicateAuditReport, DuplicatePair,
    MAX_DUPLICATE_PAIRS_LIMIT, MINHASH_SLOTS, MinHashDedupIndex, MinHashSignature, NearDupMatch,
};
pub use doctor::{
    AnchorDriftFinding, BrokenLinkCause, BrokenLinkFinding, CheckCategory, CheckStatus,
    DOCTOR_SCHEMA_VERSION, DoctorCheck, DoctorFinding, DoctorReport, DoctorSummary,
    FUZZY_AUTOFIX_MIN_MARGIN, FUZZY_AUTOFIX_MIN_SCORE, FUZZY_SUGGESTION_MIN_SCORE, FixSafety,
    GovernanceNoteItem, GovernanceTaskItem, HIGH_DEMAND_STUB_THRESHOLD, LinkSuggestion,
    LiveTargetInfo, PLACEHOLDER_DIR_PREFIXES, WorktreeEntry, check_anchor_drift,
    classify_broken_link, evaluate_doctor_dag, evaluate_governance_check,
    evaluate_stale_worktrees_check, is_confident_fuzzy_autofix, is_explicit_placeholder_token,
    is_placeholder_source, levenshtein_distance, normalize_slug_tokens,
    parse_git_worktree_porcelain, parse_git_worktree_porcelain_z, placeholder_ignore_dir,
    suggest_schema_types,
};
pub use health::{
    BlastRadiusEntry, BlastRadiusReport, HealthAxis, HealthGrade, HitsRow, KCoreNode, KCoreReport,
    RISK_ACK_FAN_IN_THRESHOLD, RiskLevel, VaultHealthInput, VaultHealthReport,
    compute_blast_radius, compute_health_grade, compute_hits, compute_k_core, gini_coefficient,
};
pub use replay::{
    AdvisoryAction, DEFAULT_RATIO12_LOW_CONFIDENCE_THRESHOLD, MAX_RATIO12_CAP,
    REPLAY_SCHEMA_VERSION, RankerConfigSnapshot, RankerReplayConfig, RankerReplayReport,
    RankerReplaySummary, ReplayRankedItem, ReplayTaskInput, TaskReplayMetrics,
    WeightRecommendation, compute_ratio12, evaluate_ranker_replay, kendall_tau_b_rankings,
    matches_replay_spec, mrr_at_k, ndcg_at_k,
};
pub use sleep_eval::{
    BackwardTransferReport, DEFAULT_MAX_BACKWARD_REGRESSION, DEFAULT_MAX_OVER_PERSONALIZATION_RATE,
    DEFAULT_MAX_SHADOW_LEAK_RATE, DEFAULT_MIN_COUNTERFACTUAL_SAMPLES, McclRetentionCascade,
    OpAttribution, SLEEP_EVAL_SCHEMA_VERSION, SequentialLiftPoint, SleepEvalEpisode,
    SleepEvalPolicy, SleepEvalReason, SleepEvalReport, UtilizationDisciplineReport,
    evaluate_sleep_continual_learning,
};
pub use surprising::{
    SURPRISING_SCHEMA_VERSION, SurprisingConnection, SurprisingConnectionKind,
    SurprisingConnectionsReport, find_surprising_connections_scoped,
};

pub use claims::{
    AmbiguousClaimRef, ClaimRecord, ContradictionAuditReport, ContradictionItem, ContradictionKind,
    ContradictionPole, Modality, Polarity, TemporalStatus, TemporalSummary, audit_contradictions,
    canonical_pole_origin, conflict_id, is_claim_relevant, parse_iso_date_prefix,
};
pub use criterion::{
    AlternativeAssessment, AlternativeStatus, AtomAssessment, AtomEffect, AtomEvidence, AtomStatus,
    CRITERION_SCHEMA_VERSION, CriterionAlternative, CriterionAssessment, CriterionAtom,
    CriterionFragment, CriterionSpec, QuantityComparator, QuantityConstraint, SufficiencyVerdict,
    evaluate_criterion,
};
pub use evolution::{
    BetweennessMover, DecayCandidate, EdgeDiffEntry, FragilityReport, HubFragilityEntry,
    OVERLOADED_HUB_DEGREE, OVERLOADED_HUB_DETACHED, SnapshotDiffReport, SnapshotNodeMeta,
    TopologyDelta, analyze_fragility, analyze_fragility_scoped, check_hub_overloaded_scoped,
    diff_snapshots, is_durable_kind,
};
pub use experience::{
    EpisodeObservation, ExperienceArm, LessonCandidate, PROMOTION_SCHEMA_VERSION,
    PromotionEvaluation, PromotionPolicy, PromotionReason, PromotionVerdict,
    evaluate_experience_promotion,
};
pub use experiment::{
    EXPERIMENT_SCHEMA_VERSION, ExperimentEvaluation, ExperimentPolicy, ExperimentVerdict,
    OrthogonalSlotCandidate, PairedTaskOutcome, PprConfig, PprRankEntry, PprSolverReport,
    SelectedSlot, SolverStopReason, edge_provenance_weight, evaluate_paired_experiment,
    kernel_weights_iqr, run_bounded_ppr_solver, run_kernel_seeded_ppr,
    run_kernel_seeded_ppr_scoped, run_kernel_seeded_ppr_with_cochange, select_orthogonal_slots,
};
pub use investigation::{
    CandidateRoute, ControllerDecision, InvestigationAttempt, InvestigationBudget,
    InvestigationSession, TerminationReason, route_fingerprint,
};
pub use mentions::{
    DEFAULT_MAX_DF, DEFAULT_MENTION_EXCLUDE_PREFIXES, DEFAULT_MIN_GRAPH_DISTANCE,
    MAX_MATCHES_PER_NOTE, MAX_PHRASE_TOKENS, MAX_PHRASES_PER_TARGET, MAX_TRIE_NODES,
    MENTIONS_SCHEMA_VERSION, MIN_NON_STOPWORD_TOKENS, MIN_PHRASE_TOKENS, MentionNote,
    UnlinkedMention, UnlinkedMentionConfig, UnlinkedMentionReport, detect_unlinked_mentions,
    is_excluded_mention_path, normalize_mention_exclude_prefix,
    shortest_undirected_distance_scoped,
};

/// One node's Brandes centrality and conceptual gateway metrics.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GatewayRow {
    pub locator: Locator,
    pub betweenness: f64,
    pub degree: usize,
    /// `betweenness / max(degree, 1)`: surfaces tight conceptual bridges over star hubs.
    pub gateway_ratio: f64,
}

/// Callon strategic quadrant classification of a community.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallonQuadrant {
    Motor,
    BasicTransversal,
    Niche,
    EmergingDeclining,
}

/// Summary of one connected community discovered in the graph.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CommunitySummary {
    pub id: usize,
    pub size: usize,
    pub internal_edges: usize,
    pub external_edges: usize,
    pub density: f64,
    pub centrality: f64,
    #[serde(default)]
    pub influence_share: f64,
    pub quadrant: CallonQuadrant,
    pub representatives: Vec<Locator>,
}

/// Partition quality report with multi-seed NMI stability and null-model significance.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CommunityReport {
    pub modularity: f64,
    pub null_mean_modularity: f64,
    pub null_std_modularity: f64,
    pub modularity_z_score: f64,
    pub mean_nmi: f64,
    pub min_nmi: f64,
    #[serde(default)]
    pub top4_bc_entropy: f64,
    pub community_count: usize,
    pub communities: Vec<CommunitySummary>,
    #[serde(default)]
    pub communities_truncated: bool,
}

/// Peel-the-Onion report after masking the top-K highest-betweenness hubs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PeelReport {
    pub masked_hubs: Vec<Locator>,
    pub residual_gateways: Vec<GatewayRow>,
    #[serde(default)]
    pub residual_gateways_total: usize,
    #[serde(default)]
    pub residual_gateways_truncated: bool,
    pub residual_community_count: usize,
}

/// Combined topology analysis report (`tb_analyze_topology`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TopologyReport {
    pub node_count: usize,
    pub edge_count: usize,
    pub top_betweenness: Vec<GatewayRow>,
    #[serde(default)]
    pub top_betweenness_total: usize,
    #[serde(default)]
    pub top_betweenness_truncated: bool,
    pub top_gateways: Vec<GatewayRow>,
    #[serde(default)]
    pub top_gateways_total: usize,
    #[serde(default)]
    pub top_gateways_truncated: bool,
    pub communities: CommunityReport,
    pub peel: PeelReport,
    pub fragile_hubs: Vec<FragileHub>,
    #[serde(default)]
    pub fragile_hubs_total: usize,
    #[serde(default)]
    pub fragile_hubs_truncated: bool,
    #[serde(default)]
    pub discourse: DiscourseStateReport,
}

/// Articulation point with high degree whose removal disconnects parts of the knowledge graph.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FragileHub {
    pub locator: Locator,
    pub degree: usize,
}

/// Explicit finding cause & validity envelope (`Issue #7 U7/R11`: a structural gap is always a
/// hypothesis, never proof of missing knowledge or task relevance).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GapFinding {
    pub cause_kind: String,
    pub cause_label: String,
    pub validity: String,
    pub not_checked: Vec<String>,
    pub next_step: String,
}

impl Default for GapFinding {
    fn default() -> Self {
        Self {
            cause_kind: "structural_opportunity".to_owned(),
            cause_label: "lexical_bridge".to_owned(),
            validity: "hypothesis".to_owned(),
            not_checked: vec![
                "task_relevance".to_owned(),
                "answerability".to_owned(),
                "source_dependence".to_owned(),
            ],
            next_step: "review_or_record_decision".to_owned(),
        }
    }
}

/// One candidate structural gap from Dual-Layer Discrepancy (`TypedLinkGraph ⊕ Rare-IDF`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StructuralGap {
    pub question_id: String,
    pub from: Locator,
    pub to: Locator,
    pub graph_distance: Option<usize>,
    pub lexical_similarity: f64,
    pub shared_terms: Vec<String>,
    pub tautology_filtered: bool,
    /// Content-bound digest over `(from, to)` endpoint revisions (`R12`/`AE12` reopening key).
    #[serde(default)]
    pub evidence_fingerprint: String,
    /// `true` when any prior decision (`dismiss`/`defer`/`accept`) was recorded on a different
    /// `evidence_fingerprint` (material premise change reopens review per `R12`/`AE12`).
    #[serde(default)]
    pub reopened: bool,
    /// Prior decision (`dismiss`/`defer`/`accept`) preserved when reopened (`AE12`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_decision: Option<String>,
    /// Explicit structural cause and `hypothesis` validity envelope (`U7`/`R11`).
    #[serde(default)]
    pub finding: GapFinding,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub from_anchors: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub to_anchors: Vec<String>,
}

/// Full structural gap detection report (`tb_detect_gaps`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GapReport {
    pub candidate_pairs_evaluated: usize,
    pub suppressed_by_negative_memory: usize,
    #[serde(default)]
    pub reopened_questions: usize,
    pub filtered_by_anti_tautology: usize,
    pub template_terms_filtered: usize,
    pub gaps: Vec<StructuralGap>,
    #[serde(default)]
    pub gaps_total: usize,
    #[serde(default)]
    pub gaps_truncated: bool,
}

/// Deterministic LLM Bias Audit comparing source context fragments against a draft answer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BiasAuditReport {
    pub sources_total: usize,
    pub sources_covered: usize,
    pub coverage_ratio: f64,
    pub covered: Vec<SourceCoverage>,
    pub blind_spots: Vec<SourceCoverage>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SourceCoverage {
    pub locator: Locator,
    pub matched_terms: usize,
    pub signature_terms: Vec<String>,
    pub overlap_ratio: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matched_anchors: Vec<String>,
}

/// Compact (~400-token) structural contextual hint (`tb_orient`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OrientHint {
    pub node_count: usize,
    pub edge_count: usize,
    pub community_count: usize,
    pub modularity: f64,
    pub modularity_z_score: f64,
    pub mean_nmi: f64,
    pub top_communities: Vec<CommunitySummary>,
    pub top_gateways: Vec<GatewayRow>,
    pub peel_hidden_bridges: Vec<GatewayRow>,
    pub top_gaps: Vec<StructuralGap>,
    pub fragile_hubs: Vec<FragileHub>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discourse_state: Option<DiscourseState>,
    #[serde(default)]
    pub top4_bc_entropy: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub latent_topics: Vec<LatentTopic>,
}

/// Node count above which [`brandes_betweenness`] switches from exact $O(V(V+E))$ Brandes
/// to deterministic sampled Brandes ([`SAMPLED_BRANDES_PIVOTS`] pivots).
pub const SAMPLED_BRANDES_THRESHOLD: usize = 2_000;
/// Deterministic pivot count used by sampled Brandes when `active_nodes > SAMPLED_BRANDES_THRESHOLD`.
pub const SAMPLED_BRANDES_PIVOTS: usize = 256;

/// Unweighted Brandes betweenness centrality on CSR undirected adjacency,
/// respecting an optional `masked` node slice (Peel-the-Onion).
///
/// Exact for `active_nodes <= SAMPLED_BRANDES_THRESHOLD` (`2,000`); deterministically sampled
/// with `SAMPLED_BRANDES_PIVOTS` (`256`) pivots above that threshold to bound worst-case latency.
#[must_use]
pub fn brandes_betweenness(graph: &TypedLinkGraph, masked: Option<&[bool]>) -> Vec<f64> {
    let n = graph.node_count();
    let active = (0..n)
        .filter(|&u| !masked.is_some_and(|m| m.get(u).copied().unwrap_or(false)))
        .count();
    let max_pivots = (active > SAMPLED_BRANDES_THRESHOLD).then_some(SAMPLED_BRANDES_PIVOTS);
    brandes_betweenness_with_pivots(graph, masked, max_pivots)
}

/// Brandes betweenness centrality with an explicit optional pivot cap (`None` = exact).
#[must_use]
pub fn brandes_betweenness_with_pivots(
    graph: &TypedLinkGraph,
    masked: Option<&[bool]>,
    max_pivots: Option<usize>,
) -> Vec<f64> {
    let n = graph.node_count();
    let mut cb = vec![0.0f64; n];
    if n < 3 {
        return cb;
    }

    let is_masked = |u: usize| masked.is_some_and(|m| m.get(u).copied().unwrap_or(false));
    let active = (0..n).filter(|&u| !is_masked(u)).count();
    if active < 3 {
        return cb;
    }

    // Sample pivots strictly from connected unmasked nodes (degree >= 1 in the unmasked subgraph)
    // so sparse/inbox-heavy vaults do not waste pivot budget on isolated degree-0 nodes.
    let mut pivots: Vec<usize> = (0..n)
        .filter(|&u| {
            !is_masked(u)
                && graph
                    .undirected_neighbors(node_id(u))
                    .iter()
                    .any(|&w| !is_masked(w.0 as usize))
        })
        .collect();
    if pivots.is_empty() {
        return cb;
    }

    let connected_count = pivots.len();
    let sample_scale = if let Some(limit) = max_pivots {
        let k = limit.max(1);
        if connected_count > k {
            let mut rng = XorShift64::new(0x6b72_616e_6465_7331);
            rng.shuffle(&mut pivots);
            pivots.truncate(k);
            (connected_count as f64) / (k as f64)
        } else {
            1.0
        }
    } else {
        1.0
    };

    let mut stack: Vec<u32> = Vec::with_capacity(n);
    let mut preds: Vec<Vec<u32>> = vec![Vec::new(); n];
    let mut sigma = vec![0.0f64; n];
    let mut dist = vec![-1i32; n];
    let mut delta = vec![0.0f64; n];
    let mut queue: VecDeque<u32> = VecDeque::with_capacity(n);
    let mut touched: Vec<u32> = Vec::with_capacity(n);

    for s in pivots {
        let s_u32 = node_id(s).0;

        stack.clear();
        touched.clear();
        queue.clear();

        sigma[s] = 1.0;
        dist[s] = 0;
        queue.push_back(s_u32);
        touched.push(s_u32);

        while let Some(v) = queue.pop_front() {
            stack.push(v);
            let d_v = dist[v as usize];
            let sigma_v = sigma[v as usize];
            for &w_id in graph.undirected_neighbors(NodeId(v)) {
                let w = w_id.0 as usize;
                if is_masked(w) {
                    continue;
                }
                if dist[w] < 0 {
                    dist[w] = d_v + 1;
                    queue.push_back(w_id.0);
                    touched.push(w_id.0);
                }
                if dist[w] == d_v + 1 {
                    sigma[w] += sigma_v;
                    preds[w].push(v);
                }
            }
        }

        while let Some(w) = stack.pop() {
            let wi = w as usize;
            let coeff = (1.0 + delta[wi]) / sigma[wi].max(1.0);
            for &v in &preds[wi] {
                delta[v as usize] += sigma[v as usize] * coeff;
            }
            if wi != s {
                cb[wi] += delta[wi];
            }
        }

        // Reset only touched nodes for O(component) cleanup on sparse graphs.
        for &u in &touched {
            let ui = u as usize;
            preds[ui].clear();
            sigma[ui] = 0.0;
            dist[ui] = -1;
            delta[ui] = 0.0;
        }
    }

    // Undirected graph counts each shortest path twice; normalize by 0.5 and by (n-1)(n-2)/2.
    let scale = sample_scale / (((active - 1) as f64) * ((active - 2) as f64));
    for v in &mut cb {
        *v *= scale;
    }
    cb
}

/// Lightweight single-seed community assignment map `Locator -> community_id` in O(E)
/// without running O(V(V+E)) Brandes betweenness or configuration null-model swaps.
#[must_use]
pub fn fast_community_map(graph: &TypedLinkGraph) -> BTreeMap<Locator, usize> {
    fast_community_map_scoped(graph, None)
}

/// Repo-scoped variant of [`fast_community_map`] enforcing Rule #18 isolation:
/// when `repo_filter` is `Some(allowed_repo)`, all nodes outside `allowed_repo` are stripped
/// into a compacted unmasked subgraph before community detection so revoked repositories can
/// neither influence RNG shuffle order, partitions, nor emitted community IDs `0..C-1`.
#[must_use]
pub fn fast_community_map_scoped(
    graph: &TypedLinkGraph,
    repo_filter: Option<&str>,
) -> BTreeMap<Locator, usize> {
    let n = graph.node_count();
    if n == 0 {
        return BTreeMap::new();
    }
    let (adj, orig_nodes) = build_compacted_adj(graph, repo_filter);
    if orig_nodes.is_empty() {
        return BTreeMap::new();
    }
    let (labels, _) = detect_connected_communities(&adj, 0x51a7_c0de);
    let mut out = BTreeMap::new();
    for (compact_u, &cid) in labels.iter().enumerate() {
        let orig_u = orig_nodes[compact_u];
        if let Some(loc) = graph.locator(node_id(orig_u)) {
            out.insert(loc.clone(), cid);
        }
    }
    out
}

/// Lightweight single-seed connected community summary `(community_id, size, anchor_locator)`
/// for fast cold-start orientation (`wakeup`), avoiding O(V(V+E)) Brandes betweenness and
/// configuration null-model swaps.
#[must_use]
pub fn fast_top_communities(
    graph: &TypedLinkGraph,
    limit: usize,
) -> Vec<(usize, usize, Option<Locator>)> {
    fast_top_communities_scoped(graph, None, limit)
}

/// Repo-scoped variant of [`fast_top_communities`] enforcing Rule #18 / Rule #31 isolation:
/// compacts the graph strictly to nodes in `repo_filter` BEFORE community detection so revoked
/// repositories can never alter community IDs, sizes, anchor selection, or shuffle order.
#[must_use]
pub fn fast_top_communities_scoped(
    graph: &TypedLinkGraph,
    repo_filter: Option<&str>,
    limit: usize,
) -> Vec<(usize, usize, Option<Locator>)> {
    if limit == 0 || graph.node_count() == 0 {
        return Vec::new();
    }
    let (adj, orig_nodes) = build_compacted_adj(graph, repo_filter);
    if orig_nodes.is_empty() {
        return Vec::new();
    }
    let (labels, _) = detect_connected_communities(&adj, 0x51a7_c0de);
    let mut members: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (compact_u, &c) in labels.iter().enumerate() {
        members.entry(c).or_default().push(compact_u);
    }
    let mut rows: Vec<(usize, usize, Option<Locator>)> = members
        .into_iter()
        .map(|(cid, nodes)| {
            let best_compact = nodes.iter().copied().max_by(|&a, &b| {
                adj.neighbors[a]
                    .len()
                    .cmp(&adj.neighbors[b].len())
                    .then_with(|| {
                        let la = graph.locator(node_id(orig_nodes[a]));
                        let lb = graph.locator(node_id(orig_nodes[b]));
                        lb.cmp(&la)
                    })
            });
            let anchor =
                best_compact.and_then(|cu| graph.locator(node_id(orig_nodes[cu])).cloned());
            (cid, nodes.len(), anchor)
        })
        .collect();
    rows.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.0.cmp(&b.0))
    });
    rows.truncate(limit);
    rows
}

/// Run full CSR topology analysis: Brandes, Conceptual Gateways, Leiden-connected communities
/// with NMI stability + null-model Z-score + Callon quadrants, Peel-the-Onion, and hub fragility.
#[must_use]
pub fn analyze_topology(
    graph: &TypedLinkGraph,
    peel_top_k: usize,
    top_limit: usize,
) -> TopologyReport {
    let n = graph.node_count();
    let cb = brandes_betweenness(graph, None);

    let mut rows: Vec<GatewayRow> = (0..n)
        .filter_map(|i| {
            let nid = node_id(i);
            let loc = graph.locator(nid)?.clone();
            let deg = graph.undirected_neighbors(nid).len();
            let bc = cb[i];
            let gateway_ratio = if deg > 0 { bc / (deg as f64) } else { 0.0 };
            Some(GatewayRow {
                locator: loc,
                betweenness: bc,
                degree: deg,
                gateway_ratio,
            })
        })
        .collect();

    rows.sort_by(|a, b| {
        b.betweenness
            .total_cmp(&a.betweenness)
            .then_with(|| a.locator.cmp(&b.locator))
    });
    let top_betweenness_total = rows.len();
    let top_betweenness: Vec<GatewayRow> = rows.iter().take(top_limit).cloned().collect();
    let top_betweenness_truncated = top_betweenness_total > top_betweenness.len();

    let (top_gateways, top_gateways_total, top_gateways_truncated) =
        select_top_gateways(&rows, top_limit);

    let peel = build_peel_report(graph, &rows, peel_top_k, top_limit);

    // Multi-seed connected communities + NMI stability + null-model Z-score + Callon quadrants.
    let adj = build_masked_adj(graph, None);
    let communities = analyze_communities(graph, &adj, &cb, 5, 5, top_limit);

    let frag_locs = graph.health().articulation_points;
    let (fragile_hubs, fragile_hubs_total) =
        collect_sorted_fragile_hubs(graph, frag_locs, top_limit);
    let fragile_hubs_truncated = fragile_hubs_total > fragile_hubs.len();
    let discourse = classify_discourse_state(&DiscourseInput {
        node_count: graph.node_count(),
        communities: &communities,
        top_gateways: &top_gateways,
        fragile_hubs: &fragile_hubs,
        thresholds: &DiscourseThresholds::default(),
    });

    TopologyReport {
        node_count: graph.node_count(),
        edge_count: graph.edge_count(),
        top_betweenness,
        top_betweenness_total,
        top_betweenness_truncated,
        top_gateways,
        top_gateways_total,
        top_gateways_truncated,
        communities,
        peel,
        fragile_hubs,
        fragile_hubs_total,
        fragile_hubs_truncated,
        discourse,
    }
}

fn select_top_gateways(rows: &[GatewayRow], top_limit: usize) -> (Vec<GatewayRow>, usize, bool) {
    let mut by_gateway: Vec<GatewayRow> = rows
        .iter()
        .filter(|r| r.betweenness > 0.0)
        .cloned()
        .collect();
    by_gateway.sort_by(|a, b| {
        b.gateway_ratio
            .total_cmp(&a.gateway_ratio)
            .then_with(|| b.betweenness.total_cmp(&a.betweenness))
            .then_with(|| a.locator.cmp(&b.locator))
    });
    let total = by_gateway.len();
    by_gateway.truncate(top_limit);
    let truncated = total > by_gateway.len();
    (by_gateway, total, truncated)
}

fn build_peel_report(
    graph: &TypedLinkGraph,
    rows: &[GatewayRow],
    peel_top_k: usize,
    top_limit: usize,
) -> PeelReport {
    let n = graph.node_count();
    let mut mask = vec![false; n];
    let mut masked_hubs = Vec::new();
    for r in rows.iter().take(peel_top_k) {
        if r.betweenness <= 0.0 {
            break;
        }
        if let Some(id) = graph.node_id(&r.locator) {
            mask[id.0 as usize] = true;
            masked_hubs.push(r.locator.clone());
        }
    }
    let peeled_cb = brandes_betweenness(graph, Some(&mask));
    let mut residual_rows: Vec<GatewayRow> = (0..n)
        .filter(|&i| !mask[i] && peeled_cb[i] > 0.0)
        .filter_map(|i| {
            let nid = node_id(i);
            let loc = graph.locator(nid)?.clone();
            let deg = graph
                .undirected_neighbors(nid)
                .iter()
                .filter(|nid| !mask[nid.0 as usize])
                .count();
            let bc = peeled_cb[i];
            let gateway_ratio = if deg > 0 { bc / (deg as f64) } else { 0.0 };
            Some(GatewayRow {
                locator: loc,
                betweenness: bc,
                degree: deg,
                gateway_ratio,
            })
        })
        .collect();
    residual_rows.sort_by(|a, b| {
        b.gateway_ratio
            .total_cmp(&a.gateway_ratio)
            .then_with(|| b.betweenness.total_cmp(&a.betweenness))
            .then_with(|| a.locator.cmp(&b.locator))
    });
    let residual_adj = build_masked_adj(graph, Some(&mask));
    let (residual_labels, _) = detect_connected_communities(&residual_adj, 0x5eed_cafe_0001);
    let residual_community_count = count_active_communities(&residual_labels, Some(&mask));

    let residual_gateways_total = residual_rows.len();
    let residual_gateways: Vec<GatewayRow> = residual_rows.into_iter().take(top_limit).collect();
    let residual_gateways_truncated = residual_gateways_total > residual_gateways.len();
    PeelReport {
        masked_hubs,
        residual_gateways,
        residual_gateways_total,
        residual_gateways_truncated,
        residual_community_count,
    }
}

fn collect_sorted_fragile_hubs(
    graph: &TypedLinkGraph,
    points: Vec<Locator>,
    top_limit: usize,
) -> (Vec<FragileHub>, usize) {
    let mut hubs: Vec<FragileHub> = points
        .into_iter()
        .filter_map(|loc| {
            let id = graph.node_id(&loc)?;
            let degree = graph.undirected_neighbors(id).len();
            Some(FragileHub {
                locator: loc,
                degree,
            })
        })
        .collect();
    hubs.sort_by(|a, b| {
        b.degree
            .cmp(&a.degree)
            .then_with(|| a.locator.cmp(&b.locator))
    });
    let total = hubs.len();
    hubs.truncate(top_limit);
    (hubs, total)
}

/// Dual-Layer Discrepancy (`TypedLinkGraph ⊕ Rare-IDF`) with Template Detector,
/// Anti-Tautology check, and Negative-Memory suppression (`suppressed_question_ids`).
#[must_use]
pub fn detect_structural_gaps<'a>(
    graph: &TypedLinkGraph,
    search: &SearchIndex,
    docs: impl IntoIterator<Item = (&'a Locator, &'a str)>,
    suppressed_question_ids: &HashSet<String>,
    limit: usize,
) -> GapReport {
    let empty_digests: BTreeMap<Locator, String> = BTreeMap::new();
    let empty_prior: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
    detect_structural_gaps_with_evidence(
        graph,
        search,
        docs,
        &empty_digests,
        suppressed_question_ids,
        &empty_prior,
        limit,
    )
}

/// Shared `R12` helper classifying Negative Memory decisions that suppress resurfacing until
/// an endpoint note edit changes the recorded `evidence_fingerprint`.
#[must_use]
pub(crate) fn is_suppressive_decision(dec: &str) -> bool {
    let trimmed = dec.trim();
    trimmed.eq_ignore_ascii_case("dismiss")
        || trimmed.eq_ignore_ascii_case("defer")
        || trimmed.eq_ignore_ascii_case("keep_separate")
}

/// Dual-Layer Discrepancy with content-bound `evidence_fingerprint` and `R12`/`AE12` reopening:
/// if a previously `dismiss`ed, `defer`red, or `keep_separate` question carries a recorded
/// `evidence_fingerprint` that no longer matches the current `(from, to)` content revisions, it
/// is surfaced with `reopened = true` and `prior_decision = Some(...)` instead of staying suppressed.
#[must_use]
pub fn detect_structural_gaps_with_evidence<'a>(
    graph: &TypedLinkGraph,
    search: &SearchIndex,
    docs: impl IntoIterator<Item = (&'a Locator, &'a str)>,
    doc_digests: &BTreeMap<Locator, String>,
    caller_suppressed_ids: &HashSet<String>,
    prior_decisions: &BTreeMap<String, (String, Option<String>)>,
    limit: usize,
) -> GapReport {
    detect_structural_gaps_with_evidence_scoped(
        graph,
        search,
        docs,
        doc_digests,
        caller_suppressed_ids,
        prior_decisions,
        (None, limit),
    )
}

/// Rule #18 repository-scoped Dual-Layer Discrepancy: masks out-of-scope intermediate graph
/// nodes during shortest-path BFS and confines Anti-Tautology bridge search to `repo_filter`.
#[must_use]
pub fn detect_structural_gaps_with_evidence_scoped<'a>(
    graph: &TypedLinkGraph,
    search: &SearchIndex,
    docs: impl IntoIterator<Item = (&'a Locator, &'a str)>,
    doc_digests: &BTreeMap<Locator, String>,
    caller_suppressed_ids: &HashSet<String>,
    prior_decisions: &BTreeMap<String, (String, Option<String>)>,
    (repo_filter, limit): (Option<&str>, usize),
) -> GapReport {
    let mut doc_list: Vec<(&Locator, &str)> = docs.into_iter().collect();
    doc_list.sort_by(|a, b| a.0.cmp(b.0));
    let n_docs = doc_list.len();
    if n_docs < 2 || limit == 0 {
        return empty_gap_report();
    }

    // 1. Document frequency + Template Detector (reject boilerplate & >25% DF terms)
    //    + compact top-16 rare-term IDF vectors per document.
    //    Fast path: reuse pre-tokenized body postings from `SearchIndex` with zero re-tokenization.
    let max_df = n_docs.div_ceil(4).max(2);
    let mut template_terms_filtered = 0usize;
    let mut doc_vecs: Vec<Vec<(String, f64)>> = Vec::with_capacity(n_docs);
    let mut doc_norms: Vec<f64> = vec![0.0; n_docs];

    let can_use_search_index = !search.is_empty()
        && doc_list
            .iter()
            .all(|(loc, body)| search.body_matches(loc, body));

    let mut used_fast_path = false;
    if can_use_search_index {
        let loc_to_idx: HashMap<&Locator, usize> = doc_list
            .iter()
            .enumerate()
            .map(|(i, (loc, _))| (*loc, i))
            .collect();
        let mut raw_doc_vecs: Vec<Vec<(&str, f64)>> = vec![Vec::new(); n_docs];
        let mut matched: Vec<(usize, u16)> = Vec::new();
        let mut saw_saturated_tf = false;
        let mut fast_template_filtered = 0usize;
        search.for_each_body_term(|term, postings| {
            if saw_saturated_tf || term.chars().count() < 4 || is_template_token(term) {
                return;
            }
            matched.clear();
            for &(loc, tf) in postings {
                if let Some(&idx) = loc_to_idx.get(loc) {
                    if tf == u16::MAX {
                        saw_saturated_tf = true;
                        return;
                    }
                    matched.push((idx, tf));
                }
            }
            let freq = matched.len();
            if freq > max_df {
                fast_template_filtered += 1;
                return;
            }
            if freq < 2 {
                return;
            }
            let idf = ((n_docs as f64 + 1.0) / (freq as f64 + 1.0)).ln() + 1.0;
            for &(idx, tf) in &matched {
                let w = (1.0 + f64::from(tf).ln()) * idf;
                raw_doc_vecs[idx].push((term, w));
            }
        });
        if !saw_saturated_tf {
            template_terms_filtered = fast_template_filtered;
            for (idx, mut weighted) in raw_doc_vecs.into_iter().enumerate() {
                weighted.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
                weighted.truncate(16);
                doc_norms[idx] = weighted.iter().map(|(_, w)| w * w).sum::<f64>().sqrt();
                doc_vecs.push(
                    weighted
                        .into_iter()
                        .map(|(t, w)| (t.to_owned(), w))
                        .collect(),
                );
            }
            used_fast_path = true;
        }
    }
    if !used_fast_path {
        let mut doc_term_sets: Vec<HashMap<String, u32>> = Vec::with_capacity(n_docs);
        let mut df: HashMap<String, usize> = HashMap::new();
        for &(_, body) in &doc_list {
            let mut counts: HashMap<String, u32> = HashMap::new();
            for tok in tokenize(body) {
                if tok.term.chars().count() < 4 || is_template_token(&tok.term) {
                    continue;
                }
                *counts.entry(tok.term).or_insert(0) += 1;
            }
            for term in counts.keys() {
                *df.entry(term.clone()).or_insert(0) += 1;
            }
            doc_term_sets.push(counts);
        }

        let mut term_idf: HashMap<String, f64> = HashMap::new();
        for (term, freq) in &df {
            if *freq < 2 || *freq > max_df {
                if *freq > max_df {
                    template_terms_filtered += 1;
                }
                continue;
            }
            let idf = ((n_docs as f64 + 1.0) / (*freq as f64 + 1.0)).ln() + 1.0;
            term_idf.insert(term.clone(), idf);
        }

        for (idx, counts) in doc_term_sets.iter().enumerate() {
            let mut weighted: Vec<(String, f64)> = counts
                .iter()
                .filter_map(|(t, &tf)| {
                    let &idf = term_idf.get(t)?;
                    let w = (1.0 + (tf as f64).ln()) * idf;
                    Some((t.clone(), w))
                })
                .collect();
            weighted.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            weighted.truncate(16);
            doc_norms[idx] = weighted.iter().map(|(_, w)| w * w).sum::<f64>().sqrt();
            doc_vecs.push(weighted);
        }
    }

    let mut postings: HashMap<&str, Vec<(usize, f64)>> = HashMap::new();
    for (idx, vec) in doc_vecs.iter().enumerate() {
        for (term, weight) in vec {
            postings
                .entry(term.as_str())
                .or_default()
                .push((idx, *weight));
        }
    }

    // 3. Accumulate candidate pairs sharing >= 2 rare signature terms (zero String cloning until top-K).
    let mut pair_dots: FxHashMap<(usize, usize), (f64, Vec<&str>)> = fx_hash_map();
    for (&term, list) in &postings {
        // Bound hub-term pair explosion deterministically.
        if list.len() > 40 {
            continue;
        }
        for i in 0..list.len() {
            let (d1, w1) = list[i];
            for &(d2, w2) in &list[i + 1..] {
                let key = if d1 < d2 { (d1, d2) } else { (d2, d1) };
                let entry = pair_dots.entry(key).or_insert_with(|| (0.0, Vec::new()));
                entry.0 += w1 * w2;
                entry.1.push(term);
            }
        }
    }

    let candidate_pairs_evaluated = pair_dots.len();
    let mut scored: Vec<(usize, usize, f64, Vec<&str>)> = pair_dots
        .into_iter()
        .filter_map(|((i, j), (dot, mut terms))| {
            if terms.len() < 2 {
                return None;
            }
            let denom = doc_norms[i] * doc_norms[j];
            if denom <= 0.0 {
                return None;
            }
            let sim = dot / denom;
            if sim < 0.15 {
                return None;
            }
            terms.sort_unstable();
            terms.dedup();
            Some((i, j, sim, terms))
        })
        .collect();

    scored.sort_by(|a, b| {
        b.2.total_cmp(&a.2)
            .then_with(|| doc_list[a.0].0.cmp(doc_list[b.0].0))
            .then_with(|| doc_list[a.1].0.cmp(doc_list[b.1].0))
    });

    // 4. Filter by graph distance > 2 (Dual-Layer Discrepancy), Negative Memory (with R12
    //    evidence-fingerprint reopening), and Anti-Tautology.
    let mut suppressed_by_negative_memory = 0usize;
    let mut reopened_questions = 0usize;
    let mut filtered_by_anti_tautology = 0usize;
    let mut gaps_total = 0usize;
    let mut gaps = Vec::new();

    for (i, j, sim, shared_terms) in scored {
        let loc_a = doc_list[i].0;
        let loc_b = doc_list[j].0;

        let dist = shortest_undirected_distance_scoped(graph, loc_a, loc_b, 3, repo_filter);
        if dist.is_some_and(|d| d <= 2) {
            continue;
        }

        let qid = question_id(loc_a, loc_b);
        let fp = gap_evidence_fingerprint(
            loc_a,
            doc_digests
                .get(loc_a)
                .map(String::as_str)
                .unwrap_or(doc_list[i].1),
            loc_b,
            doc_digests
                .get(loc_b)
                .map(String::as_str)
                .unwrap_or(doc_list[j].1),
        );

        if caller_suppressed_ids.contains(&qid) {
            suppressed_by_negative_memory += 1;
            continue;
        }

        let mut reopened = false;
        let mut prior_decision = None;
        if let Some((dec, recorded_fp)) = prior_decisions.get(&qid) {
            let is_suppressive = is_suppressive_decision(dec);
            let norm_recorded = recorded_fp
                .as_deref()
                .map(|s| s.trim().to_ascii_lowercase());
            match norm_recorded.as_deref() {
                // Legacy decision without recorded fingerprint stays suppressed (backward compatible).
                None if is_suppressive => {
                    suppressed_by_negative_memory += 1;
                    continue;
                }
                // Matching fingerprint means premise is unchanged -> honor suppression.
                Some(prev_fp) if prev_fp == fp && is_suppressive => {
                    suppressed_by_negative_memory += 1;
                    continue;
                }
                // Changed fingerprint reopens review while preserving prior decision (`R12`/`AE12`).
                Some(prev_fp) if prev_fp != fp => {
                    reopened = true;
                    prior_decision = Some(dec.clone());
                }
                _ => {
                    prior_decision = Some(dec.clone());
                }
            }
        }

        // Anti-Tautology: if a third existing note already scores top-3 on all shared signature
        // terms via exact/conjunctive search, the bridge already exists in the vault.
        let probe_query = shared_terms
            .iter()
            .take(3)
            .copied()
            .collect::<Vec<_>>()
            .join(" ");
        let existing_bridges = search.query(&probe_query, true, None, repo_filter, 5);
        let already_bridged = existing_bridges
            .iter()
            .take(3)
            .any(|hit| &hit.locator != loc_a && &hit.locator != loc_b);
        if already_bridged {
            filtered_by_anti_tautology += 1;
            continue;
        }

        if reopened {
            reopened_questions += 1;
        }
        gaps_total += 1;
        if gaps.len() < limit {
            gaps.push(build_anchored_gap(GapBuildArgs {
                qid,
                from: loc_a.clone(),
                to: loc_b.clone(),
                dist,
                sim,
                shared_terms,
                fp,
                reopened,
                prior_decision,
                from_body: doc_list[i].1,
                to_body: doc_list[j].1,
            }));
        }
    }

    GapReport {
        candidate_pairs_evaluated,
        suppressed_by_negative_memory,
        reopened_questions,
        filtered_by_anti_tautology,
        template_terms_filtered,
        gaps_truncated: gaps_total > gaps.len(),
        gaps,
        gaps_total,
    }
}

fn empty_gap_report() -> GapReport {
    GapReport {
        candidate_pairs_evaluated: 0,
        suppressed_by_negative_memory: 0,
        reopened_questions: 0,
        filtered_by_anti_tautology: 0,
        template_terms_filtered: 0,
        gaps: Vec::new(),
        gaps_total: 0,
        gaps_truncated: false,
    }
}

struct GapBuildArgs<'a> {
    qid: String,
    from: Locator,
    to: Locator,
    dist: Option<usize>,
    sim: f64,
    shared_terms: Vec<&'a str>,
    fp: String,
    reopened: bool,
    prior_decision: Option<String>,
    from_body: &'a str,
    to_body: &'a str,
}

fn build_anchored_gap(args: GapBuildArgs<'_>) -> StructuralGap {
    let cause_label = if args.dist.is_none() {
        "island_pair"
    } else {
        "lexical_bridge"
    };
    let terms_owned: Vec<String> = args
        .shared_terms
        .into_iter()
        .take(6)
        .map(str::to_owned)
        .collect();
    let from_anchors = extract_passage_anchors(args.from_body, &terms_owned, 3);
    let to_anchors = extract_passage_anchors(args.to_body, &terms_owned, 3);
    StructuralGap {
        question_id: args.qid,
        from: args.from,
        to: args.to,
        graph_distance: args.dist,
        lexical_similarity: args.sim,
        shared_terms: terms_owned,
        tautology_filtered: false,
        evidence_fingerprint: args.fp,
        reopened: args.reopened,
        prior_decision: args.prior_decision,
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
        from_anchors,
        to_anchors,
    }
}

/// Deterministic LLM Bias Audit: measure how many source context notes' rare signature terms
/// are actually represented in a draft answer vs omitted as blind spots.
#[must_use]
pub fn audit_response_bias<'a>(
    sources: impl IntoIterator<Item = (&'a Locator, &'a str)>,
    response_text: &str,
) -> BiasAuditReport {
    let source_list: Vec<(&Locator, &str)> = sources.into_iter().collect();
    let answer_terms: HashSet<String> = tokenize(response_text)
        .into_iter()
        .map(|t| t.term)
        .filter(|t| t.chars().count() >= 4 && !is_template_token(t))
        .collect();

    let mut df: HashMap<String, usize> = HashMap::new();
    let mut per_source_terms: Vec<HashMap<String, u32>> = Vec::with_capacity(source_list.len());
    for &(_, body) in &source_list {
        let mut counts = HashMap::new();
        for tok in tokenize(body) {
            if tok.term.chars().count() < 4 || is_template_token(&tok.term) {
                continue;
            }
            *counts.entry(tok.term).or_insert(0) += 1;
        }
        for k in counts.keys() {
            *df.entry(k.clone()).or_insert(0) += 1;
        }
        per_source_terms.push(counts);
    }

    let n = source_list.len().max(1) as f64;
    let mut covered = Vec::new();
    let mut blind_spots = Vec::new();

    for ((loc, body), counts) in source_list.iter().zip(per_source_terms) {
        let mut sig: Vec<(String, f64)> = counts
            .into_iter()
            .map(|(t, tf)| {
                let f = df.get(&t).copied().unwrap_or(1) as f64;
                let idf = ((n + 1.0) / (f + 1.0)).ln() + 1.0;
                (t, (tf as f64) * idf)
            })
            .collect();
        sig.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let top_sig: Vec<String> = sig.into_iter().take(8).map(|(t, _)| t).collect();
        let row = build_source_coverage_row(loc, body, &answer_terms, top_sig);
        if row.overlap_ratio >= 0.25 {
            covered.push(row);
        } else {
            blind_spots.push(row);
        }
    }

    let total = covered.len() + blind_spots.len();
    let coverage_ratio = if total == 0 {
        1.0
    } else {
        covered.len() as f64 / total as f64
    };
    BiasAuditReport {
        sources_total: total,
        sources_covered: covered.len(),
        coverage_ratio,
        covered,
        blind_spots,
    }
}

fn build_source_coverage_row(
    loc: &Locator,
    body: &str,
    answer_terms: &HashSet<String>,
    top_sig: Vec<String>,
) -> SourceCoverage {
    let matched = top_sig.iter().filter(|t| answer_terms.contains(*t)).count();
    let ratio = if top_sig.is_empty() {
        1.0
    } else {
        matched as f64 / top_sig.len() as f64
    };
    let matched_anchors = extract_passage_anchors(body, &top_sig, 3);
    SourceCoverage {
        locator: loc.clone(),
        matched_terms: matched,
        signature_terms: top_sig,
        overlap_ratio: ratio,
        matched_anchors,
    }
}

/// Build the compact ~400-token Structural Contextual Hint (`tb_orient`).
#[must_use]
pub fn build_orient_hint<'a>(
    graph: &TypedLinkGraph,
    search: &SearchIndex,
    docs: impl IntoIterator<Item = (&'a Locator, &'a str)>,
    suppressed_question_ids: &HashSet<String>,
) -> OrientHint {
    let empty_digests: BTreeMap<Locator, String> = BTreeMap::new();
    let empty_prior: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
    build_orient_hint_with_evidence(
        graph,
        search,
        docs,
        &empty_digests,
        suppressed_question_ids,
        &empty_prior,
    )
}

/// Build the compact Structural Contextual Hint (`tb_orient`) with content-bound
/// `evidence_fingerprint`s and `R12`/`AE12` reopening parity with `tb_detect_gaps`.
#[must_use]
pub fn build_orient_hint_with_evidence<'a>(
    graph: &TypedLinkGraph,
    search: &SearchIndex,
    docs: impl IntoIterator<Item = (&'a Locator, &'a str)>,
    doc_digests: &BTreeMap<Locator, String>,
    caller_suppressed_ids: &HashSet<String>,
    prior_decisions: &BTreeMap<String, (String, Option<String>)>,
) -> OrientHint {
    let topo = analyze_topology(graph, 5, 5);
    let gaps = detect_structural_gaps_with_evidence(
        graph,
        search,
        docs,
        doc_digests,
        caller_suppressed_ids,
        prior_decisions,
        5,
    );
    OrientHint {
        node_count: topo.node_count,
        edge_count: topo.edge_count,
        community_count: topo.communities.community_count,
        modularity: topo.communities.modularity,
        modularity_z_score: topo.communities.modularity_z_score,
        mean_nmi: topo.communities.mean_nmi,
        top_communities: topo.communities.communities,
        top_gateways: topo.top_gateways,
        peel_hidden_bridges: topo.peel.residual_gateways,
        top_gaps: gaps.gaps,
        fragile_hubs: topo.fragile_hubs,
        discourse_state: Some(topo.discourse.state),
        top4_bc_entropy: topo.discourse.top4_bc_entropy,
        latent_topics: topo.discourse.latent_topics,
    }
}

/// Stable, collision-free 16-hex `QuestionId` for an unordered pair of locators (negative memory key `D11`).
///
/// Uses explicit length-prefixed encoding of every field so paths containing arbitrary
/// delimiters (such as `<->` or `/`) can never collide across distinct locator pairs.
#[must_use]
pub fn question_id(a: &Locator, b: &Locator) -> String {
    let (first, second) = if a <= b { (a, b) } else { (b, a) };
    let mut hasher = Sha256::new();
    hasher.update(b"2brain.question-id/v1\0");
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

/// Deterministic, order-independent 16-hex content fingerprint over a question's two endpoint
/// revisions (`R12`/`AE12`: allows reopening a reviewed question when either note changes).
#[must_use]
pub fn gap_evidence_fingerprint(a: &Locator, a_rev: &str, b: &Locator, b_rev: &str) -> String {
    let ((l1, r1), (l2, r2)) = if a <= b {
        ((a, a_rev), (b, b_rev))
    } else {
        ((b, b_rev), (a, a_rev))
    };
    let mut hasher = Sha256::new();
    hasher.update(b"2brain.gap-evidence-fp/v1\0");
    for field in [
        l1.repo.as_bytes(),
        l1.path.as_bytes(),
        r1.as_bytes(),
        l2.repo.as_bytes(),
        l2.path.as_bytes(),
        r2.as_bytes(),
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

fn is_template_token(term: &str) -> bool {
    matches!(
        term,
        "http"
            | "https"
            | "arxiv"
            | "github"
            | "www"
            | "html"
            | "true"
            | "false"
            | "null"
            | "none"
            | "this"
            | "that"
            | "with"
            | "from"
            | "have"
            | "will"
            | "into"
            | "also"
            | "note"
            | "notes"
            | "vault"
            | "type"
            | "status"
            | "description"
    ) || term.chars().all(|c| c.is_ascii_digit())
}

// === Internal CSR Adjacency, Leiden-Connected Modularity, NMI & Null Model ===

struct SimpleAdj {
    neighbors: Vec<Vec<usize>>,
    total_edges: usize,
}

/// Build a compacted adjacency list containing ONLY unmasked nodes (matching `repo_filter`
/// when `Some(...)`), returning `(compacted_adj, orig_node_indices)` so out-of-scope nodes
/// cannot influence node count, Fisher-Yates shuffle order, or emitted community IDs (Rule #18).
pub(crate) fn build_compacted_adj(
    graph: &TypedLinkGraph,
    repo_filter: Option<&str>,
) -> (SimpleAdj, Vec<usize>) {
    let n = graph.node_count();
    let mut orig_to_compact = vec![usize::MAX; n];
    let mut orig_nodes = Vec::new();
    for (u, slot) in orig_to_compact.iter_mut().enumerate() {
        #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
        let nid = NodeId(u as u32);
        let keep = match repo_filter {
            Some(allowed) => graph.locator(nid).is_some_and(|loc| loc.repo == allowed),
            None => graph.locator(nid).is_some(),
        };
        if keep {
            *slot = orig_nodes.len();
            orig_nodes.push(u);
        }
    }
    let m = orig_nodes.len();
    let mut neighbors = vec![Vec::new(); m];
    let mut doubled_edges = 0usize;
    for (cu, &orig_u) in orig_nodes.iter().enumerate() {
        #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
        let nid = NodeId(orig_u as u32);
        let slot = &mut neighbors[cu];
        for &v_id in graph.undirected_neighbors(nid) {
            let orig_v = v_id.0 as usize;
            if orig_v < n && orig_v != orig_u {
                let cv = orig_to_compact[orig_v];
                if cv != usize::MAX {
                    slot.push(cv);
                    doubled_edges += 1;
                }
            }
        }
    }
    (
        SimpleAdj {
            neighbors,
            total_edges: doubled_edges / 2,
        },
        orig_nodes,
    )
}

#[inline]
pub(crate) fn node_id(idx: usize) -> NodeId {
    NodeId(u32::try_from(idx).unwrap_or(u32::MAX))
}

fn build_masked_adj(graph: &TypedLinkGraph, masked: Option<&[bool]>) -> SimpleAdj {
    let n = graph.node_count();
    let is_masked = |u: usize| masked.is_some_and(|m| m.get(u).copied().unwrap_or(false));
    let mut neighbors = vec![Vec::new(); n];
    let mut doubled_edges = 0usize;
    for (u, slot) in neighbors.iter_mut().enumerate() {
        if is_masked(u) {
            continue;
        }
        for &v_id in graph.undirected_neighbors(node_id(u)) {
            let v = v_id.0 as usize;
            if !is_masked(v) && v != u {
                slot.push(v);
                doubled_edges += 1;
            }
        }
    }
    SimpleAdj {
        neighbors,
        total_edges: doubled_edges / 2,
    }
}

#[derive(Clone)]
struct XorShift64(u64);

impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x9e37_79b9_7f4a_7c15
        } else {
            seed
        })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn shuffle(&mut self, slice: &mut [usize]) {
        for i in (1..slice.len()).rev() {
            let j = usize::try_from(self.next_u64() % ((i + 1) as u64)).unwrap_or(0);
            slice.swap(i, j);
        }
    }
}

/// Greedy modularity optimization + Leiden connectivity refinement step (every community is
/// guaranteed to be a connected subgraph). Returns `(labels, modularity)`.
pub(crate) fn detect_connected_communities(adj: &SimpleAdj, seed: u64) -> (Vec<usize>, f64) {
    let n = adj.neighbors.len();
    if n == 0 || adj.total_edges == 0 {
        return ((0..n).collect(), 0.0);
    }

    let two_m = (2 * adj.total_edges) as f64;
    let deg: Vec<usize> = adj.neighbors.iter().map(Vec::len).collect();
    let mut labels: Vec<usize> = (0..n).collect();
    let mut comm_vol: Vec<usize> = deg.clone();
    let mut order: Vec<usize> = (0..n).collect();
    let mut rng = XorShift64::new(seed);
    // B4 / Rule #25: BTreeMap ensures deterministic ascending community evaluation order.
    let mut neighbor_comm_edges: BTreeMap<usize, usize> = BTreeMap::new();

    for _pass in 0..12 {
        rng.shuffle(&mut order);
        let mut moved = false;
        for &u in &order {
            let k_u = deg[u];
            if k_u == 0 {
                continue;
            }
            let cur = labels[u];
            neighbor_comm_edges.clear();
            for &v in &adj.neighbors[u] {
                *neighbor_comm_edges.entry(labels[v]).or_insert(0) += 1;
            }

            comm_vol[cur] = comm_vol[cur].saturating_sub(k_u);
            let k_u_in_cur = neighbor_comm_edges.get(&cur).copied().unwrap_or(0);
            let base_gain = (k_u_in_cur as f64) - (k_u as f64 * comm_vol[cur] as f64) / two_m;

            let mut best_comm = cur;
            let mut best_gain = base_gain;
            for (&c, &k_u_in_c) in &neighbor_comm_edges {
                let gain = (k_u_in_c as f64) - (k_u as f64 * comm_vol[c] as f64) / two_m;
                if gain > best_gain + 1e-12 || ((gain - best_gain).abs() <= 1e-12 && c < best_comm)
                {
                    best_gain = gain;
                    best_comm = c;
                }
            }
            labels[u] = best_comm;
            comm_vol[best_comm] += k_u;
            if best_comm != cur {
                moved = true;
            }
        }
        if !moved {
            break;
        }
    }

    // Leiden connectivity refinement: split any disconnected label into connected components.
    let refined = refine_connected(adj, &labels);
    let q = compute_modularity(adj, &refined);
    (refined, q)
}

fn refine_connected(adj: &SimpleAdj, labels: &[usize]) -> Vec<usize> {
    let n = labels.len();
    let mut next_label = 0usize;
    let mut out = vec![usize::MAX; n];
    let mut queue = VecDeque::new();

    for start in 0..n {
        if out[start] != usize::MAX {
            continue;
        }
        let target_comm = labels[start];
        out[start] = next_label;
        queue.push_back(start);
        while let Some(u) = queue.pop_front() {
            for &v in &adj.neighbors[u] {
                if out[v] == usize::MAX && labels[v] == target_comm {
                    out[v] = next_label;
                    queue.push_back(v);
                }
            }
        }
        next_label += 1;
    }
    out
}

fn compute_modularity(adj: &SimpleAdj, labels: &[usize]) -> f64 {
    if adj.total_edges == 0 {
        return 0.0;
    }
    let two_m = (2 * adj.total_edges) as f64;
    let mut comm_in: FxHashMap<usize, usize> = fx_hash_map();
    let mut comm_tot: FxHashMap<usize, usize> = fx_hash_map();
    for (u, nbrs) in adj.neighbors.iter().enumerate() {
        let cu = labels[u];
        *comm_tot.entry(cu).or_insert(0) += nbrs.len();
        for &v in nbrs {
            if labels[v] == cu {
                *comm_in.entry(cu).or_insert(0) += 1;
            }
        }
    }
    let mut q = 0.0f64;
    for (c, tot) in comm_tot {
        let e_in = comm_in.get(&c).copied().unwrap_or(0) as f64;
        let a_c = (tot as f64) / two_m;
        q += (e_in / two_m) - a_c * a_c;
    }
    q
}

/// Exact Normalized Mutual Information (NMI) in `[0, 1]` between two partitions.
fn normalized_mutual_information(a: &[usize], b: &[usize]) -> f64 {
    let n = a.len();
    if n == 0 {
        return 1.0;
    }
    let n_f = n as f64;
    let mut ca: FxHashMap<usize, usize> = fx_hash_map();
    let mut cb: FxHashMap<usize, usize> = fx_hash_map();
    let mut joint: FxHashMap<(usize, usize), usize> = fx_hash_map();

    for (&la, &lb) in a.iter().zip(b.iter()) {
        *ca.entry(la).or_insert(0) += 1;
        *cb.entry(lb).or_insert(0) += 1;
        *joint.entry((la, lb)).or_insert(0) += 1;
    }

    let ha: f64 = ca
        .values()
        .map(|&c| {
            let p = c as f64 / n_f;
            -p * p.ln()
        })
        .sum();
    let hb: f64 = cb
        .values()
        .map(|&c| {
            let p = c as f64 / n_f;
            -p * p.ln()
        })
        .sum();
    if ha + hb <= 1e-12 {
        return 1.0;
    }

    let mut mi = 0.0f64;
    for ((la, lb), count) in joint {
        let p_ab = count as f64 / n_f;
        let p_a = ca[&la] as f64 / n_f;
        let p_b = cb[&lb] as f64 / n_f;
        if p_ab > 0.0 {
            mi += p_ab * (p_ab / (p_a * p_b)).ln();
        }
    }
    (2.0 * mi / (ha + hb)).clamp(0.0, 1.0)
}

/// Maslov-Sneppen degree-preserving double-edge-swap configuration null model.
fn randomize_degree_preserving(adj: &SimpleAdj, seed: u64) -> SimpleAdj {
    let n = adj.neighbors.len();
    let mut edges: Vec<(usize, usize)> = Vec::with_capacity(adj.total_edges);
    let mut edge_set: FxHashSet<(usize, usize)> = fx_hash_set_with_capacity(adj.total_edges * 2);
    for (u, nbrs) in adj.neighbors.iter().enumerate() {
        for &v in nbrs {
            if u < v {
                edges.push((u, v));
                edge_set.insert((u, v));
            }
        }
    }
    let m = edges.len();
    if m < 2 {
        return SimpleAdj {
            neighbors: adj.neighbors.clone(),
            total_edges: adj.total_edges,
        };
    }

    let mut rng = XorShift64::new(seed);
    let attempts = (m * 4).min(20_000);
    let m_u64 = m as u64;
    for _ in 0..attempts {
        let i = usize::try_from(rng.next_u64() % m_u64).unwrap_or(0);
        let j = usize::try_from(rng.next_u64() % m_u64).unwrap_or(0);
        if i == j {
            continue;
        }
        let (a, b) = edges[i];
        let (c, d) = edges[j];
        if a == c || a == d || b == c || b == d {
            continue;
        }
        let e1 = if a < d { (a, d) } else { (d, a) };
        let e2 = if c < b { (c, b) } else { (b, c) };
        if edge_set.contains(&e1) || edge_set.contains(&e2) {
            continue;
        }
        edge_set.remove(&(a, b));
        edge_set.remove(&(c, d));
        edge_set.insert(e1);
        edge_set.insert(e2);
        edges[i] = e1;
        edges[j] = e2;
    }

    let mut neighbors = vec![Vec::new(); n];
    for (u, v) in edges {
        neighbors[u].push(v);
        neighbors[v].push(u);
    }
    SimpleAdj {
        neighbors,
        total_edges: m,
    }
}

fn analyze_communities(
    graph: &TypedLinkGraph,
    adj: &SimpleAdj,
    betweenness: &[f64],
    seeds: usize,
    null_trials: usize,
    top_limit: usize,
) -> CommunityReport {
    let seeds = seeds.max(1);
    let mut runs: Vec<(Vec<usize>, f64)> = Vec::with_capacity(seeds);
    for s in 0..seeds {
        let seed = 0x2b2a_1a00_u64.wrapping_add((s as u64 + 1) * 0x9e37_79b9);
        runs.push(detect_connected_communities(adj, seed));
    }

    // Best partition by modularity.
    let best_idx = runs
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.1.total_cmp(&b.1.1))
        .map_or(0, |(i, _)| i);
    let (best_labels, observed_q) = (&runs[best_idx].0, runs[best_idx].1);

    let (mean_nmi, min_nmi) = compute_seed_nmi(&runs);

    let null_trials_res = evaluate_null_z_score(adj, observed_q, null_trials);
    let members = group_community_members(best_labels);
    let community_count = members.values().filter(|m| m.len() >= 2).count();
    let mut raws = build_raw_communities(adj, best_labels, members);
    let (med_c, med_d) = (
        median(raws.iter().map(|r| r.centrality).collect()),
        median(raws.iter().map(|r| r.density).collect()),
    );
    raws.sort_by(|a, b| {
        b.nodes
            .len()
            .cmp(&a.nodes.len())
            .then_with(|| b.centrality.total_cmp(&a.centrality))
    });

    let top4_bc_entropy = compute_top4_bc_entropy(betweenness, best_labels, graph);
    let total_raw_communities = raws.len();
    let communities = finalize_community_summaries(
        &CommunityFormatCtx {
            graph,
            adj,
            betweenness,
            med_c,
            med_d,
        },
        raws.into_iter().take(top_limit).collect(),
    );
    let communities_truncated = total_raw_communities > communities.len();

    CommunityReport {
        modularity: observed_q,
        null_mean_modularity: null_trials_res.0,
        null_std_modularity: null_trials_res.1,
        modularity_z_score: null_trials_res.2,
        mean_nmi,
        min_nmi,
        top4_bc_entropy,
        community_count,
        communities,
        communities_truncated,
    }
}

fn compute_seed_nmi(runs: &[(Vec<usize>, f64)]) -> (f64, f64) {
    let mut nmi_vals = Vec::new();
    for i in 0..runs.len() {
        for j in (i + 1)..runs.len() {
            nmi_vals.push(normalized_mutual_information(&runs[i].0, &runs[j].0));
        }
    }
    let mean_nmi = if nmi_vals.is_empty() {
        1.0
    } else {
        nmi_vals.iter().sum::<f64>() / nmi_vals.len() as f64
    };
    let min_nmi = nmi_vals.iter().copied().fold(1.0f64, f64::min);
    (mean_nmi, min_nmi)
}

struct RawComm {
    nodes: Vec<usize>,
    internal_edges: usize,
    external_edges: usize,
    density: f64,
    centrality: f64,
}

fn evaluate_null_z_score(adj: &SimpleAdj, observed_q: f64, null_trials: usize) -> (f64, f64, f64) {
    let mut null_qs = Vec::with_capacity(null_trials);
    for t in 0..null_trials {
        let seed = 0xdead_beef_0000_u64.wrapping_add((t as u64 + 1) * 7919);
        let null_adj = randomize_degree_preserving(adj, seed);
        null_qs.push(detect_connected_communities(&null_adj, seed ^ 0x55aa).1);
    }
    let null_mean = if null_qs.is_empty() {
        0.0
    } else {
        null_qs.iter().sum::<f64>() / null_qs.len() as f64
    };
    let null_var = if null_qs.len() > 1 {
        null_qs
            .iter()
            .map(|&q| (q - null_mean) * (q - null_mean))
            .sum::<f64>()
            / (null_qs.len() - 1) as f64
    } else {
        0.0
    };
    let null_std = null_var.sqrt();
    let z = if null_std > 1e-9 {
        (observed_q - null_mean) / null_std
    } else if observed_q > null_mean + 1e-6 {
        10.0
    } else {
        0.0
    };
    (null_mean, null_std, z)
}

fn group_community_members(best_labels: &[usize]) -> BTreeMap<usize, Vec<usize>> {
    let mut members: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (u, &c) in best_labels.iter().enumerate() {
        members.entry(c).or_default().push(u);
    }
    members
}

fn count_comm_degrees(adj: &SimpleAdj, best_labels: &[usize], nodes: &[usize]) -> (usize, usize) {
    let comm_label = best_labels[nodes[0]];
    let mut int_deg = 0usize;
    let mut ext_deg = 0usize;
    for &u in nodes {
        for &v in &adj.neighbors[u] {
            if best_labels[v] == comm_label {
                int_deg += 1;
            } else {
                ext_deg += 1;
            }
        }
    }
    (int_deg / 2, ext_deg)
}

fn build_raw_communities(
    adj: &SimpleAdj,
    best_labels: &[usize],
    members: BTreeMap<usize, Vec<usize>>,
) -> Vec<RawComm> {
    let mut raws = Vec::new();
    for nodes in members.into_values() {
        if nodes.len() < 2 {
            continue;
        }
        let (internal_edges, ext_deg) = count_comm_degrees(adj, best_labels, &nodes);
        let k = nodes.len();
        let max_edges = k * (k - 1) / 2;
        let density = if max_edges > 0 {
            internal_edges as f64 / max_edges as f64
        } else {
            0.0
        };
        raws.push(RawComm {
            nodes,
            internal_edges,
            external_edges: ext_deg,
            density,
            centrality: ext_deg as f64,
        });
    }
    raws
}

struct CommunityFormatCtx<'a> {
    graph: &'a TypedLinkGraph,
    adj: &'a SimpleAdj,
    betweenness: &'a [f64],
    med_c: f64,
    med_d: f64,
}

fn finalize_community_summaries(
    ctx: &CommunityFormatCtx<'_>,
    raws: Vec<RawComm>,
) -> Vec<CommunitySummary> {
    let total_bc: f64 = ctx
        .betweenness
        .iter()
        .copied()
        .filter(|v| v.is_finite() && *v > 0.0)
        .sum();
    raws.into_iter()
        .enumerate()
        .map(|(id, mut raw)| {
            let quadrant = match (raw.centrality >= ctx.med_c, raw.density >= ctx.med_d) {
                (true, true) => CallonQuadrant::Motor,
                (true, false) => CallonQuadrant::BasicTransversal,
                (false, true) => CallonQuadrant::Niche,
                (false, false) => CallonQuadrant::EmergingDeclining,
            };
            let bc_sum: f64 = raw
                .nodes
                .iter()
                .map(|&u| ctx.betweenness.get(u).copied().unwrap_or(0.0).max(0.0))
                .sum();
            let influence_share = if total_bc > 0.0 {
                (bc_sum / total_bc).clamp(0.0, 1.0)
            } else {
                0.0
            };
            raw.nodes.sort_by(|&a, &b| {
                ctx.betweenness[b]
                    .total_cmp(&ctx.betweenness[a])
                    .then_with(|| ctx.adj.neighbors[b].len().cmp(&ctx.adj.neighbors[a].len()))
            });
            let representatives = raw
                .nodes
                .iter()
                .take(3)
                .filter_map(|&u| ctx.graph.locator(node_id(u)).cloned())
                .collect();
            CommunitySummary {
                id,
                size: raw.nodes.len(),
                internal_edges: raw.internal_edges,
                external_edges: raw.external_edges,
                density: raw.density,
                centrality: raw.centrality,
                influence_share,
                quadrant,
                representatives,
            }
        })
        .collect()
}

fn count_active_communities(labels: &[usize], masked: Option<&[bool]>) -> usize {
    let mut counts: FxHashMap<usize, usize> = fx_hash_map();
    for (u, &c) in labels.iter().enumerate() {
        if masked.is_some_and(|m| m.get(u).copied().unwrap_or(false)) {
            continue;
        }
        *counts.entry(c).or_insert(0) += 1;
    }
    counts.values().filter(|&&cnt| cnt >= 2).count()
}

fn median(mut vals: Vec<f64>) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    vals.sort_by(f64::total_cmp);
    let mid = vals.len() / 2;
    if vals.len().is_multiple_of(2) {
        0.5 * (vals[mid - 1] + vals[mid])
    } else {
        vals[mid]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tb_syntax::EdgeKind;

    fn loc(name: &str) -> Locator {
        Locator::new("vault", format!("{name}.md")).unwrap()
    }

    #[test]
    fn planted_barbell_identifies_bridge_gateway_communities_and_peel() {
        // Two 4-node cliques connected via a single conceptual gateway `bridge`.
        let nodes = vec![
            loc("a1"),
            loc("a2"),
            loc("a3"),
            loc("a4"),
            loc("bridge"),
            loc("b1"),
            loc("b2"),
            loc("b3"),
            loc("b4"),
        ];
        let mut edges = Vec::new();
        for &(u, v) in &[
            ("a1", "a2"),
            ("a1", "a3"),
            ("a1", "a4"),
            ("a2", "a3"),
            ("a2", "a4"),
            ("a3", "a4"),
            ("b1", "b2"),
            ("b1", "b3"),
            ("b1", "b4"),
            ("b2", "b3"),
            ("b2", "b4"),
            ("b3", "b4"),
            ("a1", "bridge"),
            ("bridge", "b1"),
        ] {
            edges.push((loc(u), loc(v), EdgeKind::Navigational));
        }

        let graph = TypedLinkGraph::build(nodes, &edges);
        let report = analyze_topology(&graph, 1, 5);

        assert_eq!(report.top_betweenness[0].locator, loc("bridge"));
        assert_eq!(report.top_gateways[0].locator, loc("bridge"));
        assert!(report.communities.modularity > 0.35);
        assert!(report.communities.mean_nmi > 0.7);
        assert!(report.communities.community_count >= 2);
        assert_eq!(report.peel.masked_hubs, vec![loc("bridge")]);
        assert!(
            report
                .fragile_hubs
                .iter()
                .any(|h| h.locator == loc("bridge"))
        );
    }

    #[test]
    fn dual_layer_gap_detector_finds_disconnected_lexical_twins_and_respects_negative_memory() {
        let l1 = loc("cluster-a");
        let l2 = loc("cluster-b");
        let l3 = loc("unrelated-1");
        let l4 = loc("unrelated-2");
        let l5 = loc("unrelated-3");
        let l6 = loc("unrelated-4");

        let graph = TypedLinkGraph::build(
            vec![
                l1.clone(),
                l2.clone(),
                l3.clone(),
                l4.clone(),
                l5.clone(),
                l6.clone(),
            ],
            &[
                (l3.clone(), l4.clone(), EdgeKind::Navigational),
                (l5.clone(), l6.clone(), EdgeKind::Navigational),
            ],
        );

        let d1 = "Topological cohomology invariants govern spectral clustering stability.";
        let d2 = "Spectral clustering stability improves via topological cohomology checks.";
        let d3 = "Gardening soil compost nitrogen moisture schedule.";
        let d4 = "Tomato watering greenhouse temperature calibration.";
        let d5 = "Bicycle chain lubricant cassette drivetrain maintenance.";
        let d6 = "Espresso grinder burr alignment extraction pressure.";

        let docs = [
            (&l1, d1),
            (&l2, d2),
            (&l3, d3),
            (&l4, d4),
            (&l5, d5),
            (&l6, d6),
        ];
        let search = SearchIndex::build(docs.iter().map(|&(l, b)| (l.clone(), b, "")));

        let report = detect_structural_gaps(&graph, &search, docs, &HashSet::new(), 5);
        assert_eq!(report.gaps.len(), 1);
        assert_eq!(report.gaps[0].from, l1);
        assert_eq!(report.gaps[0].to, l2);
        assert!(report.gaps[0].graph_distance.is_none());

        // Suppressing that QuestionId via D11 negative memory removes it cleanly.
        let mut suppressed = HashSet::new();
        suppressed.insert(report.gaps[0].question_id.clone());
        let report2 = detect_structural_gaps(&graph, &search, docs, &suppressed, 5);
        assert!(report2.gaps.is_empty());
        assert_eq!(report2.suppressed_by_negative_memory, 1);
    }

    #[test]
    fn bias_audit_separates_covered_sources_from_blind_spots() {
        let s1 = loc("evidence-primary");
        let s2 = loc("evidence-exception");
        let sources = [
            (
                &s1,
                "CRDT convergence guarantees eventual consistency across partitions.",
            ),
            (
                &s2,
                "Byzantine equivocation breaks naive CRDT merge without cryptographic signatures.",
            ),
        ];
        let draft = "CRDT convergence guarantees eventual consistency across network partitions.";
        let audit = audit_response_bias(sources, draft);
        assert_eq!(audit.sources_total, 2);
        assert_eq!(audit.sources_covered, 1);
        assert_eq!(audit.blind_spots.len(), 1);
        assert_eq!(audit.blind_spots[0].locator, s2);
    }

    #[test]
    fn question_id_is_order_independent_and_collision_free_with_delimiters() {
        let a = Locator::new("vault", "a").unwrap();
        let b_delim = Locator::new("vault", "b<->vault/c").unwrap();
        let a_delim = Locator::new("vault", "a<->vault/b").unwrap();
        let c = Locator::new("vault", "c").unwrap();

        assert_eq!(question_id(&a, &b_delim), question_id(&b_delim, &a));
        assert_ne!(
            question_id(&a, &b_delim),
            question_id(&a_delim, &c),
            "length-prefixed encoding must prevent delimiter-ambiguity collisions"
        );
    }

    #[test]
    fn sampled_brandes_is_deterministic_and_surfaces_bridge_node() {
        let mut nodes = Vec::new();
        for i in 0..15 {
            nodes.push(loc(&format!("n{i:02}.md")));
        }
        let bridge = nodes[7].clone();
        let mut edges = Vec::new();
        // Two 7-node cliques joined by bridge node 7.
        for i in 0..7 {
            for j in (i + 1)..7 {
                edges.push((nodes[i].clone(), nodes[j].clone(), EdgeKind::Navigational));
            }
            edges.push((nodes[i].clone(), bridge.clone(), EdgeKind::Navigational));
        }
        for i in 8..15 {
            for j in (i + 1)..15 {
                edges.push((nodes[i].clone(), nodes[j].clone(), EdgeKind::Navigational));
            }
            edges.push((nodes[i].clone(), bridge.clone(), EdgeKind::Navigational));
        }
        let graph = TypedLinkGraph::build(nodes, &edges);
        let sampled1 = brandes_betweenness_with_pivots(&graph, None, Some(6));
        let sampled2 = brandes_betweenness_with_pivots(&graph, None, Some(6));
        assert_eq!(sampled1, sampled2, "sampled Brandes must be deterministic");
        let bridge_idx = graph.node_id(&bridge).unwrap().0 as usize;
        let max_idx = sampled1
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .unwrap()
            .0;
        assert_eq!(
            max_idx, bridge_idx,
            "sampled Brandes must identify the highest-betweenness bridge node"
        );
    }

    #[test]
    fn t4_keep_separate_suppresses_and_reopens_structural_gaps_on_endpoint_edit() {
        let a = loc("alpha.md");
        let b = loc("beta.md");
        let body_a = "Distributed consensus protocol deterministic leader election raft quorum state machine replication";
        let body_b = "Distributed consensus protocol deterministic leader election raft quorum log replication";

        let graph = TypedLinkGraph::build(vec![a.clone(), b.clone()], &[]);
        let search = SearchIndex::build(vec![(a.clone(), body_a, ""), (b.clone(), body_b, "")]);
        let docs = [(a.clone(), body_a), (b.clone(), body_b)];
        let digests_v1 = BTreeMap::from([
            (a.clone(), "sha-a-v1".to_owned()),
            (b.clone(), "sha-b-v1".to_owned()),
        ]);

        let r1 = detect_structural_gaps_with_evidence(
            &graph,
            &search,
            docs.iter().map(|(l, t)| (l, *t)),
            &digests_v1,
            &HashSet::new(),
            &BTreeMap::new(),
            10,
        );
        assert_eq!(r1.gaps.len(), 1);
        let qid = r1.gaps[0].question_id.clone();
        let fp1 = r1.gaps[0].evidence_fingerprint.clone();

        // `keep_separate` with matching fingerprint suppresses gap.
        let prior =
            BTreeMap::from([(qid.clone(), ("keep_separate".to_owned(), Some(fp1.clone())))]);
        let r2 = detect_structural_gaps_with_evidence(
            &graph,
            &search,
            docs.iter().map(|(l, t)| (l, *t)),
            &digests_v1,
            &HashSet::new(),
            &prior,
            10,
        );
        assert!(
            r2.gaps.is_empty(),
            "keep_separate must suppress matching fp"
        );
        assert_eq!(r2.suppressed_by_negative_memory, 1);

        // Legacy `keep_separate` with None fingerprint also suppresses.
        let prior_legacy = BTreeMap::from([(qid, ("keep_separate".to_owned(), None))]);
        let r2_legacy = detect_structural_gaps_with_evidence(
            &graph,
            &search,
            docs.iter().map(|(l, t)| (l, *t)),
            &digests_v1,
            &HashSet::new(),
            &prior_legacy,
            10,
        );
        assert!(r2_legacy.gaps.is_empty());
        assert_eq!(r2_legacy.suppressed_by_negative_memory, 1);

        // Editing endpoint changes fingerprint -> reopens with prior_decision = Some("keep_separate").
        let digests_v2 = BTreeMap::from([(a, "sha-a-v2".to_owned()), (b, "sha-b-v1".to_owned())]);
        let r3 = detect_structural_gaps_with_evidence(
            &graph,
            &search,
            docs.iter().map(|(l, t)| (l, *t)),
            &digests_v2,
            &HashSet::new(),
            &prior,
            10,
        );
        assert_eq!(r3.gaps.len(), 1);
        assert_eq!(r3.reopened_questions, 1);
        assert!(r3.gaps[0].reopened);
        assert_eq!(r3.gaps[0].prior_decision.as_deref(), Some("keep_separate"));
        assert_ne!(r3.gaps[0].evidence_fingerprint, fp1);
    }

    #[test]
    fn wave52b_topology_report_surfaces_truncation_totals() {
        let nodes: Vec<Locator> = (0..8).map(|i| loc(&format!("chain{i}.md"))).collect();
        let edges: Vec<_> = (0..7)
            .map(|i| {
                (
                    nodes[i].clone(),
                    nodes[i + 1].clone(),
                    EdgeKind::Navigational,
                )
            })
            .collect();
        let graph = TypedLinkGraph::build(nodes, &edges);
        let rep = analyze_topology(&graph, 1, 2);
        assert_eq!(
            (
                rep.top_betweenness.len(),
                rep.top_betweenness_truncated,
                rep.top_gateways.len(),
                rep.top_gateways_total,
                rep.top_gateways_truncated,
                rep.fragile_hubs.len(),
                rep.fragile_hubs_total,
                rep.fragile_hubs_truncated,
                rep.peel.residual_gateways.len(),
                rep.peel.residual_gateways_truncated,
            ),
            (2, true, 2, 6, true, 2, 6, true, 2, true)
        );
        assert!(rep.peel.residual_gateways_total > 2);
    }
}
