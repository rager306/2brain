//! Uniform read/mutation verb dispatcher ([`AppDispatcher`]) shared by in-process
//! [`App`] and remote Unix-socket `tb-ipc` clients.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use serde_json::{Value, json};
use tb_contracts::Locator;

use crate::{
    ActualizationOptions, App, AppError, BlockTarget, CLI_IPC_PROTOCOL_VERSION, ContentQuery,
    ContextOptions, ContextStrategy, DetectGapsOptions, DoctorOptions, IdempotentOutcome,
    ProcedureSpec, PromoteSource, TaskNextStepOptions, VaultSnapshot, WorkspaceMemberAction,
    WorkspaceStore, evaluate_task_next_step, filter_governance_tasks, validate_member_role,
    validate_slug,
};

/// Uniform command dispatcher shared by in-process [`App<W>`] and remote Unix-socket `tb-ipc` clients.
pub trait AppDispatcher: Send + Sync {
    fn call_read(
        &self,
        verb: &str,
        args: &serde_json::Map<String, Value>,
    ) -> Result<Value, AppError>;

    fn call_mutation(
        &self,
        verb: &str,
        args: &serde_json::Map<String, Value>,
    ) -> Result<IdempotentOutcome, AppError>;

    fn local_snapshot(&self) -> Option<Arc<VaultSnapshot>> {
        None
    }
}

impl<W: WorkspaceStore + 'static> App<W> {
    pub(crate) fn default_repo_name(&self) -> Option<String> {
        self.snapshot().members.keys().next().cloned()
    }

    pub(crate) fn parse_locator_arg(
        &self,
        args: &serde_json::Map<String, Value>,
    ) -> Result<Locator, AppError> {
        let repo = args
            .get("repo")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| self.default_repo_name())
            .ok_or_else(|| AppError::InvalidArguments("'repo' is required".into()))?;
        let path = args
            .get("path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::InvalidArguments("'path' is required".into()))?;
        Locator::new(repo, path).map_err(|e| AppError::InvalidArguments(e.to_string()))
    }
}

fn dispatch_actualization_queue<W: WorkspaceStore + 'static>(
    app: &App<W>,
    args: &serde_json::Map<String, Value>,
) -> Result<Value, AppError> {
    let opt_str = |k: &str| {
        args.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(25);
    let hops = args
        .get("max_cascade_hops")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(2);
    let (report, gen_before) = app.actualization_queue(ActualizationOptions {
        repo_filter: opt_str("repo"),
        as_of: opt_str("as_of"),
        from_ref: opt_str("from_ref"),
        limit,
        max_cascade_hops: hops,
    })?;
    Ok(json!({
        "actualization": report,
        "generation": gen_before.0,
    }))
}

fn dispatch_detect_gaps<W: WorkspaceStore + 'static>(
    app: &App<W>,
    args: &serde_json::Map<String, Value>,
) -> Result<Value, AppError> {
    let suppressed = string_set_arg(args, "suppressed_question_ids");
    let include_mentions = args
        .get("include_mentions")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let include_cluster_gaps = args
        .get("include_cluster_gaps")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mention_max_df = match args.get("mention_max_df") {
        None | Some(Value::Null) => tb_cognition::DEFAULT_MAX_DF,
        Some(v) => v.as_u64().map(|n| n as usize).ok_or_else(|| {
            AppError::InvalidArguments("'mention_max_df' must be an integer in 1..=1000".into())
        })?,
    };
    let mention_min_distance = match args.get("mention_min_distance") {
        None | Some(Value::Null) => tb_cognition::DEFAULT_MIN_GRAPH_DISTANCE,
        Some(v) => v.as_u64().map(|n| n as usize).ok_or_else(|| {
            AppError::InvalidArguments("'mention_min_distance' must be an integer in 1..=10".into())
        })?,
    };
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map_or(15, |n| n as usize);
    app.detect_gaps_full(&DetectGapsOptions {
        suppressed_question_ids: &suppressed,
        limit,
        include_mentions,
        mention_max_df,
        mention_min_distance,
        include_cluster_gaps,
        repo_filter: None,
    })
}

fn parse_source_locators(
    args: &serde_json::Map<String, Value>,
    default_repo: &str,
) -> Vec<Locator> {
    let Some(arr) = args.get("sources").and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(Value::as_object)
        .filter_map(|obj| {
            let path = obj.get("path").and_then(Value::as_str)?;
            let repo = obj
                .get("repo")
                .and_then(Value::as_str)
                .unwrap_or(default_repo);
            Locator::new(repo, path).ok()
        })
        .collect()
}

