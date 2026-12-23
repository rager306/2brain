//! Derived cognitive analytics, graph audits, unlinked mentions, and review decisions.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use serde_json::{Value, json};
use tb_cognition::{
    AmbiguousClaimRef, ClaimRecord, Modality, Polarity, SnapshotNodeMeta, VaultHealthInput,
    analyze_fragility as run_fragility, analyze_topology as run_topology,
    audit_contradictions as run_contradictions, audit_response_bias as run_bias_audit,
    compute_blast_radius, compute_health_grade, detect_cluster_gaps, diff_snapshots as run_diff,
    fast_top_communities_scoped, is_claim_relevant, optimize_reasoning,
};
use tb_contracts::{Generation, Locator, NodeId};
use tb_graph::TypedLinkGraph;
use tb_schema::Diagnostic;
use tb_syntax::FrontmatterValue;

use crate::{
    App, AppError, IndexedFile, LinkResolution, ReviewDecision, VaultSnapshot, WorkspaceStore,
    doctor, search_doc,
};

/// Parameters for [`App::wakeup_with_options`] (`C6`: fast path-matched recall).
#[derive(Clone, Debug)]
pub struct WakeupOptions<'a> {
    pub max_tokens: usize,
    pub repo_filter: Option<&'a str>,
    pub dirty_paths: &'a [String],
    pub max_recall_items: usize,
    pub max_recall_bytes: usize,
    pub include_historical: bool,
}

/// Options for [`App::detect_gaps_full`] combining pair gaps, unlinked mentions, and cluster gaps.
#[derive(Clone, Debug)]
pub struct DetectGapsOptions<'a> {
    pub suppressed_question_ids: &'a HashSet<String>,
    pub limit: usize,
    pub include_mentions: bool,
    pub mention_max_df: usize,
    pub mention_min_distance: usize,
    pub include_cluster_gaps: bool,
    pub repo_filter: Option<&'a str>,
}

impl<W: WorkspaceStore> App<W> {
    /// Run a deterministic near-duplicate audit over the live snapshot (reusing `dedup_cache`),
    /// enforcing Rule #18 repo scoping, Rule #27 threshold bounds `[0.05, 1.0]`, and Rule #9
    /// `Generation` release fence (`SnapshotStale`).
    pub fn find_duplicates(
        &self,
        repo: Option<&str>,
        min_jaccard: f64,
        limit: usize,
    ) -> Result<(tb_cognition::DuplicateAuditReport, Generation), AppError> {
        if !min_jaccard.is_finite() || !(0.05..=1.0).contains(&min_jaccard) {
            return Err(AppError::InvalidArguments(format!(
                "invalid 'min_jaccard' ({min_jaccard}): expected a finite value in [0.05, 1.0]"
            )));
        }
        if limit == 0 || limit > tb_cognition::MAX_DUPLICATE_PAIRS_LIMIT {
            return Err(AppError::InvalidArguments(format!(
                "invalid 'limit' ({limit}): expected 1..={}",
                tb_cognition::MAX_DUPLICATE_PAIRS_LIMIT
            )));
        }
        let snap = self.snapshot();
        let gen_before = snap.generation;
        if let Some(r) = repo
            && !snap.members.contains_key(r)
        {
            return Err(AppError::InvalidArguments(format!("unknown repo '{r}'")));
        }
        let idx = self.dedup_index_cached(&snap, repo);
        let (pairs, total) = idx.find_all_pairs_with_total(min_jaccard, limit);
        if self.snapshot.load().generation != gen_before {
            return Err(AppError::SnapshotStale);
        }
        let report = tb_cognition::DuplicateAuditReport {
            schema_version: tb_cognition::DUPLICATES_SCHEMA_VERSION.to_owned(),
            repo_filter: repo.map(str::to_owned),
            notes_indexed: idx.len(),
            min_jaccard,
            total_pairs_above_threshold: total,
            truncated: total > pairs.len(),
            pairs,
        };
        Ok((report, gen_before))
    }

    /// Load latest persisted `question` review decisions mapped to `(decision, evidence_fingerprint)`.
    fn load_latest_question_decisions(
        &self,
    ) -> Result<BTreeMap<String, (String, Option<String>)>, AppError> {
        let mut latest: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
        for d in self.store.load_review_decisions()? {
            if d.target_kind == "question" {
                latest.insert(d.id, (d.decision, d.evidence_fingerprint));
            }
        }
        Ok(latest)
    }

