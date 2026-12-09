//! Compile-time 5-phase SPARC typestate engine (`0` I/O, Miri-clean).
//!
//! Typestate progression prevents illegal phase ordering at compile time:
//! `SparcInit -> SparcSpecified -> SparcRecalled -> SparcPlanned -> SparcFannedOut -> SparcRefined -> SparcEvaluated -> FinalizedResearch`.

use std::collections::BTreeSet;

use serde::Serialize;
use sha2::{Digest, Sha256};
use tb_cognition::{
    ReasoningSteeringMode, ReasoningSteeringReport, SufficiencyVerdict, optimize_reasoning,
};

use crate::evidence::{
    CriterionCheckOutcome, EProcessState, EvidenceEvaluation, EvidenceVerdict,
    deduplicate_canonical_nodes, evaluate_evidence_tree, evaluate_local_criteria,
};
use crate::retree::{BranchOutcome, BranchStatus, ReTreeNode, build_retree_node};
use crate::spec::{
    BranchPlan, BranchPlanSpec, LocalRecallWitness, MAX_BREADTH, MAX_REFINEMENT_PASSES,
    MIN_BREADTH, QueryScreener, RESEARCH_SCHEMA_VERSION, ResearchBudget, ResearchError,
    ResearchPlan, ResearchSpec, ScreenedQuery, hash_str, hex_digest,
};
use crate::writeback::{WritebackConfig, WritebackDraft, WritebackInput, compile_writeback_drafts};

/// Branching outcome after Phase 1 mandatory local recall.
pub enum LocalRecallOutcome {
    /// Local vault already satisfies all conjunctive criteria with zero contradictions (`0` external ops).
    Sufficient(Box<FinalizedResearch>),
    /// Unmet criteria, truncation, or active contradictions require Phase 2 external planning.
    NeedsExternal(Box<SparcRecalled>),
}

/// Phase 4 ephemeral InfraNodus `(M, C, E)` refinement assessment.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RefinementAssessment {
    pub report: ReasoningSteeringReport,
    pub needs_gap_fill: bool,
    pub proposed_raw_queries: Vec<String>,
}

/// Complete, auditable Phase 5 output emitted by the SPARC engine (`2brain.research/v1`).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FinalizedResearch {
    pub schema_version: String,
    pub task_id: String,
    pub topic: String,
    pub scope: String,
    pub spec_digest: String,
    pub local_recall_digest: String,
    pub snapshot_generation: u64,
    pub scope_repo: Option<String>,
    pub external_ops: u32,
    pub refinement_passes: u8,
    pub branch_statuses: Vec<(String, BranchStatus)>,
    pub budget: ResearchBudget,
    pub retree_nodes: Vec<ReTreeNode>,
    pub refinement_report: Option<ReasoningSteeringReport>,
    pub evaluation: EvidenceEvaluation,
    pub drafts: Vec<WritebackDraft>,
    pub stopped_reason: String,
}

/// Entry point of the SPARC state machine.
pub struct SparcInit;

impl SparcInit {
    /// Phase 1a: Validate `>= 3` conjunctive acceptance criteria, alpha, and budget.
    pub fn specify(spec: ResearchSpec) -> Result<SparcSpecified, ResearchError> {
        spec.validate()?;
        Ok(SparcSpecified { spec })
    }
}

/// Phase 1a complete: specification validated, awaiting mandatory local vault recall.
pub struct SparcSpecified {
    spec: ResearchSpec,
}

impl SparcSpecified {
    #[must_use]
    pub fn spec(&self) -> &ResearchSpec {
        &self.spec
    }

    /// Phase 1b: Record mandatory local vault recall witness before any external work.
    pub fn record_local_recall(
        self,
        witness: LocalRecallWitness,
    ) -> Result<SparcRecalled, ResearchError> {
        if witness.recall_digest.trim().is_empty() {
            return Err(ResearchError::InvalidSpec(
                "local recall witness must have a non-empty recall_digest".to_owned(),
            ));
        }
        let (local_checks, local_sufficient) =
            evaluate_local_criteria(&self.spec.criteria, &witness)?;
        Ok(SparcRecalled {
            spec: self.spec,
            witness,
            local_checks,
            local_sufficient,
        })
    }
}

/// Phase 1 complete: local recall witness recorded.
pub struct SparcRecalled {
    spec: ResearchSpec,
    witness: LocalRecallWitness,
    local_checks: Vec<CriterionCheckOutcome>,
    local_sufficient: bool,
}

