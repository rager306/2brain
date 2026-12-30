//! `tb_context` v2 — CPU-Memorilla++ query-conditioned context assembly with
//! provenance-weighted kernel-seeded PPR, submodular orthogonal slot selection,
//! Graded-Fidelity Packing (`L0`/`L1`/`L2`), live-disk SHA-256 verification,
//! Rule #18 repo isolation, and generation-fenced content-addressed `ETag` deltas.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use serde_json::{Value, json};
use tb_cognition::{
    ClaimRecord, CochangeConfig, CochangeEdge, CriterionFragment, CriterionSpec,
    OrthogonalSlotCandidate, PprConfig, SolverStopReason,
    audit_contradictions as run_contradictions, compute_cochange_edges, evaluate_criterion,
    run_kernel_seeded_ppr_with_cochange, select_orthogonal_slots,
};
use tb_contracts::{Assessment, Generation, Locator, RevisionDigest};
use tb_search::{
    QueryClass, SearchHit, distinct_terms, excerpt, query_channel_profile, split_keyword_soup,
};
use tb_syntax::{Anchor, tokenize};

use crate::{
    App, AppError, IndexedFile, VaultSnapshot, WorkspaceStore, extract_claims_scoped, file_stem,
};

struct ContextBudgetTracker<'a> {
    max_tokens: Option<usize>,
    used_utf8_bytes: &'a mut usize,
    used_chars: &'a mut usize,
    any_note_truncated: &'a mut bool,
    rationale_etag_keys: &'a mut Vec<String>,
}

fn is_rationale_note_kind(dtype_lower: &str, path: &str) -> bool {
    let path_lower = path.to_ascii_lowercase();
    matches!(
        dtype_lower,
        "error-fix" | "error_fix" | "decision" | "adr" | "postmortem"
    ) || path_lower.contains("error-fix")
        || path_lower.contains("decisions/")
        || path_lower.contains("adr/")
}

fn collect_scoped_rationale_candidates(
    snap: &VaultSnapshot,
    selected: &BTreeSet<Locator>,
    repo: Option<&str>,
    not_yet_known_locs: &BTreeSet<Locator>,
    gate: ContextFpaGate<'_>,
) -> Vec<(Locator, String)> {
    let mut seen: BTreeSet<Locator> = BTreeSet::new();
    let mut out: Vec<(Locator, String)> = Vec::new();
    for sel in selected {
        let Some(nid) = snap.graph.node_id(sel) else {
            continue;
        };
        let neighbors: BTreeSet<Locator> = snap
            .graph
            .out_neighbors(nid)
            .0
            .iter()
            .chain(snap.graph.in_neighbors(nid).0.iter())
            .filter_map(|&v| snap.graph.locator(v))
            .filter(|loc| {
                *loc != sel
                    && !selected.contains(*loc)
                    && !not_yet_known_locs.contains(*loc)
                    && !is_context_fpa_excluded(snap, loc, gate)
                    && repo.is_none_or(|r| loc.repo == r)
            })
            .cloned()
            .collect();
        for neighbor in neighbors {
            let Some(file) = snap.files.get(&neighbor) else {
                continue;
            };
            let dtype_lower = file
                .declared_type
                .as_deref()
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            if is_rationale_note_kind(&dtype_lower, &neighbor.path) && seen.insert(neighbor.clone())
            {
                out.push((neighbor, dtype_lower));
            }
        }
    }
    out
}

fn build_rationale_note_entry(
    neighbor: &Locator,
    file: &IndexedFile,
    dtype_lower: String,
) -> (String, Value) {
    let summary: String = file
        .description
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| file.body().trim())
        .chars()
        .take(160)
        .collect();
    let kind = if dtype_lower.is_empty() {
        "rationale_note".to_owned()
    } else {
        dtype_lower
    };
    let etag_key = format!(
        "note:{}/{}:{}",
        neighbor.repo,
        neighbor.path,
        file.sha256.to_hex()
    );
    let hint = json!({
        "source": "note",
        "kind": kind,
        "repo": neighbor.repo,
        "path": neighbor.path,
        "summary": summary,
    });
    (etag_key, hint)
}

fn matching_latest_decisions(
    all_decisions: Vec<crate::ReviewDecision>,
    selected: &BTreeSet<Locator>,
) -> Vec<crate::ReviewDecision> {
    let mut latest: BTreeMap<(String, String), crate::ReviewDecision> = BTreeMap::new();
    for d in all_decisions {
        latest.insert((d.target_kind.clone(), d.id.clone()), d);
    }
    let needles: Vec<String> = selected
        .iter()
        .flat_map(|loc| {
            let mut out = vec![loc.path.to_ascii_lowercase()];
            let stem = file_stem(&loc.path).to_ascii_lowercase();
            if stem.chars().count() >= 4 {
                out.push(stem);
            }
            out
        })
        .collect();
    latest
        .into_values()
        .filter(|d| {
            if d.rationale.trim().is_empty() {
                return false;
            }
            let hay = format!("{} {}", d.id, d.rationale).to_ascii_lowercase();
            needles.iter().any(|n| hay.contains(n.as_str()))
        })
        .collect()
}

fn build_rationale_decision_entry(d: &crate::ReviewDecision) -> (String, Value) {
    let summary: String = d.rationale.chars().take(160).collect();
    let rationale_digest = RevisionDigest::of_bytes(d.rationale.as_bytes()).to_hex();
    let etag_key = format!(
        "decision:{}:{}:{}:{}:{}",
        d.target_kind, d.id, d.decision, d.decided_at, rationale_digest
    );
    let hint = json!({
        "source": "review_decision",
        "kind": d.target_kind,
        "id": d.id,
        "decision": d.decision,
        "summary": summary,
    });
    (etag_key, hint)
}

fn unavailable_decision_assessment(
    err: &crate::StoreError,
    etag_keys: &mut Vec<String>,
) -> (Assessment<usize>, usize, bool) {
    let err_s = err.to_string();
    let err_digest = RevisionDigest::of_bytes(err_s.as_bytes()).to_hex();
    etag_keys.push(format!("decision_error:{err_digest}"));
    (
        Assessment::Unavailable {
            reason: format!("review-decisions.jsonl unreadable or malformed: {err_s}"),
        },
        0,
        false,
    )
}

fn build_decision_assessment(
    added: usize,
    decisions_total: usize,
    omitted_more: bool,
    etag_keys: &mut Vec<String>,
) -> Assessment<usize> {
    if omitted_more {
        etag_keys.push("decision_truncated".to_owned());
        etag_keys.push(format!("rationale_decisions_total:{decisions_total}"));
        Assessment::Incomplete {
            partial: added,
            reason: "matching review decisions exceeded rationale hint cap (5)".to_owned(),
        }
    } else if added > 0 {
        Assessment::Available { items: added }
    } else {
        Assessment::AssessedEmpty
    }
}

fn collect_candidate_neighbors(
    snap: &VaultSnapshot,
    cand_loc: &Locator,
    repo: Option<&str>,
    (not_yet_known_locs, gate, neighbor_set): (
        &BTreeSet<Locator>,
        ContextFpaGate<'_>,
        &mut BTreeSet<Locator>,
    ),
) {
    let Some(nid) = snap.graph.node_id(cand_loc) else {
        return;
    };
    for &v in snap
        .graph
        .out_neighbors(nid)
        .0
        .iter()
        .chain(snap.graph.in_neighbors(nid).0.iter())
    {
        if let Some(loc) = snap.graph.locator(v)
            && loc != cand_loc
            && repo.is_none_or(|r| loc.repo == r)
            && !not_yet_known_locs.contains(loc)
            && !is_context_fpa_excluded(snap, loc, gate)
        {
            neighbor_set.insert(loc.clone());
        }
    }
}

fn insert_neighbors_and_rationale(
    context_obj: &mut serde_json::Map<String, Value>,
    neighbor_set: BTreeSet<Locator>,
    rationale_hints: Vec<Value>,
    (rationale_total, rationale_truncated): (usize, bool),
) {
    let related_neighbors_total = neighbor_set.len();
    let related_neighbors: Vec<_> = neighbor_set.into_iter().take(10).collect();
    context_obj.insert("related_neighbors".into(), json!(related_neighbors));
    context_obj.insert(
        "related_neighbors_total".into(),
        json!(related_neighbors_total),
    );
    context_obj.insert(
        "related_neighbors_truncated".into(),
        json!(related_neighbors_total > related_neighbors.len()),
    );
    context_obj.insert("rationale_hints".into(), json!(rationale_hints));
    context_obj.insert("rationale_hints_total".into(), json!(rationale_total));
    context_obj.insert(
        "rationale_hints_truncated".into(),
        json!(rationale_truncated),
    );
}

fn insert_rejected_approaches_fields(
    obj: &mut serde_json::Map<String, Value>,
    rejected: &[crate::RejectedApproachMatch],
) {
    if !rejected.is_empty() {
        obj.insert(
            "rejected_approaches_heading".into(),
            json!(crate::REJECTED_APPROACHES_HEADING),
        );
        obj.insert("rejected_approaches".into(), json!(rejected));
    }
}

fn compute_projection_manifest_counts(
    snap: &VaultSnapshot,
    repo: Option<&str>,
) -> (usize, usize, usize) {
    let Some(allowed) = repo else {
        return (
            snap.files.len(),
            snap.graph.node_count(),
            snap.graph.edge_count(),
        );
    };
    let fc = snap.files.keys().filter(|l| l.repo == allowed).count();
    let mut nc = 0usize;
    let mut ec = 0usize;
    for u in 0..snap.graph.node_count() {
        let nid = tb_contracts::NodeId(u32::try_from(u).unwrap_or(u32::MAX));
        if snap.graph.locator(nid).is_some_and(|l| l.repo == allowed) {
            nc += 1;
            let (outs, _) = snap.graph.out_neighbors(nid);
            ec += outs
                .iter()
                .filter(|&&v| snap.graph.locator(v).is_some_and(|l| l.repo == allowed))
                .count();
        }
    }
    (fc, nc, ec)
}

fn evaluate_context_criterion(
    criterion: Option<&CriterionSpec>,
    fragments: &[Value],
    any_note_truncated: bool,
    omitted_companions: usize,
) -> Result<Value, AppError> {
    let Some(spec) = criterion else {
        return Ok(json!({
            "version": "2brain.criterion/v1",
            "method": "none",
            "sufficiency": "unknown",
            "satisfied": false,
            "omitted_companions": omitted_companions,
        }));
    };
    let crit_frags: Vec<CriterionFragment<'_>> = fragments
        .iter()
        .filter_map(|f| {
            Some(CriterionFragment {
                repo: f.get("repo")?.as_str()?,
                path: f.get("path")?.as_str()?,
                sha256: f.get("sha256")?.as_str()?,
                text: f.get("text")?.as_str()?,
            })
        })
        .collect();
    let assessment = evaluate_criterion(spec, &crit_frags, any_note_truncated)
        .map_err(AppError::InvalidArguments)?;
    let mut val =
        serde_json::to_value(assessment).map_err(|e| AppError::InvalidArguments(e.to_string()))?;
    if let Some(obj) = val.as_object_mut() {
        obj.insert("omitted_companions".into(), json!(omitted_companions));
    }
    Ok(val)
}

/// Context assembly strategy (`v2` default, `v2_cochange` adding offline Git co-change PPR
/// edges, and `baseline` for legacy lexical-only paired G5 A/B).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Default)]
pub enum ContextStrategy {
    #[default]
    V2,
    V2Cochange,
    Baseline,
}

impl ContextStrategy {
    pub fn parse(raw: &str) -> Result<Self, AppError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "v2" | "" => Ok(Self::V2),
            "v2_cochange" | "cochange" => Ok(Self::V2Cochange),
            "baseline" | "v1" => Ok(Self::Baseline),
            other => Err(AppError::InvalidArguments(format!(
                "invalid context strategy '{other}' (expected 'v2', 'v2_cochange', or 'baseline')"
            ))),
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::V2 => "v2",
            Self::V2Cochange => "v2_cochange",
            Self::Baseline => "baseline",
        }
    }
}

struct RationaleProjection {
    hints: Vec<Value>,
    etag_keys: Vec<String>,
    decisions_assessment: Assessment<usize>,
    notes_total: usize,
    notes_truncated: bool,
    decisions_total: usize,
    decisions_truncated: bool,
}

impl RationaleProjection {
    fn completeness(&self) -> (usize, bool) {
        (
            self.notes_total + self.decisions_total,
            self.notes_truncated || self.decisions_truncated,
        )
    }
}

/// Parameters for [`App::context_with_options`].
#[derive(Clone, Debug)]
pub struct ContextOptions<'a> {
    pub query: &'a str,
    pub repo: Option<&'a str>,
    pub max_notes: usize,
    pub max_chars_per_note: usize,
    pub max_tokens: Option<usize>,
    pub if_none_match: Option<&'a str>,
    pub strategy: ContextStrategy,
    pub criterion: Option<&'a CriterionSpec>,
    pub as_of: Option<&'a str>,
}

struct SelectedCandidate {
    locator: Locator,
    score: f64,
    weak: bool,
    role: &'static str,
    origin: &'static str,
    community_id: Option<usize>,
    marginal_gain: Option<f64>,
}

struct PprTelemetry {
    used: bool,
    tau_iqr: Option<f64>,
    iterations: usize,
    bridges_added: usize,
    cochange_edges_used: usize,
}

#[derive(Copy, Clone)]
struct ContextFpaGate<'a> {
    fpa: crate::FpaOptions,
    active_as_of_locs: &'a BTreeSet<Locator>,
}

struct ContextSelectionInput<'a> {
    query: &'a str,
    repo: Option<&'a str>,
    as_of_days: Option<i64>,
    not_yet_known_locs: &'a BTreeSet<Locator>,
    gate: ContextFpaGate<'a>,
    max_notes: usize,
    profile: tb_search::QueryChannelProfile,
    use_cochange: bool,
}

struct ContextEtagInput<'a> {
    generation: Generation,
    feedback_rev: u64,
    query: &'a str,
    repo: Option<&'a str>,
    strategy: ContextStrategy,
    fpa: crate::FpaOptions,
    max_notes: usize,
    max_chars: usize,
    max_tokens: Option<usize>,
    criterion_sha256: Option<&'a str>,
    as_of: Option<&'a str>,
    frags: &'a [(String, String, String, &'static str, &'static str)],
    conflicts: &'a [String],
    supersessions: &'a [String],
    rationale_keys: &'a [String],
}

type ContextSelectionResult = (
    Vec<SelectedCandidate>,
    bool,
    Option<f64>,
    bool,
    PprTelemetry,
    u64,
    usize,
);

impl<W: WorkspaceStore> App<W> {
    /// `tb_context` (Issue #7 D01–D06, KTD5 Release Admission Gate, KTD9 Honest Uncertainty,
    /// CPU-Memorilla++ v2 default).
    pub fn context(
        &self,
        query: &str,
        repo: Option<&str>,
        max_notes: usize,
        max_chars_per_note: usize,
    ) -> Result<Value, AppError> {
        self.context_with_options(ContextOptions {
            query,
            repo,
            max_notes,
            max_chars_per_note,
            max_tokens: None,
            if_none_match: None,
            strategy: ContextStrategy::V2,
            criterion: None,
            as_of: None,
        })
    }