    /// `tb_orient`: generation-fenced ~400-token Structural Contextual Hint with content-bound
    /// `evidence_fingerprint`s and `R12`/`AE12` reopening parity with `tb_detect_gaps`.
    pub fn orient(&self, suppressed_question_ids: &HashSet<String>) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let gen_before = snap.generation;
        let prior_decisions = self.load_latest_question_decisions()?;
        let can_cache = suppressed_question_ids.is_empty() && prior_decisions.is_empty();
        if can_cache
            && let Ok(guard) = self.orient_cache.lock()
            && let Some((cached_gen, hint)) = guard.as_ref()
            && *cached_gen == gen_before
        {
            if self.snapshot.load().generation != gen_before {
                return Err(AppError::SnapshotStale);
            }
            return Ok(json!({ "orient": hint, "generation": gen_before.0, "cached": true }));
        }
        let doc_digests: BTreeMap<Locator, String> = snap
            .files
            .iter()
            .map(|(loc, f)| (loc.clone(), f.sha256.to_hex()))
            .collect();
        let hint = tb_cognition::build_orient_hint_with_evidence(
            &snap.graph,
            &snap.search,
            snap.files.iter().map(|(loc, f)| (loc, f.body())),
            &doc_digests,
            suppressed_question_ids,
            &prior_decisions,
        );
        // Generation fence: refuse to cache or release analytics computed against a superseded snapshot.
        if self.snapshot.load().generation != gen_before {
            return Err(AppError::SnapshotStale);
        }
        if can_cache
            && let Ok(mut guard) = self.orient_cache.lock()
            && self.snapshot.load().generation == gen_before
        {
            *guard = Some((gen_before, hint.clone()));
        }
        Ok(json!({ "orient": hint, "generation": gen_before.0, "cached": false }))
    }

    /// Build a deterministic `~500`-token Markdown wakeup digest of the workspace
    /// (scale, active governance if non-empty, top communities, top hubs, and diagnostic hotspots)
    /// for cold-start orientation.
    pub fn wakeup(&self, max_tokens: usize) -> Result<Value, AppError> {
        self.wakeup_scoped(max_tokens, None)
    }

    /// Repo-scoped variant of [`App::wakeup`] enforcing Rule #18 isolation across all sections
    /// (members, notes, types, graph shape, hubs, compacted communities, diagnostics, governance,
    /// and review decisions).
    ///
    /// Zero-noise invariant: when no open `tb-govern` `correction.open` or `finding.open` notes
    /// exist in scope, neither `## Active Governance` nor JSON `"governance"` is emitted.
    pub fn wakeup_scoped(
        &self,
        max_tokens: usize,
        repo_filter: Option<&str>,
    ) -> Result<Value, AppError> {
        self.wakeup_with_options(WakeupOptions {
            max_tokens,
            repo_filter,
            dirty_paths: &[],
            max_recall_items: crate::DEFAULT_WAKEUP_RECALL_ITEMS,
            max_recall_bytes: crate::DEFAULT_WAKEUP_RECALL_BYTES,
            include_historical: false,
        })
    }

    /// Full `tb_wakeup` with optional path-matched `dirty_paths` recall (`ADR-0015` / `spec/04` C6).
    pub fn wakeup_with_options(&self, opts: WakeupOptions<'_>) -> Result<Value, AppError> {
        let normalized_dirty = crate::fpa::normalize_dirty_paths(opts.dirty_paths)
            .map_err(AppError::InvalidArguments)?;
        let max_tokens = opts.max_tokens;
        let repo_filter = opts.repo_filter;
        let snap = self.snapshot();
        let gen_before = snap.generation;

        let (shape, hubs, hubs_total) = if let Some(allowed) = repo_filter {
            let scoped_nodes: Vec<Locator> = (0..snap.graph.node_count())
                .filter_map(|i| {
                    #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
                    let loc = snap.graph.locator(NodeId(i as u32))?;
                    (loc.repo == allowed).then(|| loc.clone())
                })
                .collect();
            let mut scoped_edges = Vec::new();
            for i in 0..snap.graph.node_count() {
                #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
                let id = NodeId(i as u32);
                let Some(from_loc) = snap.graph.locator(id) else {
                    continue;
                };
                if from_loc.repo != allowed {
                    continue;
                }
                let (targets, kinds) = snap.graph.out_neighbors(id);
                for (&t, &k) in targets.iter().zip(kinds.iter()) {
                    if let Some(to_loc) = snap.graph.locator(t)
                        && to_loc.repo == allowed
                    {
                        scoped_edges.push((from_loc.clone(), to_loc.clone(), k));
                    }
                }
            }
            let scoped_graph = TypedLinkGraph::build(scoped_nodes, &scoped_edges);
            let (hubs, hubs_total) = scoped_graph.hubs_with_total(5);
            (scoped_graph.shape(), hubs, hubs_total)
        } else {
            let (hubs, hubs_total) = snap.graph.hubs_with_total(5);
            (snap.graph.shape(), hubs, hubs_total)
        };

        let communities = fast_top_communities_scoped(&snap.graph, repo_filter, 4);
        let (open_findings, open_corrections) =
            doctor::collect_open_governance_notes(&snap, repo_filter);

        let scoped_diags: Vec<&Diagnostic> = snap
            .diagnostics
            .iter()
            .filter(|d| repo_filter.is_none_or(|r| d.repo == r))
            .collect();
        let error_diags = scoped_diags
            .iter()
            .filter(|d| d.severity == tb_schema::Severity::Error)
            .count();
        let warn_diags = scoped_diags
            .iter()
            .filter(|d| d.severity == tb_schema::Severity::Warning)
            .count();

        let members_list: Vec<&str> = snap
            .members
            .keys()
            .filter(|m| repo_filter.is_none_or(|r| m.as_str() == r))
            .map(String::as_str)
            .collect();
        let notes_count = snap
            .files
            .keys()
            .filter(|loc| repo_filter.is_none_or(|r| loc.repo == r))
            .count();
        let types_count = snap
            .registry
            .iter()
            .filter(|def| repo_filter.is_none_or(|r| def.repo == r))
            .count();

        let mut md = String::new();
        let _ = std::fmt::Write::write_fmt(
            &mut md,
            format_args!(
                "# 2brain Wakeup Digest (gen {})\n\n## Scale\n- members: {} ({})\n- notes: {} | types: {} | edges: {} (structural: {}, navigational: {})\n- components: {} (largest: {}, isolated: {}) | diagnostics: {} errors, {} warnings\n",
                gen_before.0,
                members_list.len(),
                members_list.join(", "),
                notes_count,
                types_count,
                shape.edge_count,
                shape.edges_structural,
                shape.edges_navigational,
                shape.components,
                shape.largest_component,
                shape.isolated,
                error_diags,
                warn_diags,
            ),
        );

        let has_governance = !open_findings.is_empty() || !open_corrections.is_empty();
        if has_governance {
            let _ = std::fmt::Write::write_fmt(
                &mut md,
                format_args!(
                    "\n## Active Governance\n- open findings: {} | open corrections: {}\n",
                    open_findings.len(),
                    open_corrections.len(),
                ),
            );
            for c in open_corrections.iter().take(3) {
                if let Some(raw_summary) = c.summary.as_deref() {
                    let collapsed: String =
                        raw_summary.split_whitespace().collect::<Vec<_>>().join(" ");
                    let truncated_summary: String = if collapsed.chars().count() > 100 {
                        let mut s: String = collapsed.chars().take(99).collect();
                        s.push('…');
                        s
                    } else {
                        collapsed
                    };
                    let _ = std::fmt::Write::write_fmt(
                        &mut md,
                        format_args!(
                            "- [recurs={}] `{}` — {}\n",
                            c.recurs_count, c.locator.path, truncated_summary
                        ),
                    );
                } else {
                    let _ = std::fmt::Write::write_fmt(
                        &mut md,
                        format_args!("- [recurs={}] `{}`\n", c.recurs_count, c.locator.path),
                    );
                }
            }
            if open_corrections.len() > 3 {
                let rem = open_corrections.len() - 3;
                let _ = std::fmt::Write::write_fmt(
                    &mut md,
                    format_args!(
                        "- _… +{rem} more open correction(s); run `2brain doctor --only governance`_\n"
                    ),
                );
            }
        }

        if !communities.is_empty() {
            md.push_str("\n## Top Communities\n");
            for (cid, size, anchor) in &communities {
                let rep = anchor.as_ref().map(|l| l.path.as_str()).unwrap_or("-");
                let _ = std::fmt::Write::write_fmt(
                    &mut md,
                    format_args!("- C{cid} ({size} notes) — anchor `{rep}`\n"),
                );
            }
        }

        let diagnostics_total = scoped_diags.len();
        let diagnostics_shown = diagnostics_total.min(5);
        append_wakeup_hubs_and_diags(&mut md, &hubs, hubs_total, &scoped_diags);
        let (review_decisions_shown, review_decisions_total) =
            append_wakeup_review_decisions(&mut md, &self.store, repo_filter);

        const TRUNC_NOTICE: &str = "\n_… digest truncated to fit token budget …_\n";
        let max_chars = max_tokens.saturating_mul(4);
        let notice_chars = TRUNC_NOTICE.chars().count();
        let (digest, truncated) = if md.chars().count() > max_chars {
            if max_chars == 0 {
                (String::new(), true)
            } else if max_chars < notice_chars {
                (TRUNC_NOTICE.chars().take(max_chars).collect(), true)
            } else {
                let body_char_budget = max_chars - notice_chars;
                let cut_bound = md
                    .char_indices()
                    .nth(body_char_budget)
                    .map_or(md.len(), |(idx, _)| idx);
                let cut = md[..cut_bound]
                    .rfind('\n')
                    .filter(|&pos| pos >= cut_bound / 2)
                    .unwrap_or(cut_bound);
                let mut out = md[..cut].to_owned();
                out.push_str(TRUNC_NOTICE);
                (out, true)
            }
        } else {
            (md, false)
        };
        let estimated_tokens = digest.chars().count().div_ceil(4);

        let matched_notes = (!normalized_dirty.is_empty())
            .then(|| crate::fpa::collect_wakeup_matched_notes(&snap, &normalized_dirty, &opts));

        if self.snapshot.load().generation != gen_before {
            return Err(AppError::SnapshotStale);
        }
        let mut wakeup_obj = serde_json::Map::new();
        wakeup_obj.insert("generation".into(), json!(gen_before.0));
        wakeup_obj.insert("max_tokens".into(), json!(max_tokens));
        wakeup_obj.insert("estimated_tokens".into(), json!(estimated_tokens));
        wakeup_obj.insert("truncated".into(), json!(truncated));
        wakeup_obj.insert(
            "section_limits".into(),
            json!({
                "hubs_shown": hubs.len(),
                "hubs_total": hubs_total,
                "hubs_truncated": hubs_total > hubs.len(),
                "diagnostics_shown": diagnostics_shown,
                "diagnostics_total": diagnostics_total,
                "diagnostics_truncated": diagnostics_total > diagnostics_shown,
                "review_decisions_shown": review_decisions_shown,
                "review_decisions_total": review_decisions_total,
                "review_decisions_truncated": review_decisions_total > review_decisions_shown,
            }),
        );
        wakeup_obj.insert("digest".into(), json!(digest));
        if let Some(matches) = matched_notes {
            wakeup_obj.insert("matched_notes".into(), json!(matches));
        }
        if has_governance {
            let top_corrections: Vec<Value> = open_corrections
                .iter()
                .take(3)
                .map(|c| {
                    json!({
                        "repo": c.locator.repo,
                        "path": c.locator.path,
                        "recurs_count": c.recurs_count,
                        "summary": c.summary,
                    })
                })
                .collect();
            wakeup_obj.insert(
                "governance".into(),
                json!({
                    "open_findings_count": open_findings.len(),
                    "open_corrections_count": open_corrections.len(),
                    "top_corrections": top_corrections,
                }),
            );
        }
        Ok(json!({ "wakeup": Value::Object(wakeup_obj) }))
    }

    fn lookup_topology_cache(
        &self,
        key: (Generation, usize, usize),
    ) -> Result<Option<tb_cognition::TopologyReport>, AppError> {
        let Ok(guard) = self.topology_cache.lock() else {
            return Ok(None);
        };
        let Some((g, pk, lim, report)) = guard.as_ref() else {
            return Ok(None);
        };
        if (*g, *pk, *lim) != key {
            return Ok(None);
        }
        if self.snapshot.load().generation != key.0 {
            return Err(AppError::SnapshotStale);
        }
        Ok(Some(report.clone()))
    }

    fn store_topology_cache(
        &self,
        key: (Generation, usize, usize),
        report: &tb_cognition::TopologyReport,
    ) -> Result<(), AppError> {
        let Ok(mut guard) = self.topology_cache.lock() else {
            if self.snapshot.load().generation != key.0 {
                return Err(AppError::SnapshotStale);
            }
            return Ok(());
        };
        if self.snapshot.load().generation != key.0 {
            return Err(AppError::SnapshotStale);
        }
        if !guard
            .as_ref()
            .is_some_and(|(cached_gen, _, _, _)| *cached_gen > key.0)
        {
            *guard = Some((key.0, key.1, key.2, report.clone()));
        }
        Ok(())
    }

    /// `tb_analyze_topology`: generation-fenced Brandes, Gateways, Leiden+NMI+Null, Callon, Peel.
    pub fn analyze_topology(&self, peel_top_k: usize, limit: usize) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let key = (snap.generation, peel_top_k.clamp(1, 20), limit.clamp(1, 30));
        if let Some(report) = self.lookup_topology_cache(key)? {
            return Ok(json!({
                "analyze_topology": report,
                "generation": key.0.0,
                "cached": true,
            }));
        }
        let report = run_topology(&snap.graph, key.1, key.2);
        self.store_topology_cache(key, &report)?;
        Ok(json!({
            "analyze_topology": report,
            "generation": key.0.0,
            "cached": false,
        }))
    }

    /// Atomic single-snapshot `2brain analyze` read verb combining `analyze_topology` (with
    /// exact unclamped CLI `peel_top_k`/`limit`) and `detect_structural_gaps` (without
    /// Negative Memory suppression) under one `Generation` fence (Rule #9 / Rule #31).
    pub fn cli_analyze(&self, peel_top_k: usize, limit: usize) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let gen_before = snap.generation;
        let cached_topo = if let Ok(guard) = self.topology_cache.lock()
            && let Some((g, pk, lim, report)) = guard.as_ref()
            && *g == gen_before
            && *pk == peel_top_k
            && *lim == limit
        {
            Some(report.clone())
        } else {
            None
        };
        let topo = match cached_topo {
            Some(report) => report,
            None => {
                let report = run_topology(&snap.graph, peel_top_k, limit);
                if let Ok(mut guard) = self.topology_cache.lock()
                    && self.snapshot.load().generation == gen_before
                    && !guard
                        .as_ref()
                        .is_some_and(|(cached_gen, _, _, _)| *cached_gen > gen_before)
                {
                    *guard = Some((gen_before, peel_top_k, limit, report.clone()));
                }
                report
            }
        };
        let gaps = tb_cognition::detect_structural_gaps(
            &snap.graph,
            &snap.search,
            snap.files.iter().map(|(loc, f)| (loc, f.body())),
            &HashSet::new(),
            limit,
        );
        if self.snapshot.load().generation != gen_before {
            return Err(AppError::SnapshotStale);
        }
        Ok(json!({
            "topology": topo,
            "gaps": gaps,
            "generation": gen_before.0,
        }))
    }

    /// `tb_detect_gaps`: Dual-Layer Link ⊕ Rare-IDF Discrepancy with Anti-Tautology, Negative Memory,
    /// `U7/R11` hypothesis cause envelopes, and `R12/AE12` evidence-fingerprint reopening.
    pub fn detect_gaps(
        &self,
        suppressed_question_ids: &HashSet<String>,
        limit: usize,
    ) -> Result<Value, AppError> {
        self.detect_gaps_with_options(
            suppressed_question_ids,
            limit,
            false,
            tb_cognition::DEFAULT_MAX_DF,
            tb_cognition::DEFAULT_MIN_GRAPH_DISTANCE,
        )
    }

    /// `tb_detect_gaps` with optional additive offline unlinked-mention detection (`ADR-0011`).
    ///
    /// When `include_mentions == false`, returns the exact legacy payload
    /// `{ "detect_gaps": report, "generation": gen }`.
    /// When `include_mentions == true`, attaches generation-fenced `"unlinked_mentions"` alongside
    /// `"detect_gaps"` using the same snapshot and Negative Memory decisions.
    pub fn detect_gaps_with_options(
        &self,
        suppressed_question_ids: &HashSet<String>,
        limit: usize,
        include_mentions: bool,
        mention_max_df: usize,
        mention_min_distance: usize,
    ) -> Result<Value, AppError> {
        self.detect_gaps_full(&DetectGapsOptions {
            suppressed_question_ids,
            limit,
            include_mentions,
            mention_max_df,
            mention_min_distance,
            include_cluster_gaps: false,
            repo_filter: None,
        })
    }

    /// Full `tb_detect_gaps` supporting optional `unlinked_mentions` (`ADR-0011`) and
    /// optional `cluster_gaps` (`ADR-0014` Wave 44).
    pub fn detect_gaps_full(&self, opts: &DetectGapsOptions<'_>) -> Result<Value, AppError> {
        let clamped_limit = opts.limit.clamp(1, 30);
        let mention_cfg = build_mention_config_if_enabled(opts, clamped_limit)?;
        let snap = self.snapshot();
        let gen_before = snap.generation;
        let prior_decisions = self.load_latest_question_decisions()?;
        let doc_digests: BTreeMap<Locator, String> = snap
            .files
            .iter()
            .filter(|(loc, _)| opts.repo_filter.is_none_or(|r| loc.repo == r))
            .map(|(loc, f)| (loc.clone(), f.sha256.to_hex()))
            .collect();
        let report = tb_cognition::detect_structural_gaps_with_evidence_scoped(
            &snap.graph,
            &snap.search,
            snap.files
                .iter()
                .filter(|(loc, _)| opts.repo_filter.is_none_or(|r| loc.repo == r))
                .map(|(loc, f)| (loc, f.body())),
            &doc_digests,
            opts.suppressed_question_ids,
            &prior_decisions,
            (opts.repo_filter, clamped_limit),
        );
        let mentions_report = mention_cfg
            .as_ref()
            .map(|cfg| {
                detect_unlinked_mentions_in_snapshot(
                    &snap,
                    cfg,
                    opts.suppressed_question_ids,
                    &prior_decisions,
                )
            })
            .transpose()?;
        let cluster_gaps = opts
            .include_cluster_gaps
            .then(|| detect_cluster_gaps(&snap.graph, opts.repo_filter, clamped_limit));
        if self.snapshot.load().generation != gen_before {
            return Err(AppError::SnapshotStale);
        }
        let mut obj = serde_json::Map::new();
        obj.insert("detect_gaps".into(), json!(report));
        if let Some(um) = mentions_report {
            obj.insert("unlinked_mentions".into(), json!(um));
        }
        if let Some(cg) = cluster_gaps {
            obj.insert("cluster_gaps".into(), json!(cg));
        }
        obj.insert("generation".into(), json!(gen_before.0));
        Ok(Value::Object(obj))
    }

    /// Detect offline hypothesis-only unlinked prose mentions (`ADR-0011`, generation-fenced)
    /// returning the typed [`tb_cognition::UnlinkedMentionReport`].
    pub fn detect_unlinked_mentions_report(
        &self,
        config: &tb_cognition::UnlinkedMentionConfig,
        suppressed_question_ids: &HashSet<String>,
    ) -> Result<(tb_cognition::UnlinkedMentionReport, Generation), AppError> {
        config.validate().map_err(AppError::InvalidArguments)?;
        let snap = self.snapshot();
        let gen_before = snap.generation;
        let prior_decisions = self.load_latest_question_decisions()?;
        let report = detect_unlinked_mentions_in_snapshot(
            &snap,
            config,
            suppressed_question_ids,
            &prior_decisions,
        )?;
        if self.snapshot.load().generation != gen_before {
            return Err(AppError::SnapshotStale);
        }
        Ok((report, gen_before))
    }

    /// Detect offline hypothesis-only unlinked prose mentions (`ADR-0011`, generation-fenced).
    pub fn detect_unlinked_mentions(
        &self,
        config: &tb_cognition::UnlinkedMentionConfig,
        suppressed_question_ids: &HashSet<String>,
    ) -> Result<Value, AppError> {
        let (report, gen_before) =
            self.detect_unlinked_mentions_report(config, suppressed_question_ids)?;
        Ok(json!({
            "unlinked_mentions": report,
            "generation": gen_before.0,
        }))
    }

    /// `tb_audit_bias`: deterministic source-cluster coverage vs blind spots for a draft answer.
    pub fn audit_bias(&self, locators: &[Locator], response_text: &str) -> Result<Value, AppError> {
        self.audit_bias_with_options(locators, response_text, false)
    }

    /// `tb_audit_bias` with optional ephemeral 4-token co-occurrence reasoning steering
    /// (`optimize_reasoning`, zero CSR mutation).
    pub fn audit_bias_with_options(
        &self,
        locators: &[Locator],
        response_text: &str,
        optimize: bool,
    ) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let gen_before = snap.generation;
        let sources: Vec<(&Locator, &str)> = locators
            .iter()
            .filter_map(|loc| snap.files.get(loc).map(|f| (&f.locator, f.body())))
            .collect();
        let report = run_bias_audit(sources.iter().copied(), response_text);
        let steering = optimize.then(|| optimize_reasoning(sources, response_text));
        if self.snapshot.load().generation != gen_before {
            return Err(AppError::SnapshotStale);
        }
        let mut obj = serde_json::Map::new();
        obj.insert("audit_bias".into(), json!(report));
        if let Some(rs) = steering {
            obj.insert("reasoning_steering".into(), json!(rs));
        }
        obj.insert("generation".into(), json!(gen_before.0));
        Ok(Value::Object(obj))
    }

    /// `tb_audit_contradictions`: pure-domain D03 Claim Layer + R14 Temporal Validity +
    /// Polysingularity Contradiction Audit (preserves both poles).
    pub fn audit_contradictions(
        &self,
        as_of: Option<&str>,
        limit: usize,
    ) -> Result<Value, AppError> {
        // Fail closed on malformed `as_of` dates instead of silently disabling temporal checks (B4).
        let validated_as_of = match as_of {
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
        let snap = self.snapshot();
        let gen_before = snap.generation;
        let claims = extract_claims(&snap);
        let report = run_contradictions(&claims, validated_as_of, limit);
        if self.snapshot.load().generation != gen_before {
            return Err(AppError::SnapshotStale);
        }
        Ok(json!({
            "audit_contradictions": report,
            "generation": gen_before.0,
        }))
    }

    /// `tb_fragility_report`: Hub Fragility & Overloaded MOC `map + satellite` Split Analysis.
    pub fn fragility_report(&self, limit: usize) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let gen_before = snap.generation;
        let kinds: BTreeMap<Locator, Option<String>> = snap
            .files
            .iter()
            .map(|(loc, f)| (loc.clone(), f.declared_type.clone()))
            .collect();
        let report = run_fragility(&snap.graph, &kinds, limit);
        if self.snapshot.load().generation != gen_before {
            return Err(AppError::SnapshotStale);
        }
        Ok(json!({
            "fragility_report": report,
            "generation": gen_before.0,
        }))
    }

    /// `tb_blast_radius`: Epistemic Blast Radius (`LowerBound=true` forbids `RiskLevel::Low`),
    /// strictly scoped to `repo_filter` when provided (Rule #18).
    pub fn blast_radius(
        &self,
        target: &Locator,
        max_hops: usize,
        repo_filter: Option<&str>,
        limit: usize,
    ) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let gen_before = snap.generation;
        let (broken_refs, ambiguous_stems, _) = snapshot_link_health_counts(&snap, repo_filter);
        let report = compute_blast_radius(
            &snap.graph,
            target,
            max_hops,
            broken_refs,
            ambiguous_stems,
            repo_filter,
            limit.clamp(1, 200),
        );
        if self.snapshot.load().generation != gen_before {
            return Err(AppError::SnapshotStale);
        }
        Ok(json!({
            "blast_radius": report,
            "generation": gen_before.0,
        }))
    }

    /// `tb_health_grade`: Multi-axis Vault Health Grade (`A`–`F`, Gini degree inequality,
    /// K-Core depth, HITS canonical authorities, and missing-axis re-normalization),
    /// strictly scoped to `repo_filter` when provided (Rule #18).
    pub fn health_grade(&self, repo_filter: Option<&str>) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let gen_before = snap.generation;
        let report = compute_snapshot_health(&snap, repo_filter);
        if self.snapshot.load().generation != gen_before {
            return Err(AppError::SnapshotStale);
        }
        Ok(json!({
            "health_grade": report,
            "generation": gen_before.0,
        }))
    }

    /// `tb_surprising_connections`: surface unexpected rare cross-community bridges and
    /// low-degree 2-hop mediators (`2brain.surprising/v1`), strictly repo-scoped (Rule #18)
    /// and protected by the Generation release fence (Rule #9).
    pub fn surprising_connections(
        &self,
        repo_filter: Option<&str>,
        limit: usize,
    ) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let gen_before = snap.generation;
        let comms = self.community_map_cached(&snap, repo_filter);
        let report = tb_cognition::find_surprising_connections_scoped(
            &snap.graph,
            &comms,
            repo_filter,
            limit.clamp(1, 200),
        );
        if self.snapshot.load().generation != gen_before {
            return Err(AppError::SnapshotStale);
        }
        Ok(json!({
            "surprising_connections": report,
            "generation": gen_before.0,
        }))
    }

    /// `tb_diff_graphs`: structural & topological Difference Graph (`G(T1) -> G(T2)`)
    /// plus Change-Driven Decay candidates (never decays durable types by age alone).
    pub fn diff_graphs(
        &self,
        from_ref: &str,
        to_ref: Option<&str>,
        repo: Option<&str>,
        limit: usize,
    ) -> Result<Value, AppError> {
        let repo_name = repo
            .map(str::to_owned)
            .or_else(|| self.snapshot().members.keys().next().cloned())
            .ok_or_else(|| AppError::NotFound("no workspace member".into()))?;
        let before_snap = self.store.load_snapshot_at_git_ref(&repo_name, from_ref)?;
        let before_meta = snapshot_node_meta(&before_snap);

        let (after_snap, gen_fence): (Arc<VaultSnapshot>, Option<Generation>) = match to_ref {
            Some(r) => (
                Arc::new(self.store.load_snapshot_at_git_ref(&repo_name, r)?),
                None,
            ),
            None => {
                let s = self.snapshot();
                let g = s.generation;
                (s, Some(g))
            }
        };
        let after_meta = snapshot_node_meta(&after_snap);
        let report = run_diff(
            &before_snap.graph,
            &before_meta,
            &after_snap.graph,
            &after_meta,
            limit,
        );
        if let Some(g) = gen_fence
            && self.snapshot.load().generation != g
        {
            return Err(AppError::SnapshotStale);
        }
        Ok(json!({
            "diff_graphs": report,
            "from_ref": from_ref,
            "to_ref": to_ref.unwrap_or("WORKING_TREE"),
            "generation": gen_fence.map(|g| g.0),
        }))
    }

    /// `tb_record_decision`: persist a `D07`/`D11` review decision (Negative Memory) and
    /// invalidate cached orient hints so dismissed questions disappear immediately.
    pub fn record_decision(
        &self,
        id: &str,
        target_kind: &str,
        decision: &str,
        rationale: &str,
        principal: Option<&str>,
    ) -> Result<Value, AppError> {
        self.record_decision_full(id, target_kind, decision, rationale, principal, None, None)
    }

    /// `tb_record_decision` carrying an optional content-bound `evidence_fingerprint` (`R12`/`AE12`).
    pub fn record_decision_with_evidence(
        &self,
        id: &str,
        target_kind: &str,
        decision: &str,
        rationale: &str,
        principal: Option<&str>,
        evidence_fingerprint: Option<&str>,
    ) -> Result<Value, AppError> {
        self.record_decision_full(
            id,
            target_kind,
            decision,
            rationale,
            principal,
            evidence_fingerprint,
            None,
        )
    }

    /// Full `tb_record_decision` supporting `accept | dismiss | defer | keep_separate`,
    /// optional `evidence_fingerprint`, and optional `wording_revision: Option<u32>` (`R12`).
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors all explicit D11/R12 review decision fields cleanly"
    )]
    pub fn record_decision_full(
        &self,
        id: &str,
        target_kind: &str,
        decision: &str,
        rationale: &str,
        principal: Option<&str>,
        evidence_fingerprint: Option<&str>,
        wording_revision: Option<u32>,
    ) -> Result<Value, AppError> {
        let id = id.trim();
        if id.is_empty() || id.len() > 128 {
            return Err(AppError::InvalidArguments(
                "decision 'id' must be 1..=128 characters".into(),
            ));
        }
        let evidence_fp = validate_evidence_fingerprint(evidence_fingerprint)?;
        let (target_kind, decision) = parse_decision_kind_and_action(target_kind, decision)?;
        let unix_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let rec = ReviewDecision {
            id: id.to_owned(),
            target_kind: target_kind.to_owned(),
            decision: decision.to_owned(),
            rationale: rationale.trim().to_owned(),
            decided_at: format!("unix:{unix_secs}"),
            principal: principal.map(str::to_owned),
            evidence_fingerprint: evidence_fp,
            wording_revision,
        };
        let saved = self.store.record_review_decision(rec)?;
        if let Ok(mut guard) = self.orient_cache.lock() {
            *guard = None;
        }
        Ok(json!({ "record_decision": saved }))
    }

    /// `tb_list_decisions`: list persisted `D07`/`D11` review decisions (latest per id).
    pub fn list_decisions(&self, target_kind: Option<&str>) -> Result<Value, AppError> {
        let all = self.store.load_review_decisions()?;
        let mut latest: BTreeMap<(String, String), ReviewDecision> = BTreeMap::new();
        for d in all {
            if let Some(tk) = target_kind
                && !d.target_kind.eq_ignore_ascii_case(tk)
            {
                continue;
            }
            latest.insert((d.target_kind.clone(), d.id.clone()), d);
        }
        let items: Vec<ReviewDecision> = latest.into_values().collect();
        Ok(json!({
            "list_decisions": {
                "count": items.len(),
                "decisions": items,
            }
        }))
    }
}