impl SparcRecalled {
    #[must_use]
    pub fn is_local_sufficient(&self) -> bool {
        self.local_sufficient
    }

    #[must_use]
    pub fn witness(&self) -> &LocalRecallWitness {
        &self.witness
    }

    /// Short-circuit directly to Phase 5 (`0` external ops) if local recall already meets all ACs.
    pub fn check_short_circuit(
        self,
        writeback_cfg: &WritebackConfig,
    ) -> Result<LocalRecallOutcome, ResearchError> {
        if !self.local_sufficient {
            return Ok(LocalRecallOutcome::NeedsExternal(Box::new(self)));
        }
        let threshold_ln =
            ((1.0 / self.spec.alpha).ln() * 1_000_000_000.0).round() / 1_000_000_000.0;
        let evaluation = EvidenceEvaluation {
            verdict: EvidenceVerdict::LocalSufficient,
            e_process: EProcessState {
                alpha: self.spec.alpha,
                threshold_ln,
                ln_e_support: threshold_ln,
                ln_e_refute: 0.0,
                observations_total: 0,
                observations_deduplicated: 0,
                duplicate_skips: 0,
                support_crossed: true,
                refute_crossed: false,
            },
            criteria: self.local_checks,
            conflicts: Vec::new(),
            incomplete_branches: 0,
            any_truncated: false,
            stopped_reason: "local_sufficient".to_owned(),
        };
        let drafts = compile_writeback_drafts(
            &WritebackInput {
                spec: &self.spec,
                witness: &self.witness,
                unique_nodes: &[],
                eval: &evaluation,
            },
            writeback_cfg,
        )?;
        Ok(LocalRecallOutcome::Sufficient(Box::new(
            FinalizedResearch {
                schema_version: RESEARCH_SCHEMA_VERSION.to_owned(),
                task_id: self.spec.task_id.clone(),
                topic: self.spec.topic.clone(),
                scope: self.spec.scope.clone(),
                spec_digest: self.spec.spec_digest(),
                local_recall_digest: self.witness.recall_digest,
                snapshot_generation: self.witness.snapshot_generation,
                scope_repo: self.witness.scope_repo,
                external_ops: 0,
                refinement_passes: 0,
                branch_statuses: Vec::new(),
                budget: self.spec.budget,
                retree_nodes: Vec::new(),
                refinement_report: None,
                evaluation,
                drafts,
                stopped_reason: "local_sufficient".to_owned(),
            },
        )))
    }

    /// Phase 2: Compile `2..=5` non-overlapping, DLP-screened read-only branch plans.
    pub fn compile_plan(self, screener: &dyn QueryScreener) -> Result<SparcPlanned, ResearchError> {
        let raw_tracks = build_disjoint_tracks(&self.spec, &self.local_checks, &self.witness);
        let target_count = self.spec.budget.max_breadth.clamp(MIN_BREADTH, MAX_BREADTH);
        let mut branches = Vec::with_capacity(target_count);
        for (idx, (focus, targets, raw_query)) in
            raw_tracks.into_iter().take(target_count).enumerate()
        {
            let screened = ScreenedQuery::screen(&raw_query, screener)?;
            let branch_id = format!("b{}", idx + 1);
            branches.push(ResearchPlan::make_branch(
                &self.spec,
                &self.witness,
                BranchPlanSpec {
                    branch_id,
                    focus,
                    target_criteria: targets,
                    query: screened,
                },
            ));
        }
        if branches.len() < MIN_BREADTH {
            return Err(ResearchError::InvalidSpec(format!(
                "could not compile at least {MIN_BREADTH} non-overlapping branches"
            )));
        }
        let plan_digest = compute_plan_digest(&self.spec, &self.witness, &branches);
        let plan = ResearchPlan {
            plan_digest,
            branches,
            budget: self.spec.budget.clone(),
        };
        Ok(SparcPlanned {
            spec: self.spec,
            witness: self.witness,
            plan,
        })
    }
}

struct TrackCollector {
    target_n: usize,
    seen: BTreeSet<String>,
    tracks: Vec<(String, Vec<String>, String)>,
}

impl TrackCollector {
    fn new(target_n: usize) -> Self {
        Self {
            target_n,
            seen: BTreeSet::new(),
            tracks: Vec::with_capacity(target_n),
        }
    }