    /// `tb_context` with full v2 controls (`max_tokens`, `if_none_match` ETag delta, `strategy`,
    /// optional caller-supplied `criterion`, and optional `as_of` ISO-8601 date for `R14`).
    pub fn context_with_options(&self, opts: ContextOptions<'_>) -> Result<Value, AppError> {
        self.context_with_fpa(opts, crate::FpaOptions::default())
    }

    /// `tb_context` with explicit FPA serving admission controls (`ADR-0015` / `spec/04` C1-FPA).
    pub fn context_with_fpa(
        &self,
        opts: ContextOptions<'_>,
        fpa: crate::FpaOptions,
    ) -> Result<Value, AppError> {
        let started = std::time::Instant::now();
        // Fail closed on invalid caller-supplied criterion BEFORE touching snapshots or disk (U4/R7).
        if let Some(spec) = opts.criterion {
            spec.validate().map_err(AppError::InvalidArguments)?;
        }
        // Fail closed on malformed `as_of` date BEFORE touching snapshots or disk (R14 / Rule #34).
        let validated_as_of = match opts.as_of {
            None => None,
            Some(raw) => match tb_cognition::parse_iso_date_prefix(raw) {
                Some(valid) => Some(valid),
                None => {
                    return Err(AppError::InvalidArguments(format!(
                        "invalid 'as_of' date '{raw}': expected ISO-8601 YYYY-MM-DD"
                    )));
                }
            },
        };
        match self.assemble_context_once(&opts, fpa, validated_as_of, started) {
            Ok(v) => Ok(v),
            Err(AppError::SnapshotStale) => {
                if self.reload_full_serialized()?.is_some() {
                    self.assemble_context_once(&opts, fpa, validated_as_of, started)
                } else {
                    Err(AppError::SnapshotStale)
                }
            }
            Err(err) => Err(err),
        }
    }