fn build_mention_config_if_enabled(
    opts: &DetectGapsOptions<'_>,
    clamped_limit: usize,
) -> Result<Option<tb_cognition::UnlinkedMentionConfig>, AppError> {
    if !opts.include_mentions {
        return Ok(None);
    }
    if !(1..=1000).contains(&opts.mention_max_df) {
        return Err(AppError::InvalidArguments(format!(
            "'mention_max_df' must be in 1..=1000 (got {})",
            opts.mention_max_df
        )));
    }
    if !(1..=10).contains(&opts.mention_min_distance) {
        return Err(AppError::InvalidArguments(format!(
            "'mention_min_distance' must be in 1..=10 (got {})",
            opts.mention_min_distance
        )));
    }
    Ok(Some(tb_cognition::UnlinkedMentionConfig {
        repo_filter: opts.repo_filter.map(str::to_owned),
        max_df: opts.mention_max_df,
        min_graph_distance: opts.mention_min_distance,
        limit: clamped_limit,
        exclude_prefixes: tb_cognition::DEFAULT_MENTION_EXCLUDE_PREFIXES
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
    }))
}

fn validate_evidence_fingerprint(raw: Option<&str>) -> Result<Option<String>, AppError> {
    match raw {
        None => Ok(None),
        Some(v) => {
            let trimmed = v.trim();
            if trimmed.len() != 16 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(AppError::InvalidArguments(format!(
                    "decision 'evidence_fingerprint' must be a 16-hex digest (got '{v}')"
                )));
            }
            Ok(Some(trimmed.to_ascii_lowercase()))
        }
    }
}