    fn push_unique(&mut self, focus: String, targets: Vec<String>, query: String) {
        if self.tracks.len() < self.target_n && self.seen.insert(query.to_ascii_lowercase()) {
            self.tracks.push((focus, targets, query));
        }
    }
}

fn select_active_criteria<'a>(
    spec: &'a ResearchSpec,
    local_checks: &[CriterionCheckOutcome],
) -> Vec<&'a crate::spec::ResearchCriterion> {
    let unmet: Vec<&crate::spec::ResearchCriterion> = spec
        .criteria
        .iter()
        .zip(local_checks)
        .filter(|(_, chk)| chk.assessment.sufficiency != SufficiencyVerdict::Sufficient)
        .map(|(c, _)| c)
        .collect();
    if unmet.is_empty() {
        spec.criteria.iter().collect()
    } else {
        unmet
    }
}

fn build_disjoint_tracks(
    spec: &ResearchSpec,
    local_checks: &[CriterionCheckOutcome],
    witness: &LocalRecallWitness,
) -> Vec<(String, Vec<String>, String)> {
    let target_n = spec.budget.max_breadth.clamp(MIN_BREADTH, MAX_BREADTH);
    let active = select_active_criteria(spec, local_checks);
    let all_ids: Vec<String> = active.iter().map(|c| c.id.clone()).collect();
    let topic = spec.topic.trim();
    let mut acc = TrackCollector::new(target_n);

    for crit in &active {
        let hint = crit
            .search_hints
            .first()
            .map_or(crit.title.as_str(), String::as_str);
        acc.push_unique(
            crit.title.clone(),
            vec![crit.id.clone()],
            format!("{topic} {}", hint.trim()),
        );
    }
    for gap in &witness.gap_prompts {
        acc.push_unique(
            format!("gap:{gap}"),
            all_ids.clone(),
            format!("{topic} {}", gap.trim()),
        );
    }
    for angle in [
        "limitations counterevidence failure modes",
        "benchmarks architecture comparison",
        "specification edge cases trade-offs",
        "production deployment pitfalls",
    ] {
        acc.push_unique(
            format!("angle:{angle}"),
            all_ids.clone(),
            format!("{topic} {angle}"),
        );
    }
    acc.tracks
}

fn compute_plan_digest(
    spec: &ResearchSpec,
    witness: &LocalRecallWitness,
    branches: &[BranchPlan],
) -> String {
    let mut h = Sha256::new();
    h.update(b"2brain.research-plan/v1\0");
    hash_str(&mut h, &spec.spec_digest());
    hash_str(&mut h, &witness.recall_digest);
    for b in branches {
        hash_str(&mut h, &b.branch_id);
        hash_str(&mut h, b.query.as_str());
        hash_str(&mut h, &b.fingerprint);
    }
    hex_digest(h.finalize())
}

/// Phase 2 complete: deterministic `2..=5` branch plan compiled, ready for parallel execution.
pub struct SparcPlanned {
    spec: ResearchSpec,
    witness: LocalRecallWitness,
    plan: ResearchPlan,
}

impl SparcPlanned {
    #[must_use]
    pub fn plan(&self) -> &ResearchPlan {
        &self.plan
    }

    /// Phase 3: Ingest parallel branch outcomes into bounded `ReTree` nodes and track stragglers.
    pub fn ingest_fanout(
        mut self,
        outcomes: Vec<BranchOutcome>,
    ) -> Result<SparcFannedOut, ResearchError> {
        let mut nodes = Vec::new();
        let mut statuses = Vec::with_capacity(outcomes.len());
        let mut incomplete_branches = 0usize;
        for outcome in outcomes {
            if !matches!(outcome.status, BranchStatus::Completed) {
                incomplete_branches += 1;
            }
            self.plan.budget.consume(
                outcome.ops_executed,
                outcome.tokens_used,
                outcome.cost_microusd,
            );
            statuses.push((outcome.branch_id.clone(), outcome.status));
            for passage in &outcome.passages {
                nodes.push(build_retree_node(&outcome.branch_id, 3, passage)?);
            }
        }
        statuses.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(SparcFannedOut {
            spec: self.spec,
            witness: self.witness,
            budget: self.plan.budget,
            nodes,
            branch_statuses: statuses,
            incomplete_branches,
        })
    }
}