fn dispatch_audit_bias<W: WorkspaceStore + 'static>(
    app: &App<W>,
    args: &serde_json::Map<String, Value>,
) -> Result<Value, AppError> {
    let response_text = args
        .get("response_text")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::InvalidArguments("'response_text' is required".into()))?;
    let optimize = args
        .get("optimize_reasoning")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let default_repo = app.default_repo_name().unwrap_or_default();
    let locs = parse_source_locators(args, &default_repo);
    app.audit_bias_with_options(&locs, response_text, optimize)
}

impl<W: WorkspaceStore + 'static> AppDispatcher for App<W> {
    fn local_snapshot(&self) -> Option<Arc<VaultSnapshot>> {
        Some(self.snapshot())
    }

    fn call_read(
        &self,
        verb: &str,
        args: &serde_json::Map<String, Value>,
    ) -> Result<Value, AppError> {
        let opt_str = |k: &str| {
            args.get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        };
        let req_str = |k: &str| {
            opt_str(k).ok_or_else(|| AppError::InvalidArguments(format!("'{k}' is required")))
        };
        let opt_usize = |k: &str, default: usize| {
            args.get(k)
                .and_then(Value::as_u64)
                .map_or(default, |v| v as usize)
        };

        match verb {
            "overview" => Ok(self.overview(opt_str("repo"))),
            "members" => Ok(self.members()),
            "resolve_member" => Ok(self.resolve_member(req_str("path")?)),
            "top_level_dirs" => Ok(self.top_level_dirs(opt_str("repo"))),
            "files" => Ok(self.files(
                opt_str("repo"),
                opt_str("prefix"),
                opt_usize("limit", 50).clamp(1, 500),
                opt_usize("offset", 0),
            )),
            "content" => {
                let loc = self.parse_locator_arg(args)?;
                let at_commit = match args.get("at_commit") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) => {
                        if s.is_empty() {
                            return Err(AppError::InvalidArguments(
                                "'at_commit' must be a non-empty Git commit SHA or ref".into(),
                            ));
                        }
                        Some(s.clone())
                    }
                    Some(_) => {
                        return Err(AppError::InvalidArguments(
                            "'at_commit' must be a string".into(),
                        ));
                    }
                };
                let req = ContentQuery {
                    locator: loc,
                    offset_chars: opt_usize("offset_chars", 0),
                    max_chars: args
                        .get("max_chars")
                        .and_then(Value::as_u64)
                        .map(|n| n as usize),
                    expected_sha256: args
                        .get("expected")
                        .and_then(Value::as_object)
                        .and_then(|o| o.get("sha256"))
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    at_commit,
                };
                Ok(self.content(&req)?.payload)
            }
            "frontmatter" => self.frontmatter(&self.parse_locator_arg(args)?),
            "anchors" => self.anchors(&self.parse_locator_arg(args)?),
            "block_ids" => self.block_ids(&self.parse_locator_arg(args)?),
            "semantic_tokens" => self.semantic_tokens(&self.parse_locator_arg(args)?),
            "types" => Ok(self.types(opt_str("repo"))),
            "type" => {
                let repo = opt_str("repo")
                    .map(str::to_owned)
                    .or_else(|| self.default_repo_name())
                    .ok_or_else(|| AppError::NotFound("no workspace member".into()))?;
                self.type_def_scoped(
                    &repo,
                    req_str("type").or_else(|_| req_str("name"))?,
                    opt_str("scope_repo"),
                )
            }
            "type_tree" => Ok(self.type_tree_scoped(opt_str("repo"), opt_str("scope_repo"))),
            "subtypes" => {
                let repo = opt_str("repo")
                    .map(str::to_owned)
                    .or_else(|| self.default_repo_name())
                    .ok_or_else(|| AppError::NotFound("no workspace member".into()))?;
                self.subtypes_scoped(
                    &repo,
                    req_str("type").or_else(|_| req_str("name"))?,
                    opt_str("scope_repo"),
                )
            }
            "typed" | "instances" => Ok(self.instances(
                opt_str("repo"),
                opt_usize("limit", 50).clamp(1, 500),
                opt_usize("offset", 0),
            )),
            "instances_of" => Ok(self.instances_of_scoped(
                opt_str("repo"),
                req_str("type").or_else(|_| req_str("name"))?,
                args.get("include_subtypes")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                opt_usize("limit", 50).clamp(1, 500),
                opt_usize("offset", 0),
                opt_str("scope_repo"),
            )),
            "candidates" => {
                let repo = opt_str("repo")
                    .map(str::to_owned)
                    .or_else(|| self.default_repo_name())
                    .ok_or_else(|| AppError::NotFound("no workspace member".into()))?;
                self.candidates_scoped(
                    &repo,
                    req_str("type").or_else(|_| req_str("name"))?,
                    opt_usize("limit", 50).clamp(1, 500),
                    opt_usize("offset", 0),
                    opt_str("scope_repo"),
                )
            }
            "validate_value" => {
                let repo = opt_str("repo")
                    .map(str::to_owned)
                    .or_else(|| self.default_repo_name())
                    .ok_or_else(|| AppError::NotFound("no workspace member".into()))?;
                let val = args
                    .get("value")
                    .ok_or_else(|| AppError::InvalidArguments("'value' is required".into()))?;
                self.validate_value_scoped(
                    &repo,
                    req_str("type")?,
                    req_str("field")?,
                    val,
                    opt_str("scope_repo"),
                )
            }
            "diagnostics" => {
                let severity = match args.get("severity") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) => Some(s.as_str()),
                    Some(_) => {
                        return Err(AppError::InvalidArguments(
                            "'severity' must be a string (error|warning|drift|info)".into(),
                        ));
                    }
                };
                self.diagnostics_filtered(
                    opt_str("repo"),
                    opt_str("path"),
                    severity,
                    opt_usize("limit", 50).clamp(1, 500),
                    opt_usize("offset", 0),
                )
            }
            "search" => self.search_with_options(
                req_str("query")?,
                opt_str("repo"),
                args.get("exact").and_then(Value::as_bool).unwrap_or(false),
                args.get("min_should_match")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize),
                opt_str("as_of"),
                args.get("ignore_freshness")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                opt_usize("limit", 20).clamp(1, 200),
                opt_usize("offset", 0),
            ),
            "grep" => Ok(self.grep(
                req_str("pattern").or_else(|_| req_str("query"))?,
                opt_str("repo"),
                args.get("case_sensitive")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                opt_usize("limit", 20).clamp(1, 200),
                opt_usize("offset", 0),
            )),
            "references" => {
                self.references_scoped(&self.parse_locator_arg(args)?, opt_str("scope_repo"))
            }
            "follow" => {
                let repo = opt_str("repo")
                    .map(str::to_owned)
                    .or_else(|| self.default_repo_name())
                    .ok_or_else(|| AppError::NotFound("no workspace member".into()))?;
                Ok(self.follow_scoped(&repo, req_str("target")?, opt_str("scope_repo")))
            }
            "resolved" => {
                self.resolved_scoped(&self.parse_locator_arg(args)?, opt_str("scope_repo"))
            }
            "children" => {
                self.children_scoped(&self.parse_locator_arg(args)?, opt_str("scope_repo"))
            }
            "imports" => Ok(self.imports(opt_str("repo"))),
            "hubs" => Ok(self.hubs(opt_usize("limit", 20).clamp(1, 200))),
            "graph_health" => Ok(self.graph_health(opt_str("repo"))),
            "neighborhood" => self.neighborhood_scoped(
                &self.parse_locator_arg(args)?,
                opt_usize("depth", 1).clamp(1, 4) as u8,
                opt_usize("limit", 30).clamp(1, 200),
                opt_str("scope_repo"),
            ),
            "context" => {
                let strategy = match opt_str("strategy") {
                    Some(raw) => ContextStrategy::parse(raw)?,
                    None => ContextStrategy::V2,
                };
                let parsed_criterion: Option<tb_cognition::CriterionSpec> =
                    match args.get("criterion") {
                        None | Some(Value::Null) => None,
                        Some(raw) => Some(serde_json::from_value(raw.clone()).map_err(|e| {
                            AppError::InvalidArguments(format!("invalid 'criterion' object: {e}"))
                        })?),
                    };
                self.context_with_options(ContextOptions {
                    query: req_str("query")?,
                    repo: opt_str("repo"),
                    max_notes: opt_usize("max_notes", 5),
                    max_chars_per_note: opt_usize("max_chars_per_note", 1200),
                    max_tokens: args
                        .get("max_tokens")
                        .and_then(Value::as_u64)
                        .map(|n| n as usize),
                    if_none_match: opt_str("if_none_match"),
                    strategy,
                    criterion: parsed_criterion.as_ref(),
                    as_of: opt_str("as_of"),
                })
            }
            "mutation_outcome" => self.mutation_outcome(req_str("request_id")?),
            "orient" => {
                let suppressed = string_set_arg(args, "suppressed_question_ids");
                self.orient(&suppressed)
            }
            "analyze_topology" => {
                self.analyze_topology(opt_usize("peel_top_k", 5), opt_usize("limit", 10))
            }
            "detect_gaps" => dispatch_detect_gaps(self, args),
            "audit_bias" => dispatch_audit_bias(self, args),
            "audit_contradictions" => {
                self.audit_contradictions(opt_str("as_of"), opt_usize("limit", 50))
            }
            "fragility_report" => self.fragility_report(opt_usize("limit", 20)),
            "blast_radius" => {
                let loc = self.parse_locator_arg(args)?;
                let max_hops = opt_usize("max_hops", 3);
                let limit = opt_usize("limit", 50);
                let scope_repo = opt_str("scope_repo");
                self.blast_radius(&loc, max_hops, scope_repo, limit)
            }
            "health_grade" => self.health_grade(opt_str("repo")),
            "surprising_connections" => {
                self.surprising_connections(opt_str("repo"), opt_usize("limit", 20).clamp(1, 200))
            }
            "doctor" => {
                let only = match args.get("only") {
                    None | Some(Value::Null) => Vec::new(),
                    Some(Value::String(s)) => {
                        let t = s.trim();
                        if t.is_empty() {
                            return Err(AppError::InvalidArguments(
                                "'only' must not be empty or whitespace".into(),
                            ));
                        }
                        vec![t.to_owned()]
                    }
                    Some(Value::Array(arr)) => {
                        let mut out = Vec::with_capacity(arr.len());
                        for item in arr {
                            let Some(s) = item.as_str() else {
                                return Err(AppError::InvalidArguments(
                                    "'only' entries must be strings".into(),
                                ));
                            };
                            let t = s.trim();
                            if t.is_empty() {
                                return Err(AppError::InvalidArguments(
                                    "'only' must not contain empty entries".into(),
                                ));
                            }
                            out.push(t.to_owned());
                        }
                        out
                    }
                    Some(_) => {
                        return Err(AppError::InvalidArguments(
                            "'only' must be a string or array of strings".into(),
                        ));
                    }
                };
                let repo_filter = opt_str("repo");
                let has_explicit_tasks = args.contains_key("governance_tasks")
                    || args.contains_key("governance_task_error");
                let (governance_tasks, governance_task_error, governance_tasks_unavailable) =
                    if has_explicit_tasks {
                        let tasks: Vec<tb_cognition::GovernanceTaskItem> =
                            match args.get("governance_tasks") {
                                None | Some(Value::Null) => Vec::new(),
                                Some(raw) => serde_json::from_value(raw.clone()).map_err(|e| {
                                    AppError::InvalidArguments(format!(
                                        "invalid 'governance_tasks': {e}"
                                    ))
                                })?,
                            };
                        let err = opt_str("governance_task_error").map(str::to_owned);
                        (tasks, err, false)
                    } else if let Some(ref ts) = self.task_store {
                        match ts.list_tasks() {
                            Ok(tasks) => {
                                (filter_governance_tasks(&tasks, repo_filter), None, false)
                            }
                            Err(err) => (Vec::new(), Some(err.to_string()), false),
                        }
                    } else {
                        let unavail = args
                            .get("governance_tasks_unavailable")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        (Vec::new(), None, unavail)
                    };
                self.doctor(DoctorOptions {
                    repo_filter: repo_filter.map(str::to_owned),
                    only,
                    strict: args.get("strict").and_then(Value::as_bool).unwrap_or(false),
                    limit: opt_usize("limit", 50).clamp(1, 500),
                    include_git_renames: args
                        .get("include_git_renames")
                        .and_then(Value::as_bool)
                        .unwrap_or(true),
                    governance_tasks,
                    governance_task_error,
                    governance_tasks_unavailable,
                })
            }
            "task_next_step" => {
                let pkt_val = args.get("packet").ok_or_else(|| {
                    AppError::InvalidArguments("'packet' object is required".into())
                })?;
                let pkt: tb_contracts::TaskPacket = serde_json::from_value(pkt_val.clone())
                    .map_err(|e| AppError::InvalidArguments(format!("invalid 'packet': {e}")))?;
                pkt.validate()
                    .map_err(|e| AppError::InvalidArguments(e.to_string()))?;
                let candidates: Vec<tb_cognition::CandidateRoute> = match args.get("candidates") {
                    None | Some(Value::Null) => Vec::new(),
                    Some(raw) => serde_json::from_value(raw.clone()).map_err(|e| {
                        AppError::InvalidArguments(format!("invalid 'candidates': {e}"))
                    })?,
                };
                let opts = TaskNextStepOptions {
                    source_generation: args.get("source_generation").and_then(Value::as_u64),
                    policy_digest: opt_str("policy_digest").unwrap_or("policy-local"),
                    cancelled: args
                        .get("cancelled")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                };
                evaluate_task_next_step(&self.snapshot(), &pkt, &candidates, opts)
            }
            "diff_graphs" => self.diff_graphs(
                req_str("from_ref")?,
                opt_str("to_ref"),
                opt_str("repo"),
                opt_usize("limit", 20),
            ),
            "list_decisions" => self.list_decisions(opt_str("target_kind")),
            "record_decision" => {
                let wording_revision = match args.get("wording_revision") {
                    None | Some(Value::Null) => None,
                    Some(v) => {
                        let Some(n) = v.as_u64() else {
                            return Err(AppError::InvalidArguments(
                                "'wording_revision' must be a non-negative u32 integer".into(),
                            ));
                        };
                        let rev = u32::try_from(n).map_err(|_| {
                            AppError::InvalidArguments(format!(
                                "'wording_revision' out of u32 range: {n}"
                            ))
                        })?;
                        Some(rev)
                    }
                };
                self.record_decision_full(
                    req_str("target_id").or_else(|_| req_str("id"))?,
                    req_str("target_kind")?,
                    req_str("decision")?,
                    opt_str("rationale").unwrap_or(""),
                    opt_str("principal"),
                    opt_str("evidence_fingerprint"),
                    wording_revision,
                )
            }
            "preview_mutation" => self.preview_mutation(args),
            "reconcile" => {
                let loc = self.parse_locator_arg(args)?;
                self.reconcile(&loc, opt_str("expected_hash"), opt_str("request_id"))
            }
            "rollback_preview" => self.rollback_preview(
                opt_str("repo"),
                opt_str("commit").unwrap_or("HEAD"),
                opt_usize("limit", 50),
            ),
            "watch" => {
                let since = args.get("since_generation").and_then(Value::as_u64);
                let timeout_ms = args
                    .get("timeout_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(5_000);
                self.watch(since, timeout_ms)
            }
            "wakeup" => {
                let max_tokens = opt_usize("max_tokens", 500).clamp(128, 4_000);
                self.wakeup_scoped(max_tokens, opt_str("repo"))
            }
            "record_feedback" => {
                let query = req_str("query")?;
                let selected = self.parse_locator_arg(args)?;
                let mut skipped = Vec::new();
                if let Some(arr) = args.get("skipped_above").and_then(Value::as_array) {
                    for item in arr.iter().take(16) {
                        if let Some(obj) = item.as_object()
                            && let Some(p) = obj.get("path").and_then(Value::as_str)
                        {
                            // Rule #18: default omitted repo strictly to `selected.repo`, NEVER `default_repo_name()`.
                            let r = obj
                                .get("repo")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .unwrap_or(&selected.repo);
                            if let Ok(loc) = Locator::new(r, p) {
                                skipped.push(loc);
                            }
                        } else if let Some(s) = item.as_str() {
                            let (r, p) = s.split_once("::").unwrap_or((&selected.repo, s));
                            if let Ok(loc) = Locator::new(r, p) {
                                skipped.push(loc);
                            }
                        }
                    }
                }
                self.record_feedback(query, &selected, &skipped)
            }
            "daemon_info" => {
                let snap = self.snapshot();
                let workspace_root = self
                    .store
                    .workspace_root()
                    .map(|p| p.to_string_lossy().into_owned());
                Ok(json!({
                    "daemon_info": {
                        "version": env!("CARGO_PKG_VERSION"),
                        "ipc_protocol": CLI_IPC_PROTOCOL_VERSION,
                        "workspace_root": workspace_root,
                        "generation": snap.generation.0,
                    }
                }))
            }
            "unlinked_mentions" => {
                let repo = match args.get("repo") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) if !s.trim().is_empty() => Some(s.as_str()),
                    Some(Value::String(_)) => {
                        return Err(AppError::InvalidArguments(
                            "'repo' must not be empty".into(),
                        ));
                    }
                    Some(_) => {
                        return Err(AppError::InvalidArguments("'repo' must be a string".into()));
                    }
                };
                if let Some(r) = repo
                    && !self.snapshot().members.contains_key(r)
                {
                    return Err(AppError::InvalidArguments(format!("unknown repo '{r}'")));
                }
                let max_df = match args.get("max_df") {
                    None | Some(Value::Null) => tb_cognition::DEFAULT_MAX_DF,
                    Some(v) => v.as_u64().map(|n| n as usize).ok_or_else(|| {
                        AppError::InvalidArguments("'max_df' must be an integer >= 1".into())
                    })?,
                };
                let min_distance = match args.get("min_distance") {
                    None | Some(Value::Null) => tb_cognition::DEFAULT_MIN_GRAPH_DISTANCE,
                    Some(v) => v.as_u64().map(|n| n as usize).ok_or_else(|| {
                        AppError::InvalidArguments("'min_distance' must be an integer >= 1".into())
                    })?,
                };
                let limit = match args.get("limit") {
                    None | Some(Value::Null) => 20,
                    Some(v) => v.as_u64().map(|n| n as usize).ok_or_else(|| {
                        AppError::InvalidArguments("'limit' must be an integer >= 1".into())
                    })?,
                };
                if limit == 0 {
                    return Err(AppError::InvalidArguments("'limit' must be >= 1".into()));
                }
                let exclude_prefixes = match args.get("exclude_prefixes") {
                    None | Some(Value::Null) => tb_cognition::DEFAULT_MENTION_EXCLUDE_PREFIXES
                        .iter()
                        .filter_map(|p| tb_cognition::normalize_mention_exclude_prefix(p))
                        .collect(),
                    Some(Value::Array(arr)) => {
                        let mut out = Vec::with_capacity(arr.len());
                        let mut seen = BTreeSet::new();
                        for item in arr {
                            let Some(raw) = item.as_str() else {
                                return Err(AppError::InvalidArguments(
                                    "'exclude_prefixes' entries must be strings".into(),
                                ));
                            };
                            let Some(norm) = tb_cognition::normalize_mention_exclude_prefix(raw)
                            else {
                                return Err(AppError::InvalidArguments(format!(
                                    "invalid exclude prefix '{raw}': must contain at least one path segment"
                                )));
                            };
                            if seen.insert(norm.clone()) {
                                out.push(norm);
                            }
                        }
                        out
                    }
                    Some(_) => {
                        return Err(AppError::InvalidArguments(
                            "'exclude_prefixes' must be an array of strings".into(),
                        ));
                    }
                };
                let cfg = tb_cognition::UnlinkedMentionConfig {
                    repo_filter: repo.map(str::to_owned),
                    max_df,
                    min_graph_distance: min_distance,
                    limit: limit.clamp(1, 500),
                    exclude_prefixes,
                };
                self.detect_unlinked_mentions(&cfg, &HashSet::new())
            }
            "cli_analyze" => self.cli_analyze(opt_usize("peel_top_k", 5), opt_usize("limit", 5)),
            "find_duplicates" => {
                let repo = match args.get("repo") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) if !s.trim().is_empty() => Some(s.as_str()),
                    Some(Value::String(_)) => {
                        return Err(AppError::InvalidArguments(
                            "'repo' must not be empty".into(),
                        ));
                    }
                    Some(_) => {
                        return Err(AppError::InvalidArguments("'repo' must be a string".into()));
                    }
                };
                let min_jaccard = match args.get("min_jaccard") {
                    None | Some(Value::Null) => tb_cognition::DEFAULT_MIN_DUPLICATE_JACCARD,
                    Some(v) => v.as_f64().ok_or_else(|| {
                        AppError::InvalidArguments(
                            "'min_jaccard' must be a finite number in [0.05, 1.0]".into(),
                        )
                    })?,
                };
                let limit = match args.get("limit") {
                    None | Some(Value::Null) => 50,
                    Some(v) => v.as_u64().map(|n| n as usize).ok_or_else(|| {
                        AppError::InvalidArguments(format!(
                            "'limit' must be an integer in 1..={}",
                            tb_cognition::MAX_DUPLICATE_PAIRS_LIMIT
                        ))
                    })?,
                };
                let (report, gen_before) = self.find_duplicates(repo, min_jaccard, limit)?;
                Ok(json!({
                    "duplicates": report,
                    "generation": gen_before.0,
                }))
            }
            "actualization_queue" => dispatch_actualization_queue(self, args),
            "procedure_history" => {
                let limit = match args.get("limit") {
                    None | Some(Value::Null) => 20,
                    Some(v) => match v.as_u64() {
                        Some(n) => usize::try_from(n).map_err(|_| {
                            AppError::InvalidArguments(format!(
                                "invalid 'limit' ({n}): expected 1..={}",
                                crate::MAX_STORED_RUN_RECEIPTS
                            ))
                        })?,
                        None => {
                            return Err(AppError::InvalidArguments(
                                "invalid 'limit': expected positive integer".into(),
                            ));
                        }
                    },
                };
                let history = self.procedure_history(limit)?;
                Ok(json!({ "procedure_history": history }))
            }
            other => Err(AppError::InvalidArguments(format!(
                "unknown read verb '{other}'"
            ))),
        }
    }

    fn call_mutation(
        &self,
        verb: &str,
        args: &serde_json::Map<String, Value>,
    ) -> Result<IdempotentOutcome, AppError> {
        let opt_str = |k: &str| {
            args.get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        };
        let req_str = |k: &str| {
            opt_str(k).ok_or_else(|| AppError::InvalidArguments(format!("'{k}' is required")))
        };
        let request_id = opt_str("request_id");

        match verb {
            "create_file" => {
                let loc = self.parse_locator_arg(args)?;
                let content = args
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| AppError::InvalidArguments("'content' is required".into()))?;
                self.create_file_scoped(&loc, content, request_id, opt_str("scope_repo"))
            }
            "write_file" => {
                let loc = self.parse_locator_arg(args)?;
                let expected_hash = req_str("expected_hash")?;
                let content = args
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| AppError::InvalidArguments("'content' is required".into()))?;
                self.write_file_scoped(
                    &loc,
                    expected_hash,
                    content,
                    request_id,
                    opt_str("scope_repo"),
                )
            }
            "edit_file" => {
                let loc = self.parse_locator_arg(args)?;
                let expected_hash = req_str("expected_hash")?;
                let old_str = args
                    .get("old_str")
                    .or_else(|| args.get("old_string"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| AppError::InvalidArguments("'old_str' is required".into()))?;
                let new_str = args
                    .get("new_str")
                    .or_else(|| args.get("new_string"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| AppError::InvalidArguments("'new_str' is required".into()))?;
                self.edit_file_scoped(
                    &loc,
                    expected_hash,
                    old_str,
                    new_str,
                    request_id,
                    opt_str("scope_repo"),
                )
            }
            "delete_file" => {
                let loc = self.parse_locator_arg(args)?;
                let expected_hash = req_str("expected_hash")?;
                self.delete_file(&loc, expected_hash, request_id)
            }
            "rename" => {
                let from = self.parse_locator_arg(args)?;
                let expected_hash = req_str("expected_hash")?;
                let new_path = req_str("new_path").or_else(|_| req_str("to"))?;
                let to = Locator::new(&from.repo, new_path)
                    .map_err(|e| AppError::InvalidArguments(e.to_string()))?;
                self.rename_file(&from, &to, expected_hash, request_id)
            }
            "assign_block_id" => {
                let loc = self.parse_locator_arg(args)?;
                let expected_hash = req_str("expected_hash")?;
                let block_id = req_str("block_id")?;
                let target = if let Some(ln) = args.get("line").and_then(Value::as_u64) {
                    BlockTarget::Line(ln as usize)
                } else if let Some(m) = opt_str("match_text") {
                    BlockTarget::MatchText(m)
                } else if let Some(h) = opt_str("heading") {
                    BlockTarget::Heading(h)
                } else {
                    BlockTarget::LastLine
                };
                self.assign_block_id(&loc, expected_hash, block_id, target, request_id)
            }
            "rename_block_id" => {
                let loc = self.parse_locator_arg(args)?;
                let expected_hash = req_str("expected_hash")?;
                let old_id = req_str("old_id")?;
                let new_id = req_str("new_id")?;
                self.rename_block_id(&loc, expected_hash, old_id, new_id, request_id)
            }
            "rename_type" => {
                let repo = opt_str("repo")
                    .map(str::to_owned)
                    .or_else(|| self.default_repo_name())
                    .ok_or_else(|| AppError::NotFound("no workspace member".into()))?;
                let old_name = req_str("old_name")?;
                let new_name = req_str("new_name")?;
                self.rename_type(&repo, old_name, new_name, request_id)
            }
            "inline" => {
                let loc = self.parse_locator_arg(args)?;
                let expected_hash = req_str("expected_hash")?;
                let target = req_str("target")?;
                self.inline_note(&loc, expected_hash, target, request_id)
            }
            "promote" => {
                let loc = self.parse_locator_arg(args)?;
                let expected_hash = req_str("expected_hash")?;
                let new_path = req_str("new_path")?;
                let source = if let Some(b) = opt_str("block_id") {
                    PromoteSource::BlockId(b)
                } else if let Some(h) = opt_str("heading") {
                    PromoteSource::Heading(h)
                } else {
                    return Err(AppError::InvalidArguments(
                        "promote requires either 'block_id' or 'heading'".into(),
                    ));
                };
                self.promote_block(
                    &loc,
                    expected_hash,
                    source,
                    new_path,
                    opt_str("new_type"),
                    request_id,
                )
            }
            "batch" => {
                let ops = args
                    .get("operations")
                    .and_then(Value::as_array)
                    .ok_or_else(|| {
                        AppError::InvalidArguments("'operations' array is required".into())
                    })?;
                let scope_to_op_repo = args
                    .get("scope_to_op_repo")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.batch_mutations_scoped(ops, request_id, scope_to_op_repo)
            }
            "add_dep" | "remove_dep" => {
                let repo = opt_str("repo")
                    .map(str::to_owned)
                    .or_else(|| self.default_repo_name())
                    .ok_or_else(|| AppError::NotFound("no workspace member".into()))?;
                let dep = req_str("dep").or_else(|_| req_str("name"))?;
                self.mutate_dep(&repo, dep, verb == "add_dep", request_id)
            }
            "add_workspace_member" => {
                let name = validate_slug("name", req_str("name")?)?;
                let path = req_str("path")?.to_owned();
                let role = validate_member_role(opt_str("role").unwrap_or("own"))?;
                self.mutate_workspace_member(
                    WorkspaceMemberAction::Add { name, path, role },
                    request_id,
                )
            }
            "remove_workspace_member" => {
                let name = validate_slug("name", req_str("name")?)?;
                self.mutate_workspace_member(WorkspaceMemberAction::Remove { name }, request_id)
            }
            "set_workspace_member_role" => {
                let name = validate_slug("name", req_str("name")?)?;
                let role = validate_member_role(req_str("role")?)?;
                self.mutate_workspace_member(
                    WorkspaceMemberAction::SetRole { name, role },
                    request_id,
                )
            }
            "ingest" => self.ingest_payload(args, request_id),
            "run_procedure" => {
                let spec_val = args.get("spec").ok_or_else(|| {
                    AppError::InvalidArguments("'spec' object is required".into())
                })?;
                let spec: ProcedureSpec =
                    serde_json::from_value(spec_val.clone()).map_err(|e| {
                        AppError::InvalidArguments(format!("invalid procedure spec: {e}"))
                    })?;
                let grant_strings: Vec<String> = args
                    .get("held_grants")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let grant_refs: Vec<&str> = grant_strings.iter().map(String::as_str).collect();
                let receipt =
                    self.run_procedure_scoped(&spec, &grant_refs, opt_str("scope_repo"))?;
                Ok(IdempotentOutcome {
                    payload: json!({ "run_receipt": receipt }),
                    outcome_state: Some(if receipt.dry_run {
                        "preview"
                    } else if receipt.operation_outcome == "committed" {
                        "committed"
                    } else if receipt.operation_outcome == "unknown" {
                        "unknown"
                    } else {
                        "failed"
                    }),
                    replayed: false,
                })
            }
            other => Err(AppError::Unsupported(format!(
                "unknown mutation verb '{other}'"
            ))),
        }
    }
}

fn string_set_arg(args: &serde_json::Map<String, Value>, key: &str) -> HashSet<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}