fn parse_decision_kind_and_action(
    target_kind: &str,
    decision: &str,
) -> Result<(&'static str, &'static str), AppError> {
    let kind = match target_kind.trim().to_ascii_lowercase().as_str() {
        "question" => "question",
        "conflict" => "conflict",
        "actualization" => "actualization",
        "note" => "note",
        other => {
            return Err(AppError::InvalidArguments(format!(
                "invalid target_kind '{other}': expected 'question', 'conflict', 'actualization', or 'note'"
            )));
        }
    };
    let act = match decision.trim().to_ascii_lowercase().as_str() {
        "accept" => "accept",
        "dismiss" => "dismiss",
        "defer" => "defer",
        "keep_separate" => "keep_separate",
        other => {
            return Err(AppError::InvalidArguments(format!(
                "invalid decision '{other}': expected 'accept', 'dismiss', 'defer', or 'keep_separate'"
            )));
        }
    };
    Ok((kind, act))
}

fn extract_note_title_for_mentions(file: &IndexedFile) -> Option<String> {
    if let Some(ref fm) = file.doc.frontmatter
        && let Some(t) = fm.get("title").and_then(FrontmatterValue::as_str)
    {
        let trimmed = t.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    let body = file.body();
    for (s, e) in tb_syntax::extract_prose_spans(body) {
        let Some(slice) = body.get(s..e) else {
            continue;
        };
        for line in slice.lines() {
            let t = line.trim();
            if let Some(h) = t.strip_prefix("# ") {
                let trimmed = h.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
        }
    }
    None
}

fn extract_note_aliases_for_mentions(file: &IndexedFile) -> Vec<String> {
    let Some(ref fm) = file.doc.frontmatter else {
        return Vec::new();
    };
    match fm.get("aliases") {
        Some(FrontmatterValue::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                Vec::new()
            } else {
                vec![t.to_owned()]
            }
        }
        Some(FrontmatterValue::Seq(seq)) => seq
            .iter()
            .filter_map(FrontmatterValue::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

/// Run the pure-domain offline unlinked-mention detector (`ADR-0011`) over a [`VaultSnapshot`].
pub fn detect_unlinked_mentions_in_snapshot(
    snap: &VaultSnapshot,
    config: &tb_cognition::UnlinkedMentionConfig,
    caller_suppressed_ids: &HashSet<String>,
    prior_decisions: &BTreeMap<String, (String, Option<String>)>,
) -> Result<tb_cognition::UnlinkedMentionReport, AppError> {
    struct OwnedMentionRow<'a> {
        locator: &'a Locator,
        title: Option<String>,
        aliases: Vec<String>,
        body: &'a str,
        digest: String,
    }
    let rows: Vec<OwnedMentionRow<'_>> = snap
        .files
        .iter()
        .map(|(loc, file)| OwnedMentionRow {
            locator: loc,
            title: extract_note_title_for_mentions(file),
            aliases: extract_note_aliases_for_mentions(file),
            body: file.body(),
            digest: file.sha256.to_hex(),
        })
        .collect();
    let borrowed: Vec<tb_cognition::MentionNote<'_>> = rows
        .iter()
        .map(|r| tb_cognition::MentionNote {
            locator: r.locator,
            title: r.title.as_deref(),
            aliases: &r.aliases,
            body: r.body,
            content_digest: &r.digest,
        })
        .collect();
    tb_cognition::detect_unlinked_mentions(
        &snap.graph,
        borrowed,
        config,
        caller_suppressed_ids,
        prior_decisions,
    )
    .map_err(AppError::InvalidArguments)
}

/// Extract per-node metadata + SHA-256 revision for Difference Graph & Change-Driven Decay.
#[must_use]
pub fn snapshot_node_meta(snap: &VaultSnapshot) -> Vec<SnapshotNodeMeta> {
    snap.files
        .values()
        .map(|f| SnapshotNodeMeta {
            locator: f.locator.clone(),
            sha256: f.sha256.to_hex(),
            kind: f.declared_type.clone(),
            status: f
                .doc
                .frontmatter
                .as_ref()
                .and_then(|fm| fm.get("status"))
                .and_then(fm_as_str)
                .map(str::to_owned),
        })
        .collect()
}

/// Extract normalized `D03`/`R14` [`ClaimRecord`]s from a [`VaultSnapshot`].
#[must_use]
pub fn extract_claims(snap: &VaultSnapshot) -> Vec<ClaimRecord> {
    extract_claims_scoped(snap, None)
}

/// Extract normalized claims from `snap`, strictly confined to `repo_filter` BEFORE
/// resolving `supersedes`/`conflicts_with` and evaluating `is_claim_relevant` (Rule #18).
pub fn extract_claims_scoped(snap: &VaultSnapshot, repo_filter: Option<&str>) -> Vec<ClaimRecord> {
    let mut claims = Vec::new();
    for f in snap.files.values() {
        if let Some(allowed) = repo_filter
            && f.locator.repo != allowed
        {
            continue;
        }
        let fm = f.doc.frontmatter.as_ref();
        let kind = f.declared_type.clone().or_else(|| {
            fm.and_then(|m| m.get("kind"))
                .and_then(fm_as_str)
                .map(str::to_owned)
        });
        let status = fm
            .and_then(|m| m.get("status"))
            .and_then(fm_as_str)
            .map(str::to_owned);
        let raw_polarity = fm.and_then(|m| m.get("polarity")).and_then(fm_as_str);
        let raw_modality = fm
            .and_then(|m| m.get("modality"))
            .and_then(fm_as_str)
            .or(kind.as_deref());
        let claim_key = fm
            .and_then(|m| m.get("claim_key").or_else(|| m.get("subject")))
            .and_then(fm_as_str)
            .map(str::to_owned);
        let valid_from = fm
            .and_then(|m| {
                m.get("valid_from").and_then(fm_as_str).or_else(|| {
                    if let Some(FrontmatterValue::Map(vt)) = m.get("valid_time") {
                        vt.get("from").and_then(fm_as_str)
                    } else {
                        None
                    }
                })
            })
            .map(str::to_owned);
        let valid_to = fm
            .and_then(|m| {
                m.get("valid_to").and_then(fm_as_str).or_else(|| {
                    if let Some(FrontmatterValue::Map(vt)) = m.get("valid_time") {
                        vt.get("to").and_then(fm_as_str)
                    } else {
                        None
                    }
                })
            })
            .map(str::to_owned);
        let observed_at = fm
            .and_then(|m| {
                m.get("observed_at")
                    .or_else(|| m.get("observed_time"))
                    .or_else(|| m.get("known_time"))
            })
            .and_then(fm_as_str)
            .map(str::to_owned);
        let origin = fm
            .and_then(|m| {
                m.get("origin")
                    .or_else(|| m.get("source_origin"))
                    .or_else(|| m.get("source_family"))
                    .or_else(|| m.get("source"))
            })
            .and_then(fm_as_str)
            .map(str::to_owned);

        let mut ambiguous_references = Vec::new();
        let mut supersedes = fm
            .and_then(|m| m.get("supersedes"))
            .map(|v| {
                resolve_fm_targets(
                    snap,
                    &f.locator.repo,
                    "supersedes",
                    v,
                    &mut ambiguous_references,
                )
            })
            .unwrap_or_default();
        let mut conflicts_with = fm
            .and_then(|m| m.get("conflicts_with"))
            .map(|v| {
                resolve_fm_targets(
                    snap,
                    &f.locator.repo,
                    "conflicts_with",
                    v,
                    &mut ambiguous_references,
                )
            })
            .unwrap_or_default();
        if let Some(allowed) = repo_filter {
            supersedes.retain(|l| l.repo == allowed);
            conflicts_with.retain(|l| l.repo == allowed);
            for amb in &mut ambiguous_references {
                amb.candidates.retain(|l| l.repo == allowed);
            }
            ambiguous_references.retain(|amb| !amb.candidates.is_empty());
        }

        let relevant = is_claim_relevant(
            kind.as_deref(),
            raw_polarity.is_some(),
            valid_from.is_some() || valid_to.is_some() || observed_at.is_some(),
            !supersedes.is_empty()
                || !conflicts_with.is_empty()
                || !ambiguous_references.is_empty(),
        );
        if !relevant {
            continue;
        }

        let polarity = Polarity::parse(raw_polarity);
        let modality = Modality::parse(raw_modality);

        claims.push(ClaimRecord {
            locator: f.locator.clone(),
            sha256: f.sha256.to_hex(),
            kind,
            status,
            claim_key,
            polarity,
            modality,
            valid_from,
            valid_to,
            observed_at,
            origin,
            supersedes,
            conflicts_with,
            ambiguous_references,
            summary: f.description.clone(),
        });
    }
    claims
}

fn fm_as_str(v: &FrontmatterValue) -> Option<&str> {
    match v {
        FrontmatterValue::String(s) => Some(s.as_str()),
        _ => None,
    }
}

fn resolve_fm_targets(
    snap: &VaultSnapshot,
    default_repo: &str,
    field: &str,
    val: &FrontmatterValue,
    ambiguous_out: &mut Vec<AmbiguousClaimRef>,
) -> Vec<Locator> {
    let mut raw_strings = Vec::new();
    match val {
        FrontmatterValue::String(s) => raw_strings.push(s.as_str()),
        FrontmatterValue::Seq(items) => {
            for item in items {
                if let FrontmatterValue::String(s) = item {
                    raw_strings.push(s.as_str());
                }
            }
        }
        _ => {}
    }
    let mut out = Vec::new();
    for raw in raw_strings {
        let cleaned = raw
            .trim()
            .trim_start_matches("[[")
            .trim_end_matches("]]")
            .split('|')
            .next()
            .unwrap_or("")
            .split('#')
            .next()
            .unwrap_or("")
            .trim();
        if cleaned.is_empty() {
            continue;
        }
        let (target_repo, target_path) = if let Some((t, r)) = cleaned.split_once("::") {
            (r.trim(), t.trim())
        } else {
            (default_repo, cleaned)
        };
        if let Some(loc) = snap
            .path_index
            .get(&(target_repo.to_owned(), target_path.to_owned()))
        {
            out.push(loc.clone());
        } else if let Some(matches) = snap
            .stem_index
            .get(&(target_repo.to_owned(), target_path.to_owned()))
        {
            if matches.len() == 1 {
                out.push(matches[0].clone());
            } else if matches.len() > 1 {
                ambiguous_out.push(AmbiguousClaimRef {
                    field: field.to_owned(),
                    raw_target: cleaned.to_owned(),
                    candidates: matches.clone(),
                });
            }
        } else if let Ok(loc) = Locator::new(target_repo, target_path) {
            out.push(loc);
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Count `(broken_links, ambiguous_links, total_resolved_links)` strictly within `repo_filter`.
///
/// Uses [`VaultSnapshot::resolve_link`] directly (never relying on diagnostic presence) and
/// skips cross-repo links targeting repositories outside `repo_filter` so revoked repositories
/// can never be probed as an existence oracle (Rule #18).
#[must_use]
pub fn snapshot_link_health_counts(
    snap: &VaultSnapshot,
    repo_filter: Option<&str>,
) -> (usize, usize, usize) {
    let mut resolved = 0usize;
    let mut ambiguous = 0usize;
    let mut broken = 0usize;
    for (loc, file) in &snap.files {
        if let Some(allowed) = repo_filter
            && loc.repo != allowed
        {
            continue;
        }
        for link in &file.doc.wikilinks {
            let target_repo = link.repo.as_deref().unwrap_or(loc.repo.as_str());
            if let Some(allowed) = repo_filter
                && target_repo != allowed
            {
                // Rule #18: never probe out-of-scope or revoked repositories.
                continue;
            }
            match snap.resolve_link(&loc.repo, &link.target, link.repo.as_deref()) {
                LinkResolution::Resolved(_) => resolved = resolved.saturating_add(1),
                LinkResolution::Ambiguous(_) => ambiguous = ambiguous.saturating_add(1),
                LinkResolution::Unresolved => broken = broken.saturating_add(1),
            }
        }
    }
    (broken, ambiguous, resolved)
}

fn is_degraded_freshness_label(val: &str) -> bool {
    matches!(
        val.trim().to_ascii_lowercase().as_str(),
        "stale" | "superseded" | "deprecated" | "archived" | "rejected"
    )
}

/// Compute a transparent multi-axis [`tb_cognition::VaultHealthReport`] over `snap`,
/// strictly confined to `repo_filter` when provided.
#[must_use]
pub fn compute_snapshot_health(
    snap: &VaultSnapshot,
    repo_filter: Option<&str>,
) -> tb_cognition::VaultHealthReport {
    let (broken_links, ambiguous_links, total_resolved_links) =
        snapshot_link_health_counts(snap, repo_filter);
    let schema_errors = snap
        .diagnostics
        .iter()
        .filter(|d| {
            repo_filter.is_none_or(|allowed| d.repo == allowed)
                && d.severity == tb_schema::Severity::Error
                && !matches!(
                    d.code.as_str(),
                    "unresolved-link" | "ambiguous-link" | "unresolved-qualified-link"
                )
        })
        .count();

    let mut notes_with_freshness = 0usize;
    let mut stale_or_superseded_notes = 0usize;
    for (loc, file) in &snap.files {
        if let Some(allowed) = repo_filter
            && loc.repo != allowed
        {
            continue;
        }
        if let Some(fm) = file.doc.frontmatter.as_ref() {
            let status = search_doc::frontmatter_str(fm, &["status"]);
            let freshness = search_doc::frontmatter_str(fm, &["freshness"]);
            if status.is_some() || freshness.is_some() {
                notes_with_freshness += 1;
                if status.is_some_and(is_degraded_freshness_label)
                    || freshness.is_some_and(is_degraded_freshness_label)
                {
                    stale_or_superseded_notes += 1;
                }
            }
        }
    }

    let input = VaultHealthInput {
        broken_links,
        ambiguous_links,
        total_resolved_links,
        schema_errors,
        notes_with_freshness,
        stale_or_superseded_notes,
    };
    compute_health_grade(&snap.graph, &input, repo_filter)
}

fn append_wakeup_hubs_and_diags(
    md: &mut String,
    hubs: &[tb_graph::HubRow],
    hubs_total: usize,
    scoped_diags: &[&Diagnostic],
) {
    if !hubs.is_empty() {
        md.push_str("\n## Top Hubs\n");
        for h in hubs.iter().take(5) {
            let _ = std::fmt::Write::write_fmt(
                md,
                format_args!(
                    "- `{}` (in: {}, structural: {}, nav: {})\n",
                    h.locator.path, h.inbound_total, h.inbound_structural, h.inbound_navigational
                ),
            );
        }
        if hubs_total > hubs.len() {
            let rem = hubs_total - hubs.len();
            let _ = std::fmt::Write::write_fmt(md, format_args!("- _… +{rem} more hub(s)_\n"));
        }
    }
    if !scoped_diags.is_empty() {
        md.push_str("\n## Attention (Diagnostics)\n");
        for d in scoped_diags.iter().take(5) {
            let _ = std::fmt::Write::write_fmt(
                md,
                format_args!("- [{}] `{}`: {}\n", d.code, d.path, d.message),
            );
        }
        if scoped_diags.len() > 5 {
            let rem = scoped_diags.len() - 5;
            let _ = std::fmt::Write::write_fmt(
                md,
                format_args!("- _… +{rem} more diagnostic(s); run `2brain doctor`_\n"),
            );
        }
    }
}

fn append_wakeup_review_decisions<W: WorkspaceStore>(
    md: &mut String,
    store: &W,
    repo_filter: Option<&str>,
) -> (usize, usize) {
    // Rule #18 / Rule #30: omit workspace-wide review-decisions.jsonl under repo_filter.
    if repo_filter.is_some() {
        return (0, 0);
    }
    let Ok(decisions) = store.load_review_decisions() else {
        return (0, 0);
    };
    if decisions.is_empty() {
        return (0, 0);
    }
    let mut latest: BTreeMap<(String, String), ReviewDecision> = BTreeMap::new();
    for d in decisions {
        latest.insert((d.target_kind.clone(), d.id.clone()), d);
    }
    let total = latest.len();
    let shown = total.min(3);
    let _ =
        std::fmt::Write::write_fmt(md, format_args!("\n## Review Decisions ({total} active)\n"));
    for d in latest.values().take(3) {
        let brief: String = if d.rationale.chars().count() > 80 {
            let mut s: String = d.rationale.chars().take(79).collect();
            s.push('…');
            s
        } else {
            d.rationale.clone()
        };
        let _ = std::fmt::Write::write_fmt(
            md,
            format_args!(
                "- [{}] `{}` -> {}: {}\n",
                d.target_kind, d.id, d.decision, brief
            ),
        );
    }
    if total > shown {
        let rem = total - shown;
        let _ = std::fmt::Write::write_fmt(
            md,
            format_args!("- _… +{rem} more active review decision(s)_\n"),
        );
    }
    (shown, total)
}