/// Phase 3 complete: parallel fan-out compressed into bounded `ReTree` nodes.
pub struct SparcFannedOut {
    spec: ResearchSpec,
    witness: LocalRecallWitness,
    budget: ResearchBudget,
    nodes: Vec<ReTreeNode>,
    branch_statuses: Vec<(String, BranchStatus)>,
    incomplete_branches: usize,
}

impl SparcFannedOut {
    /// Phase 4a: Run ephemeral InfraNodus `(M, C, E)` analysis (`optimize_reasoning`) over
    /// DLP-cloud-eligible local notes vs. canonically deduplicated `ReTree` summaries (`0` CSR edits).
    #[must_use]
    pub fn analyze_refinement(&self) -> RefinementAssessment {
        let (unique_nodes, _) = deduplicate_canonical_nodes(&self.nodes);
        let draft_text: String = unique_nodes
            .iter()
            .map(|n| n.summary.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let cloud_sources: Vec<(&tb_contracts::Locator, &str)> = self
            .witness
            .local_notes
            .iter()
            .filter(|n| n.dlp_cloud_eligible)
            .map(|n| (&n.locator, n.text.as_str()))
            .collect();
        let report = optimize_reasoning(cloud_sources, &draft_text);
        let needs_gap_fill = !self.budget.is_exhausted()
            && !matches!(report.steering_mode, ReasoningSteeringMode::Balanced);
        let proposed_raw_queries = derive_refinement_queries(&self.spec, &report);
        RefinementAssessment {
            report,
            needs_gap_fill,
            proposed_raw_queries,
        }
    }

    /// Compile DLP-screened queries for the single allowed `(M, C, E)` refinement pass (`<= 1`).
    pub fn plan_refinement_pass(
        &self,
        assessment: &RefinementAssessment,
        screener: &dyn QueryScreener,
    ) -> Result<Vec<BranchPlan>, ResearchError> {
        let mut plans = Vec::new();
        let cap = self.spec.budget.max_breadth.min(2);
        for (idx, raw) in assessment.proposed_raw_queries.iter().take(cap).enumerate() {
            let screened = ScreenedQuery::screen(raw, screener)?;
            plans.push(ResearchPlan::make_branch(
                &self.spec,
                &self.witness,
                BranchPlanSpec {
                    branch_id: format!("refine-{}", idx + 1),
                    focus: format!("mce:{:?}", assessment.report.steering_mode),
                    target_criteria: self.spec.criteria.iter().map(|c| c.id.clone()).collect(),
                    query: screened,
                },
            ));
        }
        Ok(plans)
    }

    /// Skip optional refinement pass (`refinement_passes = 0`).
    #[must_use]
    pub fn skip_refinement(self, report: ReasoningSteeringReport) -> SparcRefined {
        SparcRefined {
            spec: self.spec,
            witness: self.witness,
            budget: self.budget,
            nodes: self.nodes,
            branch_statuses: self.branch_statuses,
            incomplete_branches: self.incomplete_branches,
            refinement_report: report,
            refinement_passes: 0,
        }
    }

    /// Consume `SparcFannedOut` into `SparcRefined` with the single allowed gap-filling pass.
    /// Typestate ownership makes a second refinement pass unrepresentable at compile time.
    pub fn apply_refinement_pass(
        mut self,
        report: ReasoningSteeringReport,
        outcomes: Vec<BranchOutcome>,
    ) -> Result<SparcRefined, ResearchError> {
        for outcome in outcomes {
            if !matches!(outcome.status, BranchStatus::Completed) {
                self.incomplete_branches += 1;
            }
            self.budget.consume(
                outcome.ops_executed,
                outcome.tokens_used,
                outcome.cost_microusd,
            );
            self.branch_statuses
                .push((outcome.branch_id.clone(), outcome.status));
            for passage in &outcome.passages {
                self.nodes
                    .push(build_retree_node(&outcome.branch_id, 4, passage)?);
            }
        }
        self.branch_statuses.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(SparcRefined {
            spec: self.spec,
            witness: self.witness,
            budget: self.budget,
            nodes: self.nodes,
            branch_statuses: self.branch_statuses,
            incomplete_branches: self.incomplete_branches,
            refinement_report: report,
            refinement_passes: MAX_REFINEMENT_PASSES,
        })
    }
}

fn derive_refinement_queries(spec: &ResearchSpec, report: &ReasoningSteeringReport) -> Vec<String> {
    let mut queries = Vec::new();
    if !report.cross_layer.vault_only_blind_spots.is_empty() {
        let terms: Vec<&str> = report
            .cross_layer
            .vault_only_blind_spots
            .iter()
            .take(4)
            .map(String::as_str)
            .collect();
        queries.push(format!("{} {}", spec.topic.trim(), terms.join(" ")));
    }
    match report.steering_mode {
        ReasoningSteeringMode::Diversify => {
            queries.push(format!(
                "{} counterexamples alternative approaches",
                spec.topic.trim()
            ));
        }
        ReasoningSteeringMode::Consolidate => {
            queries.push(format!(
                "{} synthesis causal architecture",
                spec.topic.trim()
            ));
        }
        ReasoningSteeringMode::BridgeBlindSpots | ReasoningSteeringMode::Balanced => {}
    }
    queries
}

/// Phase 4a complete (`0` or `1` refinement pass applied); no further refinement possible.
pub struct SparcRefined {
    spec: ResearchSpec,
    witness: LocalRecallWitness,
    budget: ResearchBudget,
    nodes: Vec<ReTreeNode>,
    branch_statuses: Vec<(String, BranchStatus)>,
    incomplete_branches: usize,
    refinement_report: ReasoningSteeringReport,
    refinement_passes: u8,
}

impl SparcRefined {
    #[must_use]
    pub const fn refinement_passes(&self) -> u8 {
        self.refinement_passes
    }