    pub(crate) fn community_map_cached(
        &self,
        snap: &VaultSnapshot,
        repo: Option<&str>,
    ) -> Arc<BTreeMap<Locator, usize>> {
        let gen_before = snap.generation;
        let repo_key = repo.map(str::to_owned);
        let prev_state = if let Ok(guard) = self.community_cache.lock() {
            if let Some((cached_gen, cached_repo, state, map)) = guard.as_ref() {
                if *cached_gen == gen_before && *cached_repo == repo_key {
                    return Arc::clone(map);
                }
                if *cached_repo == repo_key {
                    Some(state.clone())
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        // Wave 14B: Incremental Leiden (folder SHA-256 fingerprints + compacted frozen anchors).
        let update =
            tb_cognition::update_communities_incremental(&snap.graph, prev_state.as_ref(), repo);
        let computed = Arc::new(update.state.labels.clone());
        // B6 / Rule #9: acquire mutex FIRST and check Generation + monotonicity INSIDE the lock.
        if let Ok(mut guard) = self.community_cache.lock()
            && self.snapshot.load().generation == gen_before
            && !guard
                .as_ref()
                .is_some_and(|(cached_gen, _, _, _)| *cached_gen > gen_before)
        {
            *guard = Some((gen_before, repo_key, update.state, Arc::clone(&computed)));
        }
        computed
    }

    fn cochange_edges_cached(
        &self,
        snap: &VaultSnapshot,
        repo: Option<&str>,
    ) -> Arc<[CochangeEdge]> {
        let gen_before = snap.generation;
        let repo_key = repo.map(str::to_owned);
        if let Ok(guard) = self.cochange_cache.lock()
            && let Some((cached_gen, cached_repo, edges)) = guard.as_ref()
            && *cached_gen == gen_before
            && *cached_repo == repo_key
        {
            return Arc::clone(edges);
        }
        let raw_commits = self
            .store
            .load_cochange_commits(repo, 400)
            .unwrap_or_default();
        // Filter historical commits strictly to live indexed snapshot notes BEFORE computing
        // co-change pairs so deleted/renamed/ignored files cannot consume top-K neighbor slots
        // or push commits over `max_files_per_commit`.
        let live_commits: Vec<Vec<Locator>> = raw_commits
            .into_iter()
            .map(|c| {
                c.into_iter()
                    .filter(|loc| {
                        repo.is_none_or(|r| loc.repo == r) && snap.files.contains_key(loc)
                    })
                    .collect::<Vec<_>>()
            })
            .filter(|c| c.len() >= 2)
            .collect();
        let cfg = CochangeConfig::default();
        let computed: Arc<[CochangeEdge]> = Arc::from(compute_cochange_edges(&live_commits, &cfg));
        self.store_cochange_cache_if_fresh(gen_before, repo_key, &computed);
        computed
    }

    fn store_cochange_cache_if_fresh(
        &self,
        gen_before: Generation,
        repo_key: Option<String>,
        computed: &Arc<[CochangeEdge]>,
    ) {
        let Ok(mut guard) = self.cochange_cache.lock() else {
            return;
        };
        let is_current = self.snapshot.load().generation == gen_before;
        let not_regressed = guard.as_ref().is_none_or(|(g, _, _)| *g <= gen_before);
        if is_current && not_regressed {
            *guard = Some((gen_before, repo_key, Arc::clone(computed)));
        }
    }

    fn assemble_context_once(
        &self,
        opts: &ContextOptions<'_>,
        fpa: crate::FpaOptions,
        validated_as_of: Option<&str>,
        started: std::time::Instant,
    ) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let gen_before = snap.generation;
        let query = opts.query;
        let repo = opts.repo;
        let as_of_days = validated_as_of.and_then(tb_search::parse_iso_date_exact);
        let max_notes = opts.max_notes.clamp(1, 20);
        let max_chars = opts.max_chars_per_note.clamp(100, 4000);
        let max_tokens_clamped = opts.max_tokens.map(|t| t.clamp(128, 32_000));
        let total_char_budget = max_tokens_clamped
            .map(|t| t.saturating_mul(4))
            .unwrap_or_else(|| max_notes.saturating_mul(max_chars));
        let l0_cap = if max_tokens_clamped.is_some() {
            (total_char_budget / 3).min(max_chars).max(160)
        } else {
            max_chars
        };

        let profile = query_channel_profile(query, true);
        let mut terms = excerpt_terms_for_query(query, profile.class);
        for tok in snap.search.excerpt_terms_for(query, false, profile.class) {
            if !terms.contains(&tok) {
                terms.push(tok);
            }
        }

        // Issue #7 D03/D04/R14 + Rule #18 / Rule #30 / Rule #34: scope claim extraction strictly
        // to authorized `repo` and identify retrospective `NotYetKnown` claims (`observed_at > as_of`)
        // BEFORE candidate selection so future claims cannot leak into lexical hits, PPR bridges,
        // `related_neighbors`, Pass 1 claim companions, or `supersession_summaries`, while still
        // preserving `relevant_claims` for `run_contradictions` `temporal_summary`.
        let scoped_claims: Vec<ClaimRecord> = extract_claims_scoped(&snap, repo);
        let (not_yet_known_locs, active_as_of_locs) =
            crate::fpa::compute_as_of_sets(&scoped_claims, validated_as_of);
        let gate = ContextFpaGate {
            fpa,
            active_as_of_locs: &active_as_of_locs,
        };
        let sel_in = ContextSelectionInput {
            query,
            repo,
            as_of_days,
            not_yet_known_locs: &not_yet_known_locs,
            gate,
            max_notes,
            profile,
            use_cochange: matches!(opts.strategy, ContextStrategy::V2Cochange),
        };
        let (
            selected,
            truncated_by_limit,
            ratio12,
            low_confidence,
            ppr_info,
            feedback_rev,
            collapsed_family_count,
        ) = match opts.strategy {
            ContextStrategy::Baseline => select_context_baseline(&snap, &sel_in),
            ContextStrategy::V2 | ContextStrategy::V2Cochange => {
                self.select_context_v2(&snap, &sel_in)
            }
        };

        let mut any_note_truncated = truncated_by_limit;
        let mut fragments: Vec<Value> = Vec::new();
        let mut frag_chars: Vec<usize> = Vec::new();
        let mut frag_bytes: Vec<usize> = Vec::new();
        let mut frag_locs: Vec<Locator> = Vec::new();
        let mut etag_frags: Vec<(String, String, String, &'static str, &'static str)> = Vec::new();
        let mut selected_locators: BTreeSet<Locator> = BTreeSet::new();
        let mut neighbor_set: BTreeSet<Locator> = BTreeSet::new();
        let mut used_chars = 0usize;
        let mut used_utf8_bytes = 0usize;

        for (slot_idx, cand) in selected.into_iter().enumerate() {
            let remaining = total_char_budget.saturating_sub(used_chars);
            if max_tokens_clamped.is_some() && remaining < 64 && !fragments.is_empty() {
                any_note_truncated = true;
                break;
            }
            if let Some(file) = snap.files.get(&cand.locator) {
                // Rule #2: Verify live disk revision before releasing fragment text (or ETag delta)
                // so external edits cannot silently serve stale excerpts alongside live tb_content.
                let (_, live_receipt) = self
                    .store
                    .read_exact(&file.locator)
                    .map_err(|_| AppError::SnapshotStale)?;
                if live_receipt.sha256 != file.sha256 {
                    return Err(AppError::SnapshotStale);
                }

                let (fidelity_tier, window, was_trunc) = match opts.strategy {
                    ContextStrategy::Baseline => {
                        let cap = if max_tokens_clamped.is_some() {
                            max_chars.min(remaining)
                        } else {
                            max_chars
                        };
                        let body = file.body();
                        if body.chars().count() <= cap {
                            ("L0", body.to_owned(), false)
                        } else {
                            let mut ex = excerpt(body, &terms, cap);
                            if ex.chars().count() > cap {
                                ex = ex.chars().take(cap).collect();
                            }
                            ("L0", ex, true)
                        }
                    }
                    ContextStrategy::V2 | ContextStrategy::V2Cochange => {
                        pack_fragment_graded(file, &terms, slot_idx, max_chars, l0_cap, remaining)
                    }
                };
                if was_trunc {
                    any_note_truncated = true;
                }
                let wlen = window.chars().count();
                let wbytes = window.len();
                used_chars = used_chars.saturating_add(wlen);
                used_utf8_bytes = used_utf8_bytes.saturating_add(wbytes);
                // Rule #18 / Wave 52B: iterate direct 1-hop CSR neighbors and filter by `repo` /
                // `as_of` / FPA BEFORE capping so revoked-repo edges cannot starve valid neighbors
                // and `related_neighbors_total` reflects the exact pre-cap count.
                collect_candidate_neighbors(
                    &snap,
                    &cand.locator,
                    repo,
                    (&not_yet_known_locs, gate, &mut neighbor_set),
                );
                let sha_hex = file.sha256.to_hex();
                selected_locators.insert(file.locator.clone());
                frag_locs.push(file.locator.clone());
                frag_chars.push(wlen);
                frag_bytes.push(wbytes);
                etag_frags.push((
                    file.locator.repo.clone(),
                    file.locator.path.clone(),
                    sha_hex.clone(),
                    fidelity_tier,
                    cand.role,
                ));
                fragments.push(json!({
                    "repo": file.locator.repo,
                    "path": file.locator.path,
                    "sha256": sha_hex,
                    "role": cand.role,
                    "origin": cand.origin,
                    "fidelity_tier": fidelity_tier,
                    "score": cand.score,
                    "marginal_gain": cand.marginal_gain,
                    "community_id": cand.community_id,
                    "weak": cand.weak,
                    "description": file.description,
                    "text": window,
                }));
            }
        }

        // Pass 1: discover claim keys and both ends of conflict/supersession relations touching
        // selected fragments (plus opposite-polarity peers sharing a claim_key), excluding
        // `NotYetKnown` claims relative to `as_of` from companion hydration while recording
        // outgoing targets into `audit_referenced_targets` for Pass 2 `run_contradictions` (B3).
        let mut selected_claim_keys: HashSet<String> = HashSet::new();
        let mut claim_key_holders: BTreeMap<String, Vec<Locator>> = BTreeMap::new();
        let mut companion_candidates: BTreeSet<Locator> = BTreeSet::new();
        let mut promote_bridge_poles: BTreeSet<Locator> = BTreeSet::new();
        let mut audit_referenced_targets: BTreeSet<Locator> = BTreeSet::new();
        for claim in &scoped_claims {
            if not_yet_known_locs.contains(&claim.locator) {
                continue;
            }
            let claim_selected = selected_locators.contains(&claim.locator);
            let touches_other_selected = claim
                .conflicts_with
                .iter()
                .any(|c| *c != claim.locator && selected_locators.contains(c))
                || claim
                    .supersedes
                    .iter()
                    .any(|s| *s != claim.locator && selected_locators.contains(s));
            let touches_selected = claim_selected || touches_other_selected;
            if touches_selected {
                if let Some(ref k) = claim.claim_key {
                    selected_claim_keys.insert(k.clone());
                    // Record ALL `touches_selected` claims (including unselected companion
                    // candidates) so a selected `graph_bridge` sharing `claim_key` with an
                    // unselected companion is also promoted to `exception_or_pole` at `L0`.
                    claim_key_holders
                        .entry(k.clone())
                        .or_default()
                        .push(claim.locator.clone());
                }
                if !claim_selected {
                    companion_candidates.insert(claim.locator.clone());
                } else if touches_other_selected {
                    // Wave 40 (Slice 40A): `conflicts_with`/`supersedes` are now structural CSR
                    // edges, so PPR may pull a contradicting/superseding pole in as a
                    // `graph_bridge` before Pass 1; promote it honestly to `exception_or_pole`.
                    promote_bridge_poles.insert(claim.locator.clone());
                }
                for c in &claim.conflicts_with {
                    audit_referenced_targets.insert(c.clone());
                    if !selected_locators.contains(c) && !not_yet_known_locs.contains(c) {
                        companion_candidates.insert(c.clone());
                    } else if *c != claim.locator && selected_locators.contains(c) {
                        promote_bridge_poles.insert(c.clone());
                    }
                }
                for s in &claim.supersedes {
                    audit_referenced_targets.insert(s.clone());
                    if !selected_locators.contains(s) && !not_yet_known_locs.contains(s) {
                        companion_candidates.insert(s.clone());
                    } else if *s != claim.locator && selected_locators.contains(s) {
                        promote_bridge_poles.insert(s.clone());
                    }
                }
                for amb in &claim.ambiguous_references {
                    for cand in &amb.candidates {
                        audit_referenced_targets.insert(cand.clone());
                    }
                }
            }
        }
        if !selected_claim_keys.is_empty() {
            for claim in &scoped_claims {
                if not_yet_known_locs.contains(&claim.locator) {
                    continue;
                }
                if let Some(k) = claim.claim_key.as_deref()
                    && selected_claim_keys.contains(k)
                {
                    if !selected_locators.contains(&claim.locator) {
                        companion_candidates.insert(claim.locator.clone());
                    } else if claim_key_holders
                        .get(k)
                        .is_some_and(|holders| holders.iter().any(|h| *h != claim.locator))
                    {
                        promote_bridge_poles.insert(claim.locator.clone());
                    }
                }
            }
        }
        if !promote_bridge_poles.is_empty() {
            for (idx, loc) in frag_locs.iter().enumerate() {
                if promote_bridge_poles.contains(loc)
                    && fragments[idx].get("role").and_then(Value::as_str) == Some("graph_bridge")
                {
                    if let Some(obj) = fragments[idx].as_object_mut() {
                        obj.insert("role".to_owned(), json!("exception_or_pole"));
                    }
                    etag_frags[idx].4 = "exception_or_pole";

                    // Rule #26 / Rule #47: if PPR packed this contradicting/superseding pole at
                    // `L1`/`L2` as a `graph_bridge`, re-pack `file.body()` at `L0` so decisive
                    // exception/supersession prose is preserved for both answerers and `evaluate_criterion`.
                    if etag_frags[idx].3 != "L0"
                        && let Some(file) = snap.files.get(loc)
                    {
                        let remaining_for_slot = total_char_budget
                            .saturating_sub(used_chars.saturating_sub(frag_chars[idx]));
                        let cap = if max_tokens_clamped.is_some() {
                            max_chars.min(remaining_for_slot)
                        } else {
                            max_chars
                        };
                        let body = file.body();
                        let window = if body.chars().count() <= cap {
                            body.to_owned()
                        } else {
                            any_note_truncated = true;
                            let mut ex = excerpt(body, &terms, cap);
                            if ex.chars().count() > cap {
                                ex = ex.chars().take(cap).collect();
                            }
                            ex
                        };
                        let wlen = window.chars().count();
                        let wbytes = window.len();
                        used_chars = used_chars
                            .saturating_sub(frag_chars[idx])
                            .saturating_add(wlen);
                        used_utf8_bytes = used_utf8_bytes
                            .saturating_sub(frag_bytes[idx])
                            .saturating_add(wbytes);
                        frag_chars[idx] = wlen;
                        frag_bytes[idx] = wbytes;
                        etag_frags[idx].3 = "L0";
                        if let Some(obj) = fragments[idx].as_object_mut() {
                            obj.insert("fidelity_tier".to_owned(), json!("L0"));
                            obj.insert("text".to_owned(), json!(window));
                        }
                    }
                }
            }
        }

        // Pull in decisive companion notes (conflict poles / superseding notes) under max_notes
        // and max_tokens. If PPR `graph_bridge` slots filled `max_notes`, evict the tail bridge
        // slot first so peripheral bridges never starve contradicting/superseding poles (D03/D04).
        let mut omitted_companions = 0usize;
        for comp_loc in &companion_candidates {
            if fragments.len() >= max_notes {
                if let Some(evict_idx) = fragments
                    .iter()
                    .rposition(|f| f["role"].as_str() == Some("graph_bridge"))
                {
                    fragments.remove(evict_idx);
                    etag_frags.remove(evict_idx);
                    let removed_loc = frag_locs.remove(evict_idx);
                    let removed_chars = frag_chars.remove(evict_idx);
                    let removed_bytes = frag_bytes.remove(evict_idx);
                    selected_locators.remove(&removed_loc);
                    used_chars = used_chars.saturating_sub(removed_chars);
                    used_utf8_bytes = used_utf8_bytes.saturating_sub(removed_bytes);
                    any_note_truncated = true;
                } else {
                    omitted_companions += 1;
                    any_note_truncated = true;
                    continue;
                }
            }
            let remaining = total_char_budget.saturating_sub(used_chars);
            if max_tokens_clamped.is_some() && remaining < 64 {
                omitted_companions += 1;
                any_note_truncated = true;
                continue;
            }
            if let Some(file) = snap.files.get(comp_loc) {
                let (_, live_receipt) = self
                    .store
                    .read_exact(&file.locator)
                    .map_err(|_| AppError::SnapshotStale)?;
                if live_receipt.sha256 != file.sha256 {
                    return Err(AppError::SnapshotStale);
                }
                let cap = if max_tokens_clamped.is_some() {
                    max_chars.min(remaining)
                } else {
                    max_chars
                };
                let body = file.body();
                let text_chars = body.chars().count();
                let window = if text_chars <= cap {
                    body.to_owned()
                } else {
                    any_note_truncated = true;
                    let mut ex = excerpt(body, &terms, cap);
                    if ex.chars().count() > cap {
                        ex = ex.chars().take(cap).collect();
                    }
                    ex
                };
                let wlen = window.chars().count();
                let wbytes = window.len();
                used_chars = used_chars.saturating_add(wlen);
                used_utf8_bytes = used_utf8_bytes.saturating_add(wbytes);
                let sha_hex = file.sha256.to_hex();
                selected_locators.insert(file.locator.clone());
                frag_locs.push(file.locator.clone());
                frag_chars.push(wlen);
                frag_bytes.push(wbytes);
                etag_frags.push((
                    file.locator.repo.clone(),
                    file.locator.path.clone(),
                    sha_hex.clone(),
                    "L0",
                    "exception_or_pole",
                ));
                fragments.push(json!({
                    "repo": file.locator.repo,
                    "path": file.locator.path,
                    "sha256": sha_hex,
                    "role": "exception_or_pole",
                    "origin": "claim_companion",
                    "fidelity_tier": "L0",
                    "score": 0.0,
                    "weak": false,
                    "description": file.description,
                    "text": window,
                }));
            }
        }

        // Pass 2: assemble complete relevant claims from BOTH ends of resolved relations and
        // matching claim_keys (including retrospective `NotYetKnown` claims touching selected
        // locators) before running contradiction audit so `temporal_summary.not_yet_known` is exact.
        let relevant_claims: Vec<ClaimRecord> = scoped_claims
            .into_iter()
            .filter(|c| {
                selected_locators.contains(&c.locator)
                    || companion_candidates.contains(&c.locator)
                    || audit_referenced_targets.contains(&c.locator)
                    || c.claim_key
                        .as_deref()
                        .is_some_and(|k| selected_claim_keys.contains(k))
                    || c.conflicts_with
                        .iter()
                        .any(|x| selected_locators.contains(x))
                    || c.supersedes.iter().any(|x| selected_locators.contains(x))
            })
            .collect();

        let contradiction_report = run_contradictions(&relevant_claims, validated_as_of, 25);
        let conflict_summaries: Vec<String> = contradiction_report
            .conflicts
            .iter()
            .map(|c| format!("[{}] ({:?}) {}", c.conflict_id, c.kind, c.explanation))
            .collect();
        let supersession_summaries: Vec<String> = relevant_claims
            .iter()
            .filter(|c| !not_yet_known_locs.contains(&c.locator))
            .filter_map(|c| {
                let targets: Vec<&str> = c
                    .supersedes
                    .iter()
                    .filter(|l| !not_yet_known_locs.contains(*l))
                    .map(|l| l.path.as_str())
                    .collect();
                if targets.is_empty() {
                    None
                } else {
                    Some(format!(
                        "{} supersedes [{}]",
                        c.locator.path,
                        targets.join(", ")
                    ))
                }
            })
            .collect();

        // Rationale Projection: surface concise same-repo linked `error-fix`/`decision`/`adr`
        // notes (live-disk SHA-256 verified, Rule #2) plus (when unrestricted) persisted
        // `review-decisions.jsonl` rationales (AE8 typed `why.rationale_decisions` on corrupt
        // JSONL without coercing to `[]` or aborting primary context retrieval).
        let rationale = self.project_rationale_hints(
            &snap,
            &selected_locators,
            repo,
            (&not_yet_known_locs, gate),
        )?;
        let rationale_meta = rationale.completeness();
        let rationale_hints = rationale.hints;
        let mut rationale_etag_keys = rationale.etag_keys;
        let rationale_decisions_assessment = rationale.decisions_assessment;

        // Surface matching active `rejected_approach` notes (Rule #2 live-disk SHA-256 verified,
        // Rule #18 repo-scoped, `as_of`-isolated, charged against `max_tokens` content budget,
        // and length-prefixed into ETag so edits invalidate cache).
        let rejected_approaches = self.hydrate_context_rejected_approaches(
            &snap,
            &crate::fpa::RejectedRecallQuery {
                query,
                repo,
                fpa,
                validated_as_of,
                not_yet_known_locs: &not_yet_known_locs,
                active_as_of_locs: gate.active_as_of_locs,
                linked_from: Some(&selected_locators),
                limit: 5,
            },
            ContextBudgetTracker {
                max_tokens: max_tokens_clamped,
                used_utf8_bytes: &mut used_utf8_bytes,
                used_chars: &mut used_chars,
                any_note_truncated: &mut any_note_truncated,
                rationale_etag_keys: &mut rationale_etag_keys,
            },
        )?;

        let estimated_tokens = used_utf8_bytes.div_ceil(4);
        let criterion_sha256 = opts.criterion.map(CriterionSpec::canonical_sha256);
        let etag = compute_context_etag(&ContextEtagInput {
            generation: gen_before,
            feedback_rev,
            query,
            repo,
            strategy: opts.strategy,
            fpa,
            max_notes,
            max_chars,
            max_tokens: max_tokens_clamped,
            criterion_sha256: criterion_sha256.as_deref(),
            as_of: validated_as_of,
            frags: &etag_frags,
            conflicts: &conflict_summaries,
            supersessions: &supersession_summaries,
            rationale_keys: &rationale_etag_keys,
        });

        // KTD5 / U5 / Rule #18 Release Admission Gate: final generation check immediately before
        // returning either a full pack or a compact `not_modified: true` ETag delta.
        if self.snapshot.load().generation != gen_before {
            return Err(AppError::SnapshotStale);
        }

        // R9: measure elapsed wall time AFTER ETag computation and release fence (never in ETag).
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;

        if opts
            .if_none_match
            .is_some_and(|want| want.trim() == etag.as_str())
        {
            let saved_locators: Vec<Value> = etag_frags
                .iter()
                .map(|(r, p, _, _, _)| json!({ "repo": r, "path": p }))
                .collect();
            return Ok(json!({
                "context": {
                    "query": query,
                    "as_of": validated_as_of,
                    "generation": gen_before.0,
                    "etag": etag,
                    "not_modified": true,
                    "strategy": opts.strategy.as_str(),
                    "query_class": profile.class,
                    "alpha": profile.alpha,
                    "low_confidence": low_confidence,
                    "ratio12": ratio12,
                    "cost": {
                        "elapsed_ms": elapsed_ms,
                    },
                    "budget": {
                        "max_notes": max_notes,
                        "used_notes": 0,
                        "max_chars_per_note": max_chars,
                        "max_tokens": max_tokens_clamped,
                        "used_chars": 0,
                        "utf8_bytes": 0,
                        "estimated_tokens": 0,
                        "estimator": "utf8_bytes_div_4",
                        "estimator_version": 1,
                        "exact": false,
                        "full_task": "unavailable",
                        "saved_tokens": estimated_tokens,
                        "saved_notes": etag_frags.len(),
                        "saved_locators": saved_locators,
                    },
                    "fragments": [],
                }
            }));
        }

        let support_assessment: Assessment<usize> = if fragments.is_empty() {
            Assessment::AssessedEmpty
        } else {
            Assessment::Available {
                items: fragments.len(),
            }
        };
        let missingness_assessment: Assessment<bool> = if any_note_truncated {
            Assessment::Incomplete {
                partial: true,
                reason: if omitted_companions > 0 {
                    format!(
                        "bounded by max_notes/max_chars_per_note/max_tokens ({omitted_companions} claim companion note(s) omitted)"
                    )
                } else {
                    "bounded by max_notes, max_chars_per_note, or max_tokens".to_owned()
                },
            }
        } else {
            Assessment::AssessedEmpty
        };
        let conflicts_assessment: Assessment<Vec<String>> = if !conflict_summaries.is_empty() {
            if omitted_companions > 0 {
                Assessment::Incomplete {
                    partial: conflict_summaries,
                    reason: format!(
                        "{omitted_companions} companion claim note(s) exceeded max_notes"
                    ),
                }
            } else {
                Assessment::Available {
                    items: conflict_summaries,
                }
            }
        } else if omitted_companions > 0 {
            Assessment::Incomplete {
                partial: Vec::new(),
                reason: format!("{omitted_companions} companion claim note(s) exceeded max_notes"),
            }
        } else {
            Assessment::AssessedEmpty
        };
        let supersession_assessment: Assessment<Vec<String>> = if !supersession_summaries.is_empty()
        {
            if omitted_companions > 0 {
                Assessment::Incomplete {
                    partial: supersession_summaries,
                    reason: format!(
                        "{omitted_companions} companion claim note(s) exceeded max_notes/max_tokens"
                    ),
                }
            } else {
                Assessment::Available {
                    items: supersession_summaries,
                }
            }
        } else if omitted_companions > 0 {
            Assessment::Incomplete {
                partial: Vec::new(),
                reason: format!(
                    "{omitted_companions} companion claim note(s) exceeded max_notes/max_tokens"
                ),
            }
        } else {
            Assessment::AssessedEmpty
        };

        let (manifest_files, manifest_nodes, manifest_edges) =
            compute_projection_manifest_counts(&snap, repo);

        let criterion_payload = evaluate_context_criterion(
            opts.criterion,
            &fragments,
            any_note_truncated,
            omitted_companions,
        )?;
        let mut why_obj = serde_json::Map::new();
        why_obj.insert("support".into(), json!(support_assessment));
        why_obj.insert("missingness".into(), json!(missingness_assessment));
        why_obj.insert("conflicts".into(), json!(conflicts_assessment));
        why_obj.insert("supersession".into(), json!(supersession_assessment));
        why_obj.insert(
            "rationale_decisions".into(),
            json!(rationale_decisions_assessment),
        );
        if collapsed_family_count > 0 {
            why_obj.insert(
                "collapsed_family_count".into(),
                json!(collapsed_family_count),
            );
        }
        let mut context_obj = serde_json::Map::new();
        context_obj.insert("query".into(), json!(query));
        context_obj.insert("as_of".into(), json!(validated_as_of));
        context_obj.insert("generation".into(), json!(gen_before.0));
        context_obj.insert("etag".into(), json!(etag));
        context_obj.insert("not_modified".into(), json!(false));
        context_obj.insert("strategy".into(), json!(opts.strategy.as_str()));
        context_obj.insert("query_class".into(), json!(profile.class));
        context_obj.insert("alpha".into(), json!(profile.alpha));
        context_obj.insert("low_confidence".into(), json!(low_confidence));
        context_obj.insert("ratio12".into(), json!(ratio12));
        context_obj.insert("cost".into(), json!({ "elapsed_ms": elapsed_ms }));
        context_obj.insert(
            "ppr".into(),
            json!({
                "used": ppr_info.used,
                "tau_iqr": ppr_info.tau_iqr,
                "iterations": ppr_info.iterations,
                "bridges_added": ppr_info.bridges_added,
                "cochange_edges_used": ppr_info.cochange_edges_used,
            }),
        );
        context_obj.insert(
            "projection_manifest".into(),
            json!({
                "generation": gen_before.0,
                "indexed_files": manifest_files,
                "node_count": manifest_nodes,
                "edge_count": manifest_edges,
            }),
        );
        context_obj.insert(
            "budget".into(),
            json!({
                "max_notes": max_notes,
                "used_notes": fragments.len(),
                "max_chars_per_note": max_chars,
                "max_tokens": max_tokens_clamped,
                "used_chars": used_chars,
                "utf8_bytes": used_utf8_bytes,
                "estimated_tokens": estimated_tokens,
                "estimator": "utf8_bytes_div_4",
                "estimator_version": 1,
                "exact": false,
                "full_task": "unavailable",
            }),
        );
        context_obj.insert("criterion".into(), criterion_payload);
        context_obj.insert(
            "temporal_summary".into(),
            json!(contradiction_report.temporal_summary),
        );
        context_obj.insert("fragments".into(), json!(fragments));
        insert_neighbors_and_rationale(
            &mut context_obj,
            neighbor_set,
            rationale_hints,
            rationale_meta,
        );
        insert_rejected_approaches_fields(&mut context_obj, &rejected_approaches);
        context_obj.insert("why".into(), Value::Object(why_obj));
        context_obj.insert("retention".into(), json!({ "retained": false }));
        let response = json!({ "context": Value::Object(context_obj) });
        // KTD5 / Rule #18 final release fence immediately before returning the completed envelope.
        if self.snapshot.load().generation != gen_before {
            return Err(AppError::SnapshotStale);
        }
        Ok(response)
    }

    fn hydrate_context_rejected_approaches(
        &self,
        snap: &VaultSnapshot,
        req: &crate::fpa::RejectedRecallQuery<'_>,
        budget: ContextBudgetTracker<'_>,
    ) -> Result<Vec<crate::RejectedApproachMatch>, AppError> {
        let raw_rejected = crate::fpa::collect_matching_rejected_approaches(snap, req);
        let mut out = Vec::new();
        for item in raw_rejected {
            let Ok(loc) = Locator::new(&item.repo, &item.path) else {
                continue;
            };
            let Some(file) = snap.files.get(&loc) else {
                continue;
            };
            let item_bytes = serde_json::to_vec(&item).map_or(0, |b| b.len());
            if budget.max_tokens.is_some_and(|cap| {
                budget
                    .used_utf8_bytes
                    .saturating_add(item_bytes)
                    .div_ceil(4)
                    > cap
            }) {
                *budget.any_note_truncated = true;
                break;
            }
            let (_, live_receipt) = self.store.read_exact(&loc).map_err(|e| match e {
                crate::StoreError::NotFound(_) => AppError::SnapshotStale,
                other => other.into(),
            })?;
            if live_receipt.sha256 != file.sha256 {
                return Err(AppError::SnapshotStale);
            }
            *budget.used_utf8_bytes = budget.used_utf8_bytes.saturating_add(item_bytes);
            *budget.used_chars = budget.used_chars.saturating_add(item_bytes);
            budget.rationale_etag_keys.push(format!(
                "rejected:{}:{}:{}:{}:{}",
                loc.repo.len(),
                loc.repo,
                loc.path.len(),
                loc.path,
                file.sha256.to_hex()
            ));
            out.push(item);
        }
        Ok(out)
    }

    fn project_rationale_hints(
        &self,
        snap: &VaultSnapshot,
        selected: &BTreeSet<Locator>,
        repo: Option<&str>,
        (not_yet_known_locs, gate): (&BTreeSet<Locator>, ContextFpaGate<'_>),
    ) -> Result<RationaleProjection, AppError> {
        if selected.is_empty() {
            return Ok(RationaleProjection {
                hints: Vec::new(),
                etag_keys: Vec::new(),
                decisions_assessment: Assessment::Unassessed,
                notes_total: 0,
                notes_truncated: false,
                decisions_total: 0,
                decisions_truncated: false,
            });
        }
        let mut hints: Vec<Value> = Vec::new();
        let mut etag_keys: Vec<String> = Vec::new();
        let (notes_total, notes_truncated) = self.collect_rationale_note_hints(
            snap,
            selected,
            repo,
            (not_yet_known_locs, gate, &mut hints, &mut etag_keys),
        )?;
        let (decisions_assessment, decisions_total, decisions_truncated) =
            self.collect_rationale_decision_hints(selected, repo, &mut hints, &mut etag_keys);

        Ok(RationaleProjection {
            hints,
            etag_keys,
            decisions_assessment,
            notes_total,
            notes_truncated,
            decisions_total,
            decisions_truncated,
        })
    }

    fn collect_rationale_note_hints(
        &self,
        snap: &VaultSnapshot,
        selected: &BTreeSet<Locator>,
        repo: Option<&str>,
        ctx: (
            &BTreeSet<Locator>,
            ContextFpaGate<'_>,
            &mut Vec<Value>,
            &mut Vec<String>,
        ),
    ) -> Result<(usize, bool), AppError> {
        let (not_yet_known_locs, gate, hints, etag_keys) = ctx;
        let candidates =
            collect_scoped_rationale_candidates(snap, selected, repo, not_yet_known_locs, gate);
        let notes_total = candidates.len();
        let mut notes_emitted = 0usize;

        for (neighbor, dtype_lower) in candidates.into_iter().take(4) {
            let Some(file) = snap.files.get(&neighbor) else {
                continue;
            };
            let (_, live_receipt) = self
                .store
                .read_exact(&file.locator)
                .map_err(|_| AppError::SnapshotStale)?;
            if live_receipt.sha256 != file.sha256 {
                return Err(AppError::SnapshotStale);
            }
            let (etag_key, hint) = build_rationale_note_entry(&neighbor, file, dtype_lower);
            etag_keys.push(etag_key);
            hints.push(hint);
            notes_emitted += 1;
        }
        let notes_truncated = notes_total > notes_emitted;
        if notes_truncated {
            etag_keys.push(format!("rationale_notes_total:{notes_total}"));
        }
        Ok((notes_total, notes_truncated))
    }

    fn collect_rationale_decision_hints(
        &self,
        selected: &BTreeSet<Locator>,
        repo: Option<&str>,
        hints: &mut Vec<Value>,
        etag_keys: &mut Vec<String>,
    ) -> (Assessment<usize>, usize, bool) {
        if repo.is_some() {
            return (Assessment::Unassessed, 0, false);
        }
        let all_decisions = match self.store.load_review_decisions() {
            Ok(d) if d.is_empty() => return (Assessment::AssessedEmpty, 0, false),
            Ok(d) => d,
            Err(err) => return unavailable_decision_assessment(&err, etag_keys),
        };
        let matching = matching_latest_decisions(all_decisions, selected);
        let decisions_total = matching.len();
        let mut added = 0usize;
        let mut omitted_more = false;
        for d in matching {
            if hints.len() >= 5 {
                omitted_more = true;
                break;
            }
            let (key, hint) = build_rationale_decision_entry(&d);
            etag_keys.push(key);
            hints.push(hint);
            added += 1;
        }
        let assessment = build_decision_assessment(added, decisions_total, omitted_more, etag_keys);
        (assessment, decisions_total, omitted_more)
    }

    fn select_context_v2(
        &self,
        snap: &VaultSnapshot,
        input: &ContextSelectionInput<'_>,
    ) -> ContextSelectionResult {
        let query = input.query;
        let repo = input.repo;
        let as_of_days = input.as_of_days;
        let not_yet_known_locs = input.not_yet_known_locs;
        let gate = input.gate;
        let max_notes = input.max_notes;
        let profile = input.profile;
        let use_cochange = input.use_cochange;

        let pool_limit = (max_notes.saturating_mul(4)).clamp(16, 48);
        let lex_fetch_limit = snap.files.len().max(1);
        let raw_lexical: Vec<SearchHit> = snap
            .search
            .query_with_options(query, false, None, repo, as_of_days, true, lex_fetch_limit)
            .into_iter()
            .filter(|h| !not_yet_known_locs.contains(&h.locator))
            .collect();
        let (fpa_lexical, lex_collapsed) = filter_fpa_search_hits(snap, raw_lexical, gate);
        let lexical_hits: Vec<SearchHit> = fpa_lexical.into_iter().take(pool_limit).collect();
        let (ratio12, low_confidence) = compute_confidence(&lexical_hits);

        let fb_snapshot = self.feedback.lock().ok().and_then(|fb| {
            if fb.is_empty() {
                None
            } else {
                Some(fb.clone())
            }
        });
        let feedback_rev = fb_snapshot
            .as_ref()
            .map_or(0, |fb| fb.stats().events_recorded);
        let force_injected: BTreeSet<Locator> = fb_snapshot
            .as_ref()
            .map(|fb| {
                fb.force_inject_candidates(query, repo, tb_search::MAX_FORCE_INJECT)
                    .into_iter()
                    .map(|(loc, _)| loc)
                    .filter(|loc| {
                        snap.files.contains_key(loc)
                            && !not_yet_known_locs.contains(loc)
                            && !is_context_fpa_excluded(snap, loc, gate)
                    })
                    .collect()
            })
            .unwrap_or_default();

        if lexical_hits.is_empty() && force_injected.is_empty() {
            return (
                Vec::new(),
                false,
                ratio12,
                true,
                PprTelemetry {
                    used: false,
                    tau_iqr: None,
                    iterations: 0,
                    bridges_added: 0,
                    cochange_edges_used: 0,
                },
                feedback_rev,
                lex_collapsed,
            );
        }

        let max_lex = lexical_hits
            .iter()
            .map(|h| if h.score.is_finite() { h.score } else { 0.0 })
            .fold(0.0f64, f64::max)
            .max(1e-9);
        let lexical_map: HashMap<Locator, &SearchHit> = lexical_hits
            .iter()
            .map(|h| (h.locator.clone(), h))
            .collect();
        let lexical_top_set: BTreeSet<Locator> = lexical_hits
            .iter()
            .take(max_notes)
            .map(|h| h.locator.clone())
            .collect();

        // Kernel-seeded provenance-weighted PPR strictly scoped to `repo` (Rule #18).
        let scored_seeds: Vec<(Locator, f64)> = lexical_hits
            .iter()
            .take(16)
            .filter(|h| {
                snap.graph.node_id(&h.locator).is_some()
                    && repo.is_none_or(|r| h.locator.repo == r)
                    && h.score.is_finite()
            })
            .map(|h| (h.locator.clone(), h.score))
            .collect();

        let mut ppr_scores: HashMap<Locator, f64> = HashMap::new();
        let mut ppr_used = false;
        let mut ppr_tau = None;
        let mut ppr_iters = 0usize;
        let mut cochange_edges_used = 0usize;

        if !scored_seeds.is_empty() && snap.graph.node_count() > 1 {
            let fpa_excluded_count = snap
                .files
                .keys()
                .filter(|loc| {
                    repo.is_none_or(|r| loc.repo == r) && is_context_fpa_excluded(snap, loc, gate)
                })
                .count();
            let ppr_cfg = PprConfig {
                damping: 0.85,
                tolerance: 1e-5,
                max_iterations: 40,
                deduplicate_origins: true,
                top_k: pool_limit
                    .saturating_add(not_yet_known_locs.len())
                    .saturating_add(fpa_excluded_count),
            };
            let cochange_arc = if use_cochange {
                Some(self.cochange_edges_cached(snap, repo))
            } else {
                None
            };
            let cochange_filtered: Option<Vec<CochangeEdge>> = match cochange_arc.as_deref() {
                Some(edges) if !not_yet_known_locs.is_empty() || fpa_excluded_count > 0 => Some(
                    edges
                        .iter()
                        .filter(|e| {
                            !not_yet_known_locs.contains(&e.a)
                                && !not_yet_known_locs.contains(&e.b)
                                && !is_context_fpa_excluded(snap, &e.a, gate)
                                && !is_context_fpa_excluded(snap, &e.b, gate)
                        })
                        .cloned()
                        .collect(),
                ),
                _ => None,
            };
            let (cochange_slice, cochange_scale) =
                match (&cochange_filtered, cochange_arc.as_deref()) {
                    (Some(filtered), _) => (
                        filtered.as_slice(),
                        CochangeConfig::default().provenance_scale,
                    ),
                    (None, Some(edges)) => (edges, CochangeConfig::default().provenance_scale),
                    (None, None) => (&[][..], 0.0),
                };
            if use_cochange {
                cochange_edges_used = cochange_slice
                    .iter()
                    .filter(|e| {
                        repo.is_none_or(|r| e.a.repo == r && e.b.repo == r)
                            && snap.graph.node_id(&e.a).is_some()
                            && snap.graph.node_id(&e.b).is_some()
                    })
                    .count();
            }
            // Wave 14B: Merkle-keyed PPR Walk Cache with LazyCull across unrelated Generations.
            let merkle_key = tb_cognition::compute_ppr_merkle_key(
                &snap.graph,
                &scored_seeds,
                cochange_slice,
                cochange_scale,
                repo,
                &ppr_cfg,
            );
            let cached = self
                .ppr_cache
                .lock()
                .ok()
                .and_then(|mut c| c.get(&merkle_key, snap.generation));
            let (report, tau) = match cached {
                Some(hit) => hit,
                None => {
                    let computed = run_kernel_seeded_ppr_with_cochange(
                        &snap.graph,
                        &scored_seeds,
                        cochange_slice,
                        cochange_scale,
                        repo,
                        &ppr_cfg,
                    );
                    // B6 / Rule #9: acquire mutex FIRST and verify Generation INSIDE the lock.
                    if let Ok(mut c) = self.ppr_cache.lock()
                        && self.snapshot.load().generation == snap.generation
                    {
                        c.insert(merkle_key, computed.0.clone(), computed.1, snap.generation);
                    }
                    computed
                }
            };
            if matches!(
                report.stop_reason,
                SolverStopReason::Converged | SolverStopReason::IterationCapReached
            ) {
                ppr_used = true;
                ppr_tau = Some(tau);
                ppr_iters = report.iterations_run;
                // B2: compute `max_ppr` strictly over repo-allowed, non-`NotYetKnown` entries
                // so high-scoring future nodes cannot shrink or evict valid known bridges.
                let allowed_ranked: Vec<(Locator, f64)> = report
                    .ranked
                    .into_iter()
                    .filter(|r| {
                        repo.is_none_or(|allowed| r.locator.repo == allowed)
                            && !not_yet_known_locs.contains(&r.locator)
                            && !is_context_fpa_excluded(snap, &r.locator, gate)
                            && r.score.is_finite()
                    })
                    .take(pool_limit)
                    .map(|r| (r.locator, r.score))
                    .collect();
                let max_ppr = allowed_ranked
                    .iter()
                    .map(|(_, s)| *s)
                    .fold(0.0f64, f64::max)
                    .max(1e-12);
                for (locator, score) in allowed_ranked {
                    if score > 1e-6 {
                        ppr_scores.insert(locator, (score / max_ppr).clamp(0.0, 1.0));
                    }
                }
            }
        }

        // Union lexical pool + PPR pool + scoped feedback force-inject (cap <= 3, repo-scoped).
        let mut union_locs: BTreeSet<Locator> = BTreeSet::new();
        for h in &lexical_hits {
            union_locs.insert(h.locator.clone());
        }
        for loc in ppr_scores.keys() {
            if snap.files.contains_key(loc) && !is_context_fpa_excluded(snap, loc, gate) {
                union_locs.insert(loc.clone());
            }
        }
        for loc in &force_injected {
            union_locs.insert(loc.clone());
        }

        let communities = self.community_map_cached(snap, repo);
        let mut slot_candidates: Vec<OrthogonalSlotCandidate> =
            Vec::with_capacity(union_locs.len());
        let mut combined_map: HashMap<Locator, f64> = HashMap::with_capacity(union_locs.len());

        for loc in &union_locs {
            let Some(file) = snap.files.get(loc) else {
                continue;
            };
            let norm_lex = lexical_map
                .get(loc)
                .map_or(0.0, |h| (h.score.max(0.0) / max_lex).clamp(0.0, 1.0));
            let norm_ppr = ppr_scores.get(loc).copied().unwrap_or(0.0);
            let fb_boost = fb_snapshot
                .as_ref()
                .map_or(0.0, |fb| fb.boost_for(query, loc));
            let combined =
                profile.bm25_mult * norm_lex + 0.65 * profile.ppr_mult * norm_ppr + fb_boost;
            combined_map.insert(loc.clone(), combined);
            let cid = communities.get(loc).copied().unwrap_or(0);
            slot_candidates.push(OrthogonalSlotCandidate {
                locator: loc.clone(),
                relevance_score: combined,
                community_id: cid,
                terms: extract_slot_terms(file),
            });
        }

        let (slot_candidates, slot_collapsed) = if gate.fpa.include_historical {
            (slot_candidates, 0usize)
        } else {
            crate::collapse_family_hits(
                slot_candidates,
                |c| &c.locator,
                |c| c.relevance_score,
                |loc| snap.recall_meta_for(loc),
            )
        };
        let total_collapsed = lex_collapsed + slot_collapsed;
        let total_candidates = slot_candidates.len();
        let diversity_lambda = match profile.class {
            QueryClass::Concept => 0.55,
            QueryClass::KeywordSoup => 0.45,
            QueryClass::Symbol => 0.30,
            QueryClass::Locator => 0.20,
        };
        let chosen = select_orthogonal_slots(&slot_candidates, max_notes, diversity_lambda);

        let mut bridges_added = 0usize;
        let selected: Vec<SelectedCandidate> = chosen
            .into_iter()
            .map(|slot| {
                let lex = lexical_map.get(&slot.locator).copied();
                let is_feedback_only = lex.is_none()
                    && !ppr_scores.contains_key(&slot.locator)
                    && force_injected.contains(&slot.locator);
                let is_bridge = !lexical_top_set.contains(&slot.locator)
                    && ppr_scores.contains_key(&slot.locator);
                if is_bridge {
                    bridges_added += 1;
                }
                let role = if is_bridge { "graph_bridge" } else { "primary" };
                let origin = if is_feedback_only {
                    "feedback"
                } else if lex.is_some() && !is_bridge {
                    "lexical"
                } else {
                    "ppr_bridge"
                };
                SelectedCandidate {
                    score: lex.map_or_else(
                        || combined_map.get(&slot.locator).copied().unwrap_or(0.0),
                        |h| h.score,
                    ),
                    weak: lex.is_some_and(|h| h.weak),
                    locator: slot.locator,
                    role,
                    origin,
                    community_id: Some(slot.community_id),
                    marginal_gain: Some(slot.marginal_gain),
                }
            })
            .collect();

        let truncated_by_limit = total_candidates > max_notes;
        (
            selected,
            truncated_by_limit,
            ratio12,
            low_confidence,
            PprTelemetry {
                used: ppr_used,
                tau_iqr: ppr_tau,
                iterations: ppr_iters,
                bridges_added,
                cochange_edges_used,
            },
            feedback_rev,
            total_collapsed,
        )
    }
}

fn select_context_baseline(
    snap: &VaultSnapshot,
    input: &ContextSelectionInput<'_>,
) -> ContextSelectionResult {
    let fetch_limit = snap.files.len().max(1);
    let raw_hits: Vec<SearchHit> = snap
        .search
        .query_with_options(
            input.query,
            false,
            None,
            input.repo,
            input.as_of_days,
            true,
            fetch_limit,
        )
        .into_iter()
        .filter(|h| !input.not_yet_known_locs.contains(&h.locator))
        .collect();
    let (all_hits, collapsed) = filter_fpa_search_hits(snap, raw_hits, input.gate);
    let trunc = all_hits.len() > input.max_notes;
    let (r12, low_conf) = compute_confidence(&all_hits);
    let picks: Vec<SelectedCandidate> = all_hits
        .into_iter()
        .take(input.max_notes)
        .map(|h| SelectedCandidate {
            locator: h.locator,
            score: h.score,
            weak: h.weak,
            role: "primary",
            origin: "lexical",
            community_id: None,
            marginal_gain: None,
        })
        .collect();
    (
        picks,
        trunc,
        r12,
        low_conf,
        PprTelemetry {
            used: false,
            tau_iqr: None,
            iterations: 0,
            bridges_added: 0,
            cochange_edges_used: 0,
        },
        0u64,
        collapsed,
    )
}

fn is_context_fpa_excluded(snap: &VaultSnapshot, loc: &Locator, gate: ContextFpaGate<'_>) -> bool {
    crate::fpa::is_note_fpa_excluded(snap, loc, gate.fpa, gate.active_as_of_locs)
}

fn filter_fpa_search_hits(
    snap: &VaultSnapshot,
    hits: Vec<SearchHit>,
    gate: ContextFpaGate<'_>,
) -> (Vec<SearchHit>, usize) {
    let admitted: Vec<SearchHit> = hits
        .into_iter()
        .filter(|h| !is_context_fpa_excluded(snap, &h.locator, gate))
        .collect();
    if gate.fpa.include_historical {
        return (admitted, 0);
    }
    crate::collapse_family_hits(
        admitted,
        |h| &h.locator,
        |h| h.score,
        |loc| snap.recall_meta_for(loc),
    )
}

pub(crate) fn excerpt_terms_for_query(query: &str, class: QueryClass) -> Vec<String> {
    if class == QueryClass::KeywordSoup {
        let mut terms = Vec::new();
        for branch in split_keyword_soup(query).into_iter().take(16) {
            for t in distinct_terms(&branch) {
                if !terms.contains(&t) {
                    terms.push(t);
                }
            }
        }
        if !terms.is_empty() {
            return terms;
        }
    }
    distinct_terms(query)
}

fn compute_confidence(hits: &[SearchHit]) -> (Option<f64>, bool) {
    if hits.is_empty() {
        return (None, true);
    }
    if hits.len() == 1 {
        return (None, hits[0].weak);
    }
    let s1 = hits[0].score;
    let s2 = hits[1].score;
    if s1.is_finite() && s2.is_finite() && s2 > 1e-12 {
        let ratio = s1 / s2;
        (Some(ratio), ratio < 1.25)
    } else {
        (None, false)
    }
}

fn extract_slot_terms(file: &IndexedFile) -> BTreeSet<String> {
    let mut terms = BTreeSet::new();
    let mut push_from = |text: &str| {
        for tok in tokenize(text) {
            if tok.term.chars().count() >= 3 {
                terms.insert(tok.term);
                if terms.len() >= 64 {
                    break;
                }
            }
        }
    };
    push_from(file_stem(&file.locator.path));
    if let Some(ref desc) = file.description {
        push_from(desc);
    }
    let prefix: String = file.body().chars().take(256).collect();
    push_from(&prefix);
    terms
}

fn pack_fragment_graded(
    file: &IndexedFile,
    terms: &[String],
    slot_idx: usize,
    max_chars: usize,
    l0_cap: usize,
    remaining_chars: usize,
) -> (&'static str, String, bool) {
    let body = file.body();
    let body_chars = body.chars().count();

    // Tier L0: primary focus slots (slots 0..2) get full body up to cap (re-clamped so
    // whitespace-free punctuation text can never overshoot `remaining_chars`).
    if slot_idx < 2 && remaining_chars >= 200 {
        let cap = l0_cap.min(remaining_chars);
        if body_chars <= cap {
            return ("L0", body.to_owned(), false);
        }
        let mut ex = excerpt(body, terms, cap);
        if ex.chars().count() > cap {
            ex = ex.chars().take(cap).collect();
        }
        return ("L0", ex, true);
    }

    // Tier L1: supporting / bridge slots (slots 2..5) get headings outline + focused excerpt.
    if slot_idx < 5 && remaining_chars >= 120 {
        let cap = (max_chars / 2).min(480).min(remaining_chars);
        let headings: Vec<String> = file
            .doc
            .anchors
            .iter()
            .filter_map(|a| match a {
                Anchor::Heading { level, text, .. } => {
                    let hashes = "#".repeat((*level).clamp(1, 4) as usize);
                    Some(format!("{hashes} {}", text.trim()))
                }
                Anchor::Block { .. } => None,
            })
            .take(5)
            .collect();
        let header_line = if headings.is_empty() {
            String::new()
        } else {
            format!("Headings: {}\n", headings.join(" | "))
        };
        let header_chars = header_line.chars().count();
        let excerpt_budget = cap.saturating_sub(header_chars).max(60);
        let (snip, mut was_trunc) = if body_chars <= excerpt_budget {
            (body.to_owned(), false)
        } else {
            (excerpt(body, terms, excerpt_budget), true)
        };
        let mut combined = format!("{header_line}{snip}");
        if combined.chars().count() > cap {
            combined = combined.chars().take(cap).collect();
            was_trunc = true;
        }
        return ("L1", combined, was_trunc);
    }

    // Tier L2: peripheral slots get compact metadata + structural counts (body omitted).
    let cap = 180usize.min(remaining_chars.max(48));
    let dtype = file.declared_type.as_deref().unwrap_or("note");
    let desc = file
        .description
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| file_stem(&file.locator.path));
    let heading_count = file
        .doc
        .anchors
        .iter()
        .filter(|a| matches!(a, Anchor::Heading { .. }))
        .count();
    let link_count = file.doc.wikilinks.len();
    let raw = format!("[{dtype}] {desc} (headings={heading_count}, links={link_count})");
    let packed: String = raw.chars().take(cap).collect();
    let was_trunc = !body.trim().is_empty() || raw.chars().count() > cap;
    ("L2", packed, was_trunc)
}

fn compute_context_etag(input: &ContextEtagInput<'_>) -> String {
    let mut buf = Vec::with_capacity(512);
    let push_lp = |out: &mut Vec<u8>, s: &str| {
        let bytes = s.as_bytes();
        out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        out.extend_from_slice(bytes);
    };
    let push_opt = |out: &mut Vec<u8>, opt: Option<&str>| match opt {
        Some(v) => {
            out.push(1);
            push_lp(out, v);
        }
        None => out.push(0),
    };
    buf.extend_from_slice(&input.generation.0.to_le_bytes());
    buf.extend_from_slice(&input.feedback_rev.to_le_bytes());
    push_lp(&mut buf, input.query);
    push_opt(&mut buf, input.repo);
    push_lp(&mut buf, input.strategy.as_str());
    buf.push(u8::from(input.fpa.include_historical));
    buf.push(u8::from(input.fpa.exclude_proposed));
    buf.extend_from_slice(&(input.max_notes as u64).to_le_bytes());
    buf.extend_from_slice(&(input.max_chars as u64).to_le_bytes());
    match input.max_tokens {
        Some(mt) => {
            buf.push(1);
            buf.extend_from_slice(&(mt as u64).to_le_bytes());
        }
        None => buf.push(0),
    }
    push_opt(&mut buf, input.criterion_sha256);
    push_opt(&mut buf, input.as_of);
    buf.extend_from_slice(&(input.frags.len() as u64).to_le_bytes());
    for (r, p, sha, tier, role) in input.frags {
        push_lp(&mut buf, r);
        push_lp(&mut buf, p);
        push_lp(&mut buf, sha);
        push_lp(&mut buf, tier);
        push_lp(&mut buf, role);
    }
    for list in [input.conflicts, input.supersessions, input.rationale_keys] {
        buf.extend_from_slice(&(list.len() as u64).to_le_bytes());
        for s in list {
            push_lp(&mut buf, s);
        }
    }
    let hex = RevisionDigest::of_bytes(&buf).to_hex();
    format!("\"g{}-{}\"", input.generation.0, &hex[..16])
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Mutex;

    use tb_contracts::{CasVerified, EvidenceReceipt, WriteGuardHash, WriteIntent};
    use tb_graph::TypedLinkGraph;
    use tb_schema::SchemaRegistry;
    use tb_search::SearchIndex;
    use tb_syntax::parse_document;

    use super::*;
    use crate::{MemberMeta, StoreError};

    pub(crate) struct MemStore {
        files: Mutex<BTreeMap<Locator, Vec<u8>>>,
        decisions: Mutex<Result<Vec<crate::ReviewDecision>, String>>,
        commits: Mutex<Vec<Vec<Locator>>>,
        read_calls: Mutex<usize>,
    }

    impl MemStore {
        pub(crate) fn new(entries: Vec<(Locator, String)>) -> Self {
            let map = entries
                .into_iter()
                .map(|(l, s)| (l, s.into_bytes()))
                .collect();
            Self {
                files: Mutex::new(map),
                decisions: Mutex::new(Ok(Vec::new())),
                commits: Mutex::new(Vec::new()),
                read_calls: Mutex::new(0),
            }
        }

        pub(crate) fn build_snapshot(&self, generation: Generation) -> VaultSnapshot {
            let guard = self.files.lock().unwrap();
            let mut members = BTreeMap::new();
            let mut files = BTreeMap::new();
            let mut path_index = BTreeMap::new();
            let mut stem_index: BTreeMap<(String, String), Vec<Locator>> = BTreeMap::new();
            let mut recall_index = BTreeMap::new();
            let mut nodes = Vec::new();
            for (loc, bytes) in guard.iter() {
                members
                    .entry(loc.repo.clone())
                    .or_insert_with(|| MemberMeta {
                        repo: loc.repo.clone(),
                        root: format!("/mem/{}", loc.repo),
                        role: "primary".to_owned(),
                        deps: Vec::new(),
                    });
                let raw_text = String::from_utf8(bytes.clone()).unwrap().into_boxed_str();
                let doc = parse_document(bytes).unwrap();
                let sha256 = RevisionDigest::of_bytes(bytes);
                let short_hash = WriteGuardHash::of_bytes(bytes).to_hex();
                let description = doc.description.clone();
                let declared_type = doc.declared_type.clone();
                recall_index.insert(loc.clone(), crate::extract_note_recall_meta(&doc));
                path_index.insert((loc.repo.clone(), loc.path.clone()), loc.clone());
                if let Some(no_ext) = loc.path.strip_suffix(".md") {
                    path_index.insert((loc.repo.clone(), no_ext.to_owned()), loc.clone());
                }
                stem_index
                    .entry((loc.repo.clone(), file_stem(&loc.path).to_ascii_lowercase()))
                    .or_default()
                    .push(loc.clone());
                nodes.push(loc.clone());
                files.insert(
                    loc.clone(),
                    Arc::new(IndexedFile {
                        locator: loc.clone(),
                        sha256,
                        short_hash,
                        size_bytes: bytes.len(),
                        raw_text,
                        doc,
                        description,
                        declared_type,
                    }),
                );
            }
            let mut edges = Vec::new();
            for (loc, file) in &files {
                for w in &file.doc.wikilinks {
                    let target_repo = w.repo.as_deref().unwrap_or(&loc.repo).to_owned();
                    let target_stem = file_stem(&w.target).to_ascii_lowercase();
                    if let Some(cands) = stem_index.get(&(target_repo, target_stem))
                        && let Some(target) = cands.first()
                    {
                        edges.push((loc.clone(), target.clone(), w.kind));
                    }
                }
            }
            let graph = TypedLinkGraph::build(nodes, &edges);
            let search = SearchIndex::build(
                files
                    .iter()
                    .map(|(l, f)| (l.clone(), f.body(), f.description.as_deref().unwrap_or(""))),
            );
            VaultSnapshot {
                generation,
                members: Arc::new(members),
                files,
                registry: Arc::new(SchemaRegistry::default()),
                graph: Arc::new(graph),
                search: Arc::new(search),
                diagnostics: Arc::new(Vec::new()),
                path_index,
                stem_index,
                indexed_symlinks: BTreeSet::new(),
                member_paths: Arc::new(BTreeMap::new()),
                recall_index: Arc::new(recall_index),
            }
        }
    }

    impl WorkspaceStore for MemStore {
        fn read_exact(&self, locator: &Locator) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
            *self.read_calls.lock().unwrap() += 1;
            let guard = self.files.lock().unwrap();
            let bytes = guard
                .get(locator)
                .ok_or_else(|| StoreError::NotFound(locator.path.clone()))?
                .clone();
            let sha256 = RevisionDigest::of_bytes(&bytes);
            let receipt = EvidenceReceipt {
                locator: locator.clone(),
                sha256,
                write_guard: WriteGuardHash::of_bytes(&bytes),
                total_bytes: bytes.len(),
                byte_start: 0,
                byte_end: bytes.len(),
                truncated: false,
                generation: Generation(1),
            };
            Ok((bytes, receipt))
        }

        fn commit_verified(&self, _intent: WriteIntent<CasVerified>) -> Result<String, StoreError> {
            Err(StoreError::Unsupported("mem".into()))
        }

        fn reload_snapshot(
            &self,
            next_generation: Generation,
        ) -> Result<Option<VaultSnapshot>, StoreError> {
            Ok(Some(self.build_snapshot(next_generation)))
        }

        fn load_review_decisions(&self) -> Result<Vec<crate::ReviewDecision>, StoreError> {
            match self.decisions.lock().unwrap().as_ref() {
                Ok(v) => Ok(v.clone()),
                Err(msg) => Err(StoreError::Io(msg.clone())),
            }
        }

        fn record_review_decision(
            &self,
            decision: crate::ReviewDecision,
        ) -> Result<crate::ReviewDecision, StoreError> {
            let mut guard = self.decisions.lock().unwrap();
            match guard.as_mut() {
                Ok(v) => {
                    v.push(decision.clone());
                    Ok(decision)
                }
                Err(msg) => Err(StoreError::Io(msg.clone())),
            }
        }

        fn load_cochange_commits(
            &self,
            _repo: Option<&str>,
            _max_commits: usize,
        ) -> Result<Vec<Vec<Locator>>, StoreError> {
            Ok(self.commits.lock().unwrap().clone())
        }
    }

    #[test]
    fn context_v2_discovers_multihop_ppr_bridge_packs_graded_tiers_and_handles_etag_delta() {
        let loc_a = Locator::new("vault", "entity-alpha.md").unwrap();
        let loc_b = Locator::new("vault", "entity-beta.md").unwrap();
        let loc_bridge = Locator::new("vault", "bridge-synthesis.md").unwrap();
        let loc_extra1 = Locator::new("vault", "notes/extra-1.md").unwrap();
        let loc_extra2 = Locator::new("vault", "notes/extra-2.md").unwrap();
        let loc_extra3 = Locator::new("vault", "notes/extra-3.md").unwrap();
        let loc_revoked = Locator::new("revoked", "secret-bridge.md").unwrap();

        let entries = vec![
            (
                loc_a.clone(),
                "---\ntype: concept\ndescription: \"Alpha protocol specification\"\n---\n# Alpha\nAlpha consensus connects to [[bridge-synthesis:grounds]] and [[secret-bridge::revoked]].\n".to_owned(),
            ),
            (
                loc_b,
                "---\ntype: concept\ndescription: \"Beta consensus specification\"\n---\n# Beta\nBeta quorum connects to [[bridge-synthesis:grounds]].\n".to_owned(),
            ),
            (
                loc_bridge,
                "---\ntype: pattern\ndescription: \"Unified cross-protocol bridge\"\n---\n# Unified Bridge\n## Architecture\nReconciles two distributed subsystems with deterministic ordering.\n".to_owned(),
            ),
            (
                loc_extra1,
                "---\ntype: note\ndescription: \"Supplementary alpha consensus notes\"\n---\n# Extra 1\n## Details\nAlpha consensus protocol discussion with operational notes.\n".to_owned(),
            ),
            (
                loc_extra2,
                "---\ntype: note\ndescription: \"Supplementary beta consensus notes\"\n---\n# Extra 2\n## Details\nBeta consensus protocol discussion with operational notes.\n".to_owned(),
            ),
            (
                loc_extra3,
                "---\ntype: note\ndescription: \"Peripheral archive\"\n---\n# Extra 3\nAlpha beta consensus historical log archive.\n".to_owned(),
            ),
            (
                loc_revoked,
                "---\ntype: secret\ndescription: \"Confidential revoked bridge\"\n---\n# Secret\nAlpha beta secret bridge.\n".to_owned(),
            ),
        ];

        let store = MemStore::new(entries);
        let snap = store.build_snapshot(Generation(1));
        let app = App::new(store, snap);

        // 1. Baseline misses `bridge-synthesis.md` (no lexical overlap with "alpha beta consensus").
        let base = app
            .context_with_options(ContextOptions {
                query: "how do alpha and beta consensus reconcile",
                repo: Some("vault"),
                max_notes: 6,
                max_chars_per_note: 1200,
                max_tokens: None,
                if_none_match: None,
                strategy: ContextStrategy::Baseline,
                criterion: None,
                as_of: None,
            })
            .unwrap();
        let base_paths: Vec<&str> = base["context"]["fragments"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|f| f["path"].as_str())
            .collect();
        assert!(
            !base_paths.contains(&"bridge-synthesis.md"),
            "baseline lexical search should not find zero-overlap bridge"
        );

        // 2. Context v2 discovers `bridge-synthesis.md` via kernel-seeded PPR, stays strictly in
        // `vault` (never leaking `revoked/secret-bridge.md`), and packs L0/L1/L2 tiers!
        let v2 = app
            .context_with_options(ContextOptions {
                query: "how do alpha and beta consensus reconcile",
                repo: Some("vault"),
                max_notes: 6,
                max_chars_per_note: 1200,
                max_tokens: Some(400),
                if_none_match: None,
                strategy: ContextStrategy::V2,
                criterion: None,
                as_of: None,
            })
            .unwrap();
        let frags = v2["context"]["fragments"].as_array().unwrap();
        assert!(
            frags.iter().all(|f| f["repo"].as_str() == Some("vault")),
            "Rule #18 violation: cross-repo note leaked into scoped tb_context v2"
        );
        assert!(
            frags
                .iter()
                .any(|f| f["path"].as_str() == Some("bridge-synthesis.md")
                    && f["role"].as_str() == Some("graph_bridge")),
            "tb_context v2 must surface structural PPR bridge: {frags:?}"
        );
        assert_eq!(frags[0]["fidelity_tier"].as_str(), Some("L0"));
        assert!(
            frags
                .iter()
                .any(|f| f["fidelity_tier"].as_str() == Some("L1")),
            "supporting slots should use L1 headings+excerpt fidelity"
        );
        assert!(
            frags
                .iter()
                .any(|f| f["fidelity_tier"].as_str() == Some("L2")),
            "peripheral slots should use L2 compact metadata fidelity"
        );

        // 3. ETag delta: unchanged call returns compact `not_modified: true`.
        let etag = v2["context"]["etag"].as_str().unwrap().to_owned();
        let delta = app
            .context_with_options(ContextOptions {
                query: "how do alpha and beta consensus reconcile",
                repo: Some("vault"),
                max_notes: 6,
                max_chars_per_note: 1200,
                max_tokens: Some(400),
                if_none_match: Some(&etag),
                strategy: ContextStrategy::V2,
                criterion: None,
                as_of: None,
            })
            .unwrap();
        assert_eq!(delta["context"]["not_modified"], json!(true));
        assert_eq!(delta["context"]["fragments"].as_array().unwrap().len(), 0);
        assert!(delta["context"]["budget"]["saved_tokens"].as_u64().unwrap() > 0);

        // 4. External disk mutation invalidates ETag via live-disk SHA-256 verification (Rule #2).
        app.store.files.lock().unwrap().insert(
            loc_a,
            b"---\ntype: concept\ndescription: \"Alpha updated\"\n---\n# Alpha\nUpdated alpha consensus connects to [[bridge-synthesis:grounds]].\n".to_vec(),
        );
        let refreshed = app
            .context_with_options(ContextOptions {
                query: "how do alpha and beta consensus reconcile",
                repo: Some("vault"),
                max_notes: 6,
                max_chars_per_note: 1200,
                max_tokens: Some(400),
                if_none_match: Some(&etag),
                strategy: ContextStrategy::V2,
                criterion: None,
                as_of: None,
            })
            .unwrap();
        assert_eq!(refreshed["context"]["not_modified"], json!(false));
        assert_ne!(refreshed["context"]["etag"].as_str(), Some(etag.as_str()));

        // 5. Invalid strategy fails closed.
        assert!(ContextStrategy::parse("bogus").is_err());

        // 6. Regression (Blocking #2): scoped community map never traverses revoked repo edges.
        let iso_a = Locator::new("allowed", "a.md").unwrap();
        let iso_b = Locator::new("allowed", "b.md").unwrap();
        let iso_rev = Locator::new("revoked", "bridge.md").unwrap();
        let iso_store = MemStore::new(vec![
            (
                iso_a.clone(),
                "---\ntype: note\ndescription: \"A\"\n---\nAlpha links [[bridge::revoked]].\n"
                    .to_owned(),
            ),
            (
                iso_b.clone(),
                "---\ntype: note\ndescription: \"B\"\n---\nBeta links [[bridge::revoked]].\n"
                    .to_owned(),
            ),
            (
                iso_rev.clone(),
                "---\ntype: secret\ndescription: \"Revoked\"\n---\nBridge.\n".to_owned(),
            ),
        ]);
        let iso_snap = iso_store.build_snapshot(Generation(1));
        let scoped_comms =
            tb_cognition::fast_community_map_scoped(&iso_snap.graph, Some("allowed"));
        assert!(!scoped_comms.contains_key(&iso_rev));
        assert_ne!(
            scoped_comms.get(&iso_a),
            scoped_comms.get(&iso_b),
            "disconnected allowed nodes must not share a community through a revoked bridge"
        );

        // 7. Regression (Blocking #3): companion claim pole evicts peripheral PPR bridge under max_notes.
        let c_pos = Locator::new("vault", "claim-pos.md").unwrap();
        let c_neg = Locator::new("vault", "claim-neg.md").unwrap();
        let c_br1 = Locator::new("vault", "bridge-1.md").unwrap();
        let claim_store = MemStore::new(vec![
            (
                c_pos.clone(),
                "---\ntype: claim\nclaim_key: tls-strict\npolarity: assert\nconflicts_with: \"[[claim-neg]]\"\ndescription: \"Strict TLS required\"\n---\nStrict TLS policy links [[bridge-1:grounds]].\n".to_owned(),
            ),
            (
                c_neg,
                "---\ntype: claim\nclaim_key: tls-strict\npolarity: negate\ndescription: \"Exception for loopback\"\n---\nLoopback exception overrides strict TLS.\n".to_owned(),
            ),
            (
                c_br1.clone(),
                "---\ntype: note\ndescription: \"Peripheral bridge\"\n---\nGeneral networking overview.\n".to_owned(),
            ),
        ]);
        let claim_snap = claim_store.build_snapshot(Generation(1));
        let claim_app = App::new(claim_store, claim_snap);
        let claim_ctx = claim_app
            .context_with_options(ContextOptions {
                query: "strict tls policy",
                repo: Some("vault"),
                max_notes: 2,
                max_chars_per_note: 1200,
                max_tokens: Some(400),
                if_none_match: None,
                strategy: ContextStrategy::V2,
                criterion: None,
                as_of: None,
            })
            .unwrap();
        let c_frags = claim_ctx["context"]["fragments"].as_array().unwrap();
        assert!(
            c_frags
                .iter()
                .any(|f| f["path"].as_str() == Some("claim-neg.md")),
            "decisive contradicting claim pole must evict peripheral PPR bridge under max_notes=2: {c_frags:?}"
        );

        // 8. Scoped feedback rescues zero-lexical-hit queries via force_inject (origin="feedback")
        //    AND advances `tb_context` ETag so `if_none_match` never serves stale rankings (B6).
        let before_fb = claim_app
            .context_with_options(ContextOptions {
                query: "completely unrelated zephyr query",
                repo: Some("vault"),
                max_notes: 3,
                max_chars_per_note: 1200,
                max_tokens: None,
                if_none_match: None,
                strategy: ContextStrategy::V2,
                criterion: None,
                as_of: None,
            })
            .unwrap();
        assert_eq!(
            before_fb["context"]["fragments"].as_array().unwrap().len(),
            0
        );
        let etag_before_fb = before_fb["context"]["etag"].as_str().unwrap().to_owned();

        let fb_res = claim_app
            .record_feedback(
                "completely unrelated zephyr query",
                &c_br1,
                std::slice::from_ref(&c_pos),
            )
            .unwrap();
        assert_eq!(fb_res["record_feedback"]["recorded"], json!(true));
        assert_eq!(
            fb_res["record_feedback"]["stats"]["events_recorded"],
            json!(1)
        );

        let after_fb = claim_app
            .context_with_options(ContextOptions {
                query: "completely unrelated zephyr query",
                repo: Some("vault"),
                max_notes: 3,
                max_chars_per_note: 1200,
                max_tokens: None,
                if_none_match: Some(&etag_before_fb),
                strategy: ContextStrategy::V2,
                criterion: None,
                as_of: None,
            })
            .unwrap();
        assert_eq!(after_fb["context"]["not_modified"], json!(false));
        assert_ne!(
            after_fb["context"]["etag"].as_str(),
            Some(etag_before_fb.as_str())
        );
        let fb_frags = after_fb["context"]["fragments"].as_array().unwrap();
        assert_eq!(fb_frags.len(), 1);
        assert_eq!(fb_frags[0]["path"].as_str(), Some("bridge-1.md"));
        assert_eq!(fb_frags[0]["origin"].as_str(), Some("feedback"));

        // 9. Caller-supplied typed criterion (U4/R7/R26): full bundle certifies sufficient,
        //    no criterion stays honest `unknown`/`satisfied: false`, criterion change busts ETag,
        //    and invalid criterion fails closed before reading disk.
        assert_eq!(
            claim_ctx["context"]["criterion"]["method"].as_str(),
            Some("none")
        );
        assert_eq!(
            claim_ctx["context"]["criterion"]["sufficiency"].as_str(),
            Some("unknown")
        );
        assert_eq!(claim_ctx["context"]["criterion"]["satisfied"], json!(false));
        assert_eq!(
            claim_ctx["context"]["budget"]["estimator"].as_str(),
            Some("utf8_bytes_div_4")
        );
        assert_eq!(claim_ctx["context"]["budget"]["exact"], json!(false));

        let spec = CriterionSpec {
            id: "tls-check".into(),
            revision: "r1".into(),
            alternatives: vec![tb_cognition::CriterionAlternative {
                id: "rule-plus-exception".into(),
                atoms: vec![
                    tb_cognition::CriterionAtom {
                        id: "rule".into(),
                        text: "Strict TLS policy".into(),
                        effect: tb_cognition::AtomEffect::Require,
                        quantity: None,
                    },
                    tb_cognition::CriterionAtom {
                        id: "exc".into(),
                        text: "Loopback exception".into(),
                        effect: tb_cognition::AtomEffect::Require,
                        quantity: None,
                    },
                ],
            }],
        };
        let with_crit = claim_app
            .context_with_options(ContextOptions {
                query: "strict tls policy",
                repo: Some("vault"),
                max_notes: 5,
                max_chars_per_note: 1200,
                max_tokens: None,
                if_none_match: None,
                strategy: ContextStrategy::V2,
                criterion: Some(&spec),
                as_of: None,
            })
            .unwrap();
        assert_eq!(
            with_crit["context"]["criterion"]["sufficiency"].as_str(),
            Some("sufficient")
        );
        assert_eq!(with_crit["context"]["criterion"]["satisfied"], json!(true));
        assert_ne!(
            with_crit["context"]["etag"], claim_ctx["context"]["etag"],
            "changing criterion must change ETag"
        );

        let bad_spec = CriterionSpec {
            id: String::new(),
            revision: "r1".into(),
            alternatives: vec![],
        };
        assert!(
            claim_app
                .context_with_options(ContextOptions {
                    query: "strict tls policy",
                    repo: Some("vault"),
                    max_notes: 5,
                    max_chars_per_note: 1200,
                    max_tokens: None,
                    if_none_match: None,
                    strategy: ContextStrategy::V2,
                    criterion: Some(&bad_spec),
                    as_of: None,
                })
                .is_err()
        );
    }

    #[test]
    fn t1_context_as_of_isolates_not_yet_known_companions_canonicalizes_etag_and_fails_closed() {
        let loc_v1 = Locator::new("vault", "policy-v1.md").unwrap();
        let loc_v2 = Locator::new("vault", "policy-v2.md").unwrap();
        let loc_secret = Locator::new("secret", "policy-secret.md").unwrap();

        let store = MemStore::new(vec![
            (
                loc_v1,
                "---\ntype: claim\nclaim_key: auth-timeout\npolarity: assert\nobserved_at: \"2026-01-10\"\ndescription: \"Legacy authentication timeout rule\"\n---\n# Policy v1\nLegacy authentication timeout rule sets 30s default.\n".to_owned(),
            ),
            (
                loc_v2,
                "---\ntype: claim\nclaim_key: auth-timeout\npolarity: negate\nobserved_at: \"2026-06-01\"\nsupersedes: \"[[policy-v1]]\"\nconflicts_with: \"[[policy-v1]]\"\ndescription: \"Future override discovered in June\"\n---\n# Policy v2\nRetrospective June override lowers timeout to 5s.\n".to_owned(),
            ),
            (
                loc_secret,
                "---\ntype: claim\nclaim_key: auth-timeout\npolarity: negate\nobserved_at: \"2026-01-15\"\nconflicts_with: \"[[policy-v1::vault]]\"\ndescription: \"Revoked secret claim\"\n---\n# Secret\nConfidential override.\n".to_owned(),
            ),
        ]);
        let snap = store.build_snapshot(Generation(1));
        let app = App::new(store, snap);

        // 1. Malformed `as_of` fails closed BEFORE touching disk (`read_calls == 0`).
        let bad = app.context_with_options(ContextOptions {
            query: "legacy authentication timeout",
            repo: Some("vault"),
            max_notes: 5,
            max_chars_per_note: 1200,
            max_tokens: None,
            if_none_match: None,
            strategy: ContextStrategy::V2,
            criterion: None,
            as_of: Some("2026-03-01garbage"),
        });
        assert!(matches!(bad, Err(AppError::InvalidArguments(_))));
        assert_eq!(
            *app.store.read_calls.lock().unwrap(),
            0,
            "malformed as_of must fail closed before reading disk"
        );

        // 2. `as_of = 2026-03-01` excludes NotYetKnown `policy-v2.md` (observed 2026-06-01) from
        //    Pass 1 companion fragments and `supersession_summaries`, while counting it in
        //    `temporal_summary.not_yet_known` and isolating `secret` repo (Rule #18).
        let early = app
            .context_with_options(ContextOptions {
                query: "legacy authentication timeout",
                repo: Some("vault"),
                max_notes: 5,
                max_chars_per_note: 1200,
                max_tokens: None,
                if_none_match: None,
                strategy: ContextStrategy::V2,
                criterion: None,
                as_of: Some("2026-03-01"),
            })
            .expect("as_of early");
        assert_eq!(early["context"]["as_of"], json!("2026-03-01"));
        let early_frags = early["context"]["fragments"].as_array().unwrap();
        assert!(
            early_frags.iter().all(|f| f["repo"] == "vault"),
            "Rule #18: secret repo must never leak"
        );
        assert!(
            early_frags.iter().any(|f| f["path"] == "policy-v1.md"),
            "expected policy-v1.md in early fragments: {early_frags:?}"
        );
        assert!(
            early_frags.iter().all(|f| f["path"] != "policy-v2.md"),
            "NotYetKnown policy-v2.md must NOT be pulled as companion at as_of=2026-03-01: {early_frags:?}"
        );
        assert_eq!(
            early["context"]["why"]["supersession"]["status"],
            json!("assessed_empty"),
            "NotYetKnown supersession must be excluded at as_of=2026-03-01"
        );
        assert_eq!(
            early["context"]["temporal_summary"]["not_yet_known"],
            json!(1),
            "relevant_claims must remain intact for contradiction audit temporal_summary"
        );

        // 3. Canonical 10-byte ETag parity: `"2026-03-01"` == `"2026-03-01T12:00:00Z"`.
        let early_etag = early["context"]["etag"].as_str().unwrap().to_owned();
        let early_ts = app
            .context_with_options(ContextOptions {
                query: "legacy authentication timeout",
                repo: Some("vault"),
                max_notes: 5,
                max_chars_per_note: 1200,
                max_tokens: None,
                if_none_match: Some(&early_etag),
                strategy: ContextStrategy::V2,
                criterion: None,
                as_of: Some("2026-03-01T12:00:00Z"),
            })
            .expect("as_of timestamp delta");
        assert_eq!(early_ts["context"]["not_modified"], json!(true));
        assert_eq!(early_ts["context"]["as_of"], json!("2026-03-01"));
        assert_eq!(early_ts["context"]["etag"], json!(early_etag));

        // 4. Distinct `as_of = 2026-07-01` busts `if_none_match` and surfaces `policy-v2.md`
        //    companion + supersession summary.
        let late = app
            .context_with_options(ContextOptions {
                query: "legacy authentication timeout",
                repo: Some("vault"),
                max_notes: 5,
                max_chars_per_note: 1200,
                max_tokens: None,
                if_none_match: Some(&early_etag),
                strategy: ContextStrategy::V2,
                criterion: None,
                as_of: Some("2026-07-01"),
            })
            .expect("as_of late");
        assert_eq!(late["context"]["not_modified"], json!(false));
        assert_eq!(late["context"]["as_of"], json!("2026-07-01"));
        assert_ne!(late["context"]["etag"], json!(early_etag));
        assert!(
            late["context"]["fragments"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["path"] == "policy-v2.md"),
            "policy-v2.md must be hydrated once observed_at <= as_of"
        );
        assert_eq!(
            late["context"]["why"]["supersession"]["status"],
            json!("available")
        );
        assert_eq!(
            late["context"]["temporal_summary"]["not_yet_known"],
            json!(0)
        );
    }

    #[test]
    fn t2_context_emits_non_etag_cost_elapsed_ms_on_full_and_not_modified() {
        let loc_a = Locator::new("vault", "latency-note.md").unwrap();
        let store = MemStore::new(vec![(
            loc_a,
            "---\ntype: note\ndescription: \"Latency probe note\"\n---\nLatency measurement probe.\n"
                .to_owned(),
        )]);
        let snap = store.build_snapshot(Generation(1));
        let app = App::new(store, snap);

        let r1 = app
            .context_with_options(ContextOptions {
                query: "latency probe",
                repo: Some("vault"),
                max_notes: 3,
                max_chars_per_note: 1200,
                max_tokens: None,
                if_none_match: None,
                strategy: ContextStrategy::V2,
                criterion: None,
                as_of: None,
            })
            .unwrap();
        let ms1 = r1["context"]["cost"]["elapsed_ms"]
            .as_f64()
            .expect("full context must emit finite cost.elapsed_ms");
        assert!(ms1.is_finite() && ms1 >= 0.0, "got {ms1}");
        let etag1 = r1["context"]["etag"].as_str().unwrap().to_owned();

        // Repeated call produces bit-identical ETag despite different elapsed_ms.
        let r2 = app
            .context_with_options(ContextOptions {
                query: "latency probe",
                repo: Some("vault"),
                max_notes: 3,
                max_chars_per_note: 1200,
                max_tokens: None,
                if_none_match: None,
                strategy: ContextStrategy::V2,
                criterion: None,
                as_of: None,
            })
            .unwrap();
        assert_eq!(r2["context"]["etag"], json!(etag1));
        let ms2 = r2["context"]["cost"]["elapsed_ms"].as_f64().unwrap();
        assert!(ms2.is_finite() && ms2 >= 0.0);

        // `not_modified: true` delta also carries `cost.elapsed_ms`.
        let delta = app
            .context_with_options(ContextOptions {
                query: "latency probe",
                repo: Some("vault"),
                max_notes: 3,
                max_chars_per_note: 1200,
                max_tokens: None,
                if_none_match: Some(&etag1),
                strategy: ContextStrategy::V2,
                criterion: None,
                as_of: None,
            })
            .unwrap();
        assert_eq!(delta["context"]["not_modified"], json!(true));
        let ms_delta = delta["context"]["cost"]["elapsed_ms"]
            .as_f64()
            .expect("not_modified context must emit finite cost.elapsed_ms");
        assert!(ms_delta.is_finite() && ms_delta >= 0.0);
    }

    #[test]
    fn t3_context_ae8_corrupt_review_decisions_degrades_why_without_aborting_or_coercing() {
        let loc_core = Locator::new("vault", "lock-core.md").unwrap();
        let loc_adr = Locator::new("vault", "decisions/lock-adr.md").unwrap();
        let store = MemStore::new(vec![
            (
                loc_core,
                "---\ntype: concept\ndescription: \"Core lock ordering\"\n---\nCore lock ordering protocol links [[lock-adr]].\n".to_owned(),
            ),
            (
                loc_adr,
                "---\ntype: adr\ndescription: \"ADR lock rationale\"\n---\nAlways acquire write.lock before git commit.\n".to_owned(),
            ),
        ]);
        *store.decisions.lock().unwrap() =
            Err("malformed JSON in review-decisions.jsonl line 2".into());
        let snap = store.build_snapshot(Generation(1));
        let app = App::new(store, snap);

        // 1. Unrestricted `tb_context` succeeds with healthy fragments + note-based rationale hints,
        //    and explicitly marks `why.rationale_decisions = unavailable` (never `assessed_empty`).
        let degraded = app
            .context_with_options(ContextOptions {
                query: "core lock ordering",
                repo: None,
                max_notes: 1,
                max_chars_per_note: 1200,
                max_tokens: None,
                if_none_match: None,
                strategy: ContextStrategy::V2,
                criterion: None,
                as_of: None,
            })
            .expect("AE8: corrupt review-decisions.jsonl must degrade why, not abort context");
        assert!(
            degraded["context"]["fragments"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["path"] == "lock-core.md")
        );
        assert!(
            degraded["context"]["rationale_hints"]
                .as_array()
                .unwrap()
                .iter()
                .any(|h| h["source"] == "note" && h["path"] == "decisions/lock-adr.md"),
            "healthy note-based rationale hints must survive corrupt JSONL"
        );
        let rd = &degraded["context"]["why"]["rationale_decisions"];
        assert_eq!(rd["status"], json!("unavailable"));
        assert!(
            rd["reason"]
                .as_str()
                .unwrap()
                .contains("review-decisions.jsonl"),
            "got {rd}"
        );
        let degraded_etag = degraded["context"]["etag"].as_str().unwrap().to_owned();

        // 2. Repo-scoped `tb_context` sets `why.rationale_decisions = unassessed` (Rule #18).
        let scoped = app
            .context_with_options(ContextOptions {
                query: "core lock ordering",
                repo: Some("vault"),
                max_notes: 3,
                max_chars_per_note: 1200,
                max_tokens: None,
                if_none_match: None,
                strategy: ContextStrategy::V2,
                criterion: None,
                as_of: None,
            })
            .expect("repo-scoped context");
        assert_eq!(
            scoped["context"]["why"]["rationale_decisions"]["status"],
            json!("unassessed")
        );

        // 3. Rule #13 remains 100% fail-closed on `list_decisions`, `record_decision`, `detect_gaps`.
        assert!(app.list_decisions(None).is_err());
        assert!(
            app.record_decision("q_test", "question", "dismiss", "bad", None)
                .is_err()
        );
        assert!(app.detect_gaps(&HashSet::new(), 5).is_err());

        // 4. Repairing `review-decisions.jsonl` busts ETag and transitions to `available`.
        *app.store.decisions.lock().unwrap() = Ok(vec![crate::ReviewDecision {
            id: "c_lock_core".into(),
            target_kind: "conflict".into(),
            decision: "keep_separate".into(),
            rationale: "Keep lock-core.md separate from secondary queue spec.".into(),
            decided_at: "unix:1700000001".into(),
            principal: Some("architect".into()),
            evidence_fingerprint: None,
            wording_revision: Some(2),
        }]);
        let repaired = app
            .context_with_options(ContextOptions {
                query: "core lock ordering",
                repo: None,
                max_notes: 1,
                max_chars_per_note: 1200,
                max_tokens: None,
                if_none_match: Some(&degraded_etag),
                strategy: ContextStrategy::V2,
                criterion: None,
                as_of: None,
            })
            .expect("repaired context");
        assert_eq!(repaired["context"]["not_modified"], json!(false));
        assert_ne!(repaired["context"]["etag"], json!(degraded_etag));
        assert_eq!(
            repaired["context"]["why"]["rationale_decisions"]["status"],
            json!("available")
        );
        assert_eq!(
            repaired["context"]["why"]["rationale_decisions"]["items"],
            json!(1)
        );
    }

    #[test]
    fn wave37_review_regressions_b2_b3_b4_nb3_nb4() {
        // B4: signed non-digit date strings (`2026-+1-+1`) must fail closed BEFORE reading disk.
        let loc_k = Locator::new("vault", "known-base.md").unwrap();
        let loc_bridge = Locator::new("vault", "known-bridge.md").unwrap();
        let loc_future_target = Locator::new("vault", "future-target.md").unwrap();

        let mut entries = vec![
            (
                loc_k.clone(),
                "---\ntype: claim\nobserved_at: \"2026-01-10\"\nsupersedes: \"[[future-target]]\"\ndescription: \"Known base note\"\n---\n# Known Base\nRare zephyr protocol links [[known-bridge]].\n".to_owned(),
            ),
            (
                loc_bridge,
                "---\ntype: note\ndescription: \"Known companion bridge\"\n---\n# Known Bridge\nCompanion graph bridge for base.\n".to_owned(),
            ),
            (
                loc_future_target.clone(),
                "---\ntype: claim\nobserved_at: \"2026-06-15\"\ndescription: \"Future target note\"\n---\n# Future Target\nRetrospective claim observed in June.\n".to_owned(),
            ),
        ];
        // B2: add 20 high-scoring future claims (`observed_at > as_of`) exceeding `pool_limit` (16)
        //     to verify `V2` / `V2Cochange` expand lexical fetch + `ppr_cfg.top_k` instead of starving.
        for i in 0..20 {
            entries.push((
                Locator::new("vault", format!("future-flood-{i:02}.md")).unwrap(),
                format!(
                    "---\ntype: claim\nobserved_at: \"2026-06-20\"\ndescription: \"Rare zephyr protocol flood {i}\"\n---\nRare zephyr protocol rare zephyr protocol flood {i}.\n"
                ),
            ));
        }

        let store = MemStore::new(entries);
        // NB4: co-change edge between known base and NotYetKnown future-target.
        *store.commits.lock().unwrap() = vec![
            vec![loc_k.clone(), loc_future_target.clone()],
            vec![loc_k.clone(), loc_future_target.clone()],
            vec![loc_k, loc_future_target],
        ];
        let snap = store.build_snapshot(Generation(1));
        let app = App::new(store, snap);

        // B4 check: `2026-+1-+1` fails closed before disk reads.
        let bad_signed = app.context_with_options(ContextOptions {
            query: "rare zephyr protocol",
            repo: Some("vault"),
            max_notes: 4,
            max_chars_per_note: 1200,
            max_tokens: None,
            if_none_match: None,
            strategy: ContextStrategy::V2,
            criterion: None,
            as_of: Some("2026-+1-+1"),
        });
        assert!(matches!(bad_signed, Err(AppError::InvalidArguments(_))));
        assert_eq!(*app.store.read_calls.lock().unwrap(), 0);

        // B2 + B3 + NB4 at `as_of = "2026-03-01"` under `V2Cochange`:
        let early = app
            .context_with_options(ContextOptions {
                query: "rare zephyr protocol",
                repo: Some("vault"),
                max_notes: 4,
                max_chars_per_note: 1200,
                max_tokens: None,
                if_none_match: None,
                strategy: ContextStrategy::V2Cochange,
                criterion: None,
                as_of: Some("2026-03-01"),
            })
            .expect("V2Cochange as_of=2026-03-01");
        let early_paths: Vec<&str> = early["context"]["fragments"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|f| f["path"].as_str())
            .collect();
        // B2: known-base.md AND known-bridge.md survive despite 20 future flood docs > pool_limit=16!
        assert!(
            early_paths.contains(&"known-base.md"),
            "B2: V2Cochange must not starve known note under >=pool_limit future docs: {early_paths:?}"
        );
        assert!(
            early_paths.contains(&"known-bridge.md"),
            "B2: valid known PPR bridge must not be evicted by future nodes: {early_paths:?}"
        );
        assert!(
            early_paths.iter().all(|p| !p.starts_with("future-")),
            "no future NotYetKnown note may appear in fragments: {early_paths:?}"
        );
        // B3: outgoing `supersedes: [[future-target]]` must NOT produce spurious `missing_target`
        //     conflict leaking `future-target.md`, and `temporal_summary.not_yet_known` must be 1!
        assert_eq!(
            early["context"]["why"]["conflicts"]["status"],
            json!("assessed_empty"),
            "B3: outgoing ref to NotYetKnown target must not emit spurious missing_target conflict: {}",
            early["context"]["why"]["conflicts"]
        );
        assert_eq!(
            early["context"]["temporal_summary"]["not_yet_known"],
            json!(1),
            "B3: Pass 2 audit_referenced_targets must count NotYetKnown target"
        );
        // NB4: co-change edge touching NotYetKnown `future-target.md` must be excluded at as_of=2026-03-01,
        //      and included at as_of=2026-07-01.
        assert_eq!(
            early["context"]["ppr"]["cochange_edges_used"],
            json!(0),
            "NB4: co-change edges touching NotYetKnown endpoints must be filtered out"
        );
        let late = app
            .context_with_options(ContextOptions {
                query: "rare zephyr protocol",
                repo: Some("vault"),
                max_notes: 4,
                max_chars_per_note: 1200,
                max_tokens: None,
                if_none_match: None,
                strategy: ContextStrategy::V2Cochange,
                criterion: None,
                as_of: Some("2026-07-01"),
            })
            .expect("V2Cochange as_of=2026-07-01");
        assert_eq!(late["context"]["ppr"]["cochange_edges_used"], json!(1));

        // NB3: transitioning review decisions from 5 (Available) to 6 (Incomplete) busts ETag.
        let mk_dec = |idx: usize| crate::ReviewDecision {
            id: format!("q_known_base_{idx:02}"),
            target_kind: "question".into(),
            decision: "keep_separate".into(),
            rationale: format!("Rationale #{idx} for known-base.md"),
            decided_at: "unix:1700000000".into(),
            principal: Some("architect".into()),
            evidence_fingerprint: None,
            wording_revision: Some(1),
        };
        *app.store.decisions.lock().unwrap() = Ok((0..5).map(mk_dec).collect());
        let ctx_five = app
            .context_with_options(ContextOptions {
                query: "rare zephyr protocol",
                repo: None,
                max_notes: 1,
                max_chars_per_note: 1200,
                max_tokens: None,
                if_none_match: None,
                strategy: ContextStrategy::V2,
                criterion: None,
                as_of: Some("2026-03-01"),
            })
            .expect("5 decisions");
        assert_eq!(
            ctx_five["context"]["why"]["rationale_decisions"]["status"],
            json!("available")
        );
        let etag_five = ctx_five["context"]["etag"].as_str().unwrap().to_owned();

        *app.store.decisions.lock().unwrap() = Ok((0..6).map(mk_dec).collect());
        let ctx_six = app
            .context_with_options(ContextOptions {
                query: "rare zephyr protocol",
                repo: None,
                max_notes: 1,
                max_chars_per_note: 1200,
                max_tokens: None,
                if_none_match: Some(&etag_five),
                strategy: ContextStrategy::V2,
                criterion: None,
                as_of: Some("2026-03-01"),
            })
            .expect("6 decisions");
        assert_eq!(
            ctx_six["context"]["not_modified"],
            json!(false),
            "NB3: Available -> Incomplete truncation transition must bust ETag"
        );
        assert_ne!(ctx_six["context"]["etag"], json!(etag_five));
        assert_eq!(
            ctx_six["context"]["why"]["rationale_decisions"]["status"],
            json!("incomplete")
        );
    }

    #[test]
    fn w40_b4_promoted_graph_bridge_poles_upgrade_to_l0_and_cover_unselected_claim_key() {
        // Part 1: 5 strong lexical primaries (`p0..p4`, occupying slots 0..4 in distinct
        //         communities) + 1 contradicting companion `exc-l2.md` linked ONLY from `p4`
        //         (alongside sibling filler links) so PPR pulls `exc-l2.md` into `slot_idx == 5`
        //         (where `pack_fragment_graded` packs a `graph_bridge` at body-less `L2`!).
        //         B4 MUST promote `exc-l2.md` to `role = "exception_or_pole"` AND `fidelity_tier = "L0"`
        //         with full decisive body prose preserved and consistent ETag / budget char counts.
        let mut entries = Vec::new();
        for i in 0..5 {
            let extra_links = if i == 4 {
                "conflicts_with: [\"[[exc-l2]]\"]\n"
            } else {
                ""
            };
            entries.push((
                Locator::new("vault", format!("p{i}.md")).unwrap(),
                format!(
                    "---\ntype: claim\ndescription: \"Primary rule {i}\"\n{extra_links}---\n# Primary {i}\nQuasar mutex lock protocol quasar mutex lock protocol rule {i}.\n"
                ),
            ));
        }
        let decisive_l2_phrase = "DECISIVE_L2_EXCEPTION_PROSE_MUST_SURVIVE_PROMOTION";
        entries.push((
            Locator::new("vault", "exc-l2.md").unwrap(),
            format!(
                "---\ntype: claim\ndescription: \"Contradicting exception\"\nconflicts_with: [\"[[p4]]\"]\n---\n# Exception Details\n{decisive_l2_phrase}: never apply rule during cold recovery.\n"
            ),
        ));
        let store_l2 = MemStore::new(entries);
        let snap_l2 = store_l2.build_snapshot(Generation(1));
        let app_l2 = App::new(store_l2, snap_l2);
        let ctx_l2 = app_l2
            .context_with_options(ContextOptions {
                query: "quasar mutex lock protocol",
                repo: Some("vault"),
                max_notes: 6,
                max_chars_per_note: 1200,
                max_tokens: None,
                if_none_match: None,
                strategy: ContextStrategy::V2,
                criterion: None,
                as_of: None,
            })
            .expect("context V2 slot>=5");
        let frags_l2 = ctx_l2["context"]["fragments"].as_array().unwrap();
        let exc_l2_pos = frags_l2
            .iter()
            .position(|f| f["path"] == "exc-l2.md")
            .expect("exc-l2.md must be present");
        let exc_l2 = &frags_l2[exc_l2_pos];
        assert!(
            exc_l2_pos >= 5,
            "exc-l2.md must land at slot>=5 (L2 tier) before promotion, landed at {exc_l2_pos}"
        );
        assert_eq!(exc_l2["origin"], json!("ppr_bridge"));
        assert_eq!(exc_l2["role"], json!("exception_or_pole"));
        assert_eq!(
            exc_l2["fidelity_tier"],
            json!("L0"),
            "slot>=5 promoted bridge must upgrade from L2 to L0: {exc_l2}"
        );
        assert!(
            exc_l2["text"]
                .as_str()
                .unwrap()
                .contains(decisive_l2_phrase),
            "promoted L2 pole lost decisive body prose: {exc_l2}"
        );
        // ETag round-trip must be consistent (`not_modified: true`).
        let etag_l2 = ctx_l2["context"]["etag"].as_str().unwrap().to_owned();
        let recheck_l2 = app_l2
            .context_with_options(ContextOptions {
                query: "quasar mutex lock protocol",
                repo: Some("vault"),
                max_notes: 6,
                max_chars_per_note: 1200,
                max_tokens: None,
                if_none_match: Some(&etag_l2),
                strategy: ContextStrategy::V2,
                criterion: None,
                as_of: None,
            })
            .expect("etag recheck");
        assert_eq!(recheck_l2["context"]["not_modified"], json!(true));

        // Part 2: 2 lexical primaries (`a0..a1`, slots 0..1) + 1 superseding pole `exc-l1.md` at
        //         `slot_idx == 2` (would be L1 truncated excerpt when body > 480 chars) -> must
        //         upgrade to `L0` with full body up to `max_chars_per_note` (1200).
        let long_tail = "DECISIVE_L1_TAIL_MARKER_PAST_480_CHARS";
        let padding = "Detailed operational context paragraph. ".repeat(15); // ~600 chars
        let entries_l1 = vec![
            (
                Locator::new("vault", "a0.md").unwrap(),
                "---\ntype: claim\ndescription: \"Rule A0\"\n---\n# Rule A0\nCobalt shard fence invariant cobalt shard fence invariant alpha.\n".to_owned(),
            ),
            (
                Locator::new("vault", "a1.md").unwrap(),
                "---\ntype: claim\ndescription: \"Rule A1\"\nsupersedes: [\"[[exc-l1]]\"]\n---\n# Rule A1\nCobalt shard fence invariant cobalt shard fence invariant beta.\n".to_owned(),
            ),
            (
                Locator::new("vault", "exc-l1.md").unwrap(),
                format!(
                    "---\ntype: claim\ndescription: \"Superseded long pole\"\n---\n# Superseded Spec\n{padding}\n{long_tail}\n"
                ),
            ),
        ];
        let store_l1 = MemStore::new(entries_l1);
        let snap_l1 = store_l1.build_snapshot(Generation(1));
        let app_l1 = App::new(store_l1, snap_l1);
        let ctx_l1 = app_l1
            .context_with_options(ContextOptions {
                query: "cobalt shard fence invariant",
                repo: Some("vault"),
                max_notes: 3,
                max_chars_per_note: 1200,
                max_tokens: None,
                if_none_match: None,
                strategy: ContextStrategy::V2,
                criterion: None,
                as_of: None,
            })
            .expect("context V2 slot>=2");
        let frags_l1 = ctx_l1["context"]["fragments"].as_array().unwrap();
        let exc_l1_pos = frags_l1
            .iter()
            .position(|f| f["path"] == "exc-l1.md")
            .expect("exc-l1.md must be present");
        let exc_l1 = &frags_l1[exc_l1_pos];
        assert!(
            exc_l1_pos >= 2,
            "exc-l1.md must land at slot>=2 (L1 tier) before promotion, landed at {exc_l1_pos}"
        );
        assert_eq!(exc_l1["origin"], json!("ppr_bridge"));
        assert_eq!(exc_l1["role"], json!("exception_or_pole"));
        assert_eq!(exc_l1["fidelity_tier"], json!("L0"));
        assert!(
            exc_l1["text"].as_str().unwrap().contains(long_tail),
            "slot>=2 promoted bridge must upgrade from L1 to L0 full body: {exc_l1}"
        );

        // Part 3: Unselected companion `unselected-comp.md` (with `claim_key: "shared_k"`)
        //         touches selected primary `prim0.md` via `conflicts_with`, while PPR pulls
        //         `bridge-peer.md` (also `claim_key: "shared_k"`, no direct conflict edge to
        //         `prim0`/`prim1`) into `slot_idx >= 2` via navigational links.
        //         Recording ALL `touches_selected` claims into `claim_key_holders` MUST promote
        //         `bridge-peer.md` to `role = "exception_or_pole"` at `fidelity_tier = "L0"`.
        let peer_marker = "UNSELECTED_CLAIM_KEY_PEER_FULL_BODY";
        let entries_ck = vec![
            (
                Locator::new("vault", "prim0.md").unwrap(),
                "---\ntype: note\ntopics: [\"[[bridge-peer]]\"]\ndescription: \"Primary 0\"\n---\n# Primary 0\nNebula ledger checkpoint protocol nebula ledger checkpoint protocol [[bridge-peer]].\n".to_owned(),
            ),
            (
                Locator::new("vault", "prim1.md").unwrap(),
                "---\ntype: note\ntopics: [\"[[bridge-peer]]\"]\ndescription: \"Primary 1\"\n---\n# Primary 1\nNebula ledger checkpoint protocol nebula ledger checkpoint protocol [[bridge-peer]].\n".to_owned(),
            ),
            (
                Locator::new("vault", "bridge-peer.md").unwrap(),
                format!(
                    "---\ntype: claim\nclaim_key: \"shared_k\"\ndescription: \"Bridge peer\"\n---\n# Bridge Peer\n{padding}\n{peer_marker}\n"
                ),
            ),
            (
                Locator::new("vault", "unselected-comp.md").unwrap(),
                "---\ntype: claim\nclaim_key: \"shared_k\"\nconflicts_with: [\"[[prim0]]\"]\ndescription: \"Unselected companion\"\n---\n# Unselected Companion\nContradicts primary zero.\n".to_owned(),
            ),
        ];
        let store_ck = MemStore::new(entries_ck);
        let snap_ck = store_ck.build_snapshot(Generation(1));
        let app_ck = App::new(store_ck, snap_ck);
        let ctx_ck = app_ck
            .context_with_options(ContextOptions {
                query: "nebula ledger checkpoint protocol",
                repo: Some("vault"),
                max_notes: 3,
                max_chars_per_note: 1200,
                max_tokens: None,
                if_none_match: None,
                strategy: ContextStrategy::V2,
                criterion: None,
                as_of: None,
            })
            .expect("context V2 unselected claim_key");
        let frags_ck = ctx_ck["context"]["fragments"].as_array().unwrap();
        let peer_pos = frags_ck
            .iter()
            .position(|f| f["path"] == "bridge-peer.md")
            .expect("bridge-peer.md must be present");
        let peer = &frags_ck[peer_pos];
        assert!(
            peer_pos >= 2,
            "bridge-peer.md must land at slot>=2 (L1 tier) before promotion, landed at {peer_pos}"
        );
        assert_eq!(peer["origin"], json!("ppr_bridge"));
        assert_eq!(
            peer["role"],
            json!("exception_or_pole"),
            "bridge sharing claim_key with unselected touches_selected companion must promote: {peer}"
        );
        assert_eq!(peer["fidelity_tier"], json!("L0"));
        assert!(peer["text"].as_str().unwrap().contains(peer_marker));
    }
}