    /// Phase 4b: Evaluate canonical log-space two-sided `EvidenceTree` e-process and conflicts.
    pub fn evaluate_evidence(self) -> Result<SparcEvaluated, ResearchError> {
        let (unique_nodes, _) = deduplicate_canonical_nodes(&self.nodes);
        let evaluation = evaluate_evidence_tree(
            &self.spec.criteria,
            &self.witness,
            &self.nodes,
            (self.spec.alpha, self.incomplete_branches),
        )?;
        Ok(SparcEvaluated {
            spec: self.spec,
            witness: self.witness,
            budget: self.budget,
            unique_nodes,
            branch_statuses: self.branch_statuses,
            refinement_report: self.refinement_report,
            refinement_passes: self.refinement_passes,
            evaluation,
        })
    }
}

/// Phase 4 complete: evidence evaluated, conflicts preserved, ready for grounded Phase 5 writeback.
pub struct SparcEvaluated {
    spec: ResearchSpec,
    witness: LocalRecallWitness,
    budget: ResearchBudget,
    unique_nodes: Vec<ReTreeNode>,
    branch_statuses: Vec<(String, BranchStatus)>,
    refinement_report: ReasoningSteeringReport,
    refinement_passes: u8,
    evaluation: EvidenceEvaluation,
}

impl SparcEvaluated {
    #[must_use]
    pub fn evaluation(&self) -> &EvidenceEvaluation {
        &self.evaluation
    }

    /// Phase 5: Compile Evidence Plane & Synthesis Plane drafts with verified `Support(s)` links.
    pub fn finalize(
        self,
        writeback_cfg: &WritebackConfig,
    ) -> Result<FinalizedResearch, ResearchError> {
        let drafts = compile_writeback_drafts(
            &WritebackInput {
                spec: &self.spec,
                witness: &self.witness,
                unique_nodes: &self.unique_nodes,
                eval: &self.evaluation,
            },
            writeback_cfg,
        )?;
        let stopped_reason = self.evaluation.stopped_reason.clone();
        let external_ops = self.budget.spent_ops;
        Ok(FinalizedResearch {
            schema_version: RESEARCH_SCHEMA_VERSION.to_owned(),
            task_id: self.spec.task_id.clone(),
            topic: self.spec.topic.clone(),
            scope: self.spec.scope.clone(),
            spec_digest: self.spec.spec_digest(),
            local_recall_digest: self.witness.recall_digest,
            snapshot_generation: self.witness.snapshot_generation,
            scope_repo: self.witness.scope_repo,
            external_ops,
            refinement_passes: self.refinement_passes,
            branch_statuses: self.branch_statuses,
            budget: self.budget,
            retree_nodes: self.unique_nodes,
            refinement_report: Some(self.refinement_report),
            evaluation: self.evaluation,
            drafts,
            stopped_reason,
        })
    }
}
