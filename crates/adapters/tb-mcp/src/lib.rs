//! Driving adapter: MCP 2.0 (`2026-07-28` stateless core + legacy handshake),
//! SEP-2640 Skills (`skills/list`, `skills/get`, `resources/directory/read`),
//! 38/54 progressive tool surface, stateful `ReadLedger` AND stateless HMAC-SHA256
//! `read_receipt` fail-closed SEM-02 write gate.

#![forbid(unsafe_code)]

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

pub mod budget;
pub mod catalog;
mod completions;
pub mod facade;
mod handlers_read;
mod handlers_workflow;
mod handlers_write;
pub mod http;
#[cfg(test)]
mod mcp_tests;
mod policy;
pub mod ring;
pub mod savings;
pub mod schemas;
mod subscriptions;

pub use catalog::{
    CatalogSummary, FacadeRouter, TOOL_CATALOG, ToolSpec, ToolTier, catalog_summary,
};
pub use http::{BoundHttpServer, HttpServerConfig};
pub use policy::{
    AuditRecorder, EgressPolicy, LaunchPolicy, McpServerError, PayloadMode, ToolsMode,
};
pub use subscriptions::{ResourceUpdateHub, note_resource_uri, parse_note_resource_uri};

use policy::{
    ReadLedger, ReceiptSigner, check_launch_grant, ct_eq, is_cognitive_tool, is_mutating_tool,
};
use rmcp::model::{
    CacheScope, CallToolRequestParams, CallToolResponse, CallToolResult, CancelTaskParams,
    CompleteRequestParams, CompleteResult, ContentBlock, CreateTaskResult, ElicitRequest,
    ElicitRequestParams, ElicitationSchema, GetPromptRequestParams, GetPromptResponse,
    GetPromptResult, GetSkillRequestParams, GetSkillResult, GetTaskParams, GetTaskResult,
    Implementation, InputRequest, ListPromptsResult, ListResourceTemplatesResult,
    ListResourcesResult, ListSkillsResult, ListToolsResult, PaginatedRequestParams, Prompt,
    PromptArgument, PromptMessage, ProtocolVersion, ReadResourceDirectoryRequestParams,
    ReadResourceDirectoryResult, ReadResourceRequestParams, ReadResourceResponse,
    ReadResourceResult, Resource, ResourceContents, ResourceTemplate, Role, ServerCapabilities,
    ServerConfig, Skill, SkillFrontmatter, SkillResource, SkillResources, SubscribeRequestParams,
    SubscriptionFilter, Tool, UnsubscribeRequestParams, UpdateTaskParams,
};
use rmcp::service::{RequestContext, SubscriptionContext};
use rmcp::task_manager::{TaskExit, TaskManager, TaskOptions};
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler, ServiceExt};
use serde_json::{Map, Value, json};
use subscriptions::{LegacySubscriptionStore, MAX_RESOURCE_SUBSCRIPTIONS};
use tb_app::{AppDispatcher, AppError, TaskStorePort, VaultSnapshot};
use tb_skills::SkillCatalog;
use tokio::sync::{Semaphore, broadcast};
use tokio_util::sync::{CancellationToken, DropGuard};

/// Protocol versions supported: MCP 2.0 stateless (`2026-07-28`) plus legacy handshakes.
const SUPPORTED_PROTOCOL_VERSIONS: &[ProtocolVersion] = &[
    ProtocolVersion::V_2024_11_05,
    ProtocolVersion::V_2025_03_26,
    ProtocolVersion::V_2025_06_18,
    ProtocolVersion::V_2025_11_25,
    ProtocolVersion::V_2026_07_28,
];

const SERVER_INSTRUCTIONS: &str = "Read-only access to a 2brain v2 workspace (MIT), plus gated mutations, cognitive analytics, durable workflows, and SEP-2640 skills. Start with tb_overview, tb_wakeup (if --allow-cognitive), tb_context, tb_doctor, or skills/list; use --tools facade for 2-4 compact routers. Partial tb_content reads never arm writes (SEM-02); complete reads arm both stateful ReadLedger and stateless HMAC read_receipt, and tb_preview_mutation inspects blast radius (issuing risk_ack_token under --require-risk-ack). tb_search is BM25+proximity and tb_grep is literal substring search (SEM-09).";

const MAX_CONCURRENT_TASKS: usize = 8;

/// Thin driving MCP adapter over [`AppDispatcher`] (in-process OR Unix-socket daemon) + [`SkillCatalog`].
#[derive(Clone)]
pub struct TwoBrainMcp {
    pub(crate) dispatcher: Arc<dyn AppDispatcher>,
    pub(crate) policy: LaunchPolicy,
    pub(crate) ledger: Arc<Mutex<ReadLedger>>,
    pub(crate) ring: Arc<Mutex<ring::ResponseRing>>,
    pub(crate) savings: Arc<Mutex<savings::SavingsLedger>>,
    pub(crate) signer: ReceiptSigner,
    pub(crate) tools: Arc<[Tool]>,
    pub(crate) underlying_tools: Arc<[Tool]>,
    tasks: TaskManager,
    task_slots: Arc<Semaphore>,
    pub(crate) audit: Option<Arc<dyn AuditRecorder>>,
    pub(crate) task_store: Option<Arc<dyn TaskStorePort>>,
    pub(crate) resource_updates: Option<ResourceUpdateHub>,
    pub(crate) local_mutation_notifications: bool,
    pub(crate) legacy_subscriptions: Arc<Mutex<LegacySubscriptionStore>>,
    pub(crate) legacy_fanout_started: Arc<AtomicBool>,
    pub(crate) session_cancel: CancellationToken,
    _session_guard: Arc<DropGuard>,
}

impl TwoBrainMcp {
    pub fn try_new(
        dispatcher: Arc<dyn AppDispatcher>,
        policy: LaunchPolicy,
    ) -> Result<Self, McpServerError> {
        Self::try_new_with_audit(dispatcher, policy, None)
    }

    pub fn try_new_with_audit(
        dispatcher: Arc<dyn AppDispatcher>,
        policy: LaunchPolicy,
        audit: Option<Arc<dyn AuditRecorder>>,
    ) -> Result<Self, McpServerError> {
        let underlying_tools: Arc<[Tool]> = Arc::from(build_tool_catalog(&policy));
        let tools: Arc<[Tool]> = if policy.tools_mode == ToolsMode::Facade {
            Arc::from(facade::build_facade_catalog(&policy))
        } else {
            Arc::clone(&underlying_tools)
        };
        let signer = ReceiptSigner::try_ephemeral()?;
        let session_cancel = CancellationToken::new();
        let session_guard = Arc::new(session_cancel.clone().drop_guard());
        Ok(Self {
            dispatcher,
            policy,
            ledger: Arc::new(Mutex::new(ReadLedger::default())),
            ring: Arc::new(Mutex::new(ring::ResponseRing::default())),
            savings: Arc::new(Mutex::new(savings::SavingsLedger::default())),
            signer,
            tools,
            underlying_tools,
            tasks: TaskManager::new(),
            task_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_TASKS)),
            audit,
            task_store: None,
            resource_updates: None,
            local_mutation_notifications: true,
            legacy_subscriptions: Arc::new(Mutex::new(LegacySubscriptionStore::default())),
            legacy_fanout_started: Arc::new(AtomicBool::new(false)),
            session_cancel,
            _session_guard: session_guard,
        })
    }

    /// Attach a durable [`TaskStorePort`] for `--allow-workflows` (`tb_task_checkpoint`, `tb_task_resume`, `tb_task_list`).
    #[must_use]
    pub fn with_task_store(mut self, task_store: Arc<dyn TaskStorePort>) -> Self {
        self.task_store = Some(task_store);
        self
    }

    /// Attach a [`ResourceUpdateHub`] so filesystem watchers and local mutations push
    /// `notifications/resources/updated` to subscribed MCP clients.
    #[must_use]
    pub fn with_resource_updates(mut self, hub: ResourceUpdateHub) -> Self {
        self.resource_updates = Some(hub);
        self.local_mutation_notifications = true;
        self
    }

    /// Attach a daemon-backed [`ResourceUpdateHub`] where the daemon IPC stream is the single
    /// authoritative event publisher (disables redundant local mutation echo).
    #[must_use]
    pub fn with_remote_resource_updates(mut self, hub: ResourceUpdateHub) -> Self {
        self.resource_updates = Some(hub);
        self.local_mutation_notifications = false;
        self
    }

    /// Create a session-isolated clone sharing dispatcher/policy/hub while giving each
    /// HTTP session its own `ReadLedger`, `ResponseRing`, `SavingsLedger`,
    /// `LegacySubscriptionStore`, `CancellationToken`, and fan-out lifecycle.
    #[must_use]
    pub fn for_session(&self) -> Self {
        let session_cancel = CancellationToken::new();
        let session_guard = Arc::new(session_cancel.clone().drop_guard());
        let mut cloned = self.clone();
        cloned.ledger = Arc::new(Mutex::new(policy::ReadLedger::default()));
        cloned.ring = Arc::new(Mutex::new(ring::ResponseRing::default()));
        cloned.savings = Arc::new(Mutex::new(savings::SavingsLedger::default()));
        cloned.legacy_subscriptions = Arc::new(Mutex::new(LegacySubscriptionStore::default()));
        cloned.legacy_fanout_started = Arc::new(AtomicBool::new(false));
        cloned.session_cancel = session_cancel;
        cloned._session_guard = session_guard;
        cloned
    }

    #[must_use]
    pub fn new(dispatcher: Arc<dyn AppDispatcher>, policy: LaunchPolicy) -> Self {
        Self::try_new(dispatcher, policy).expect("OS CSPRNG entropy must be available")
    }

    /// Serve MCP over stdio until EOF.
    pub async fn serve_stdio(self) -> Result<(), McpServerError> {
        let running = self
            .serve(rmcp::transport::stdio())
            .await
            .map_err(|e| McpServerError::Transport(e.to_string()))?;
        running
            .waiting()
            .await
            .map_err(|e| McpServerError::Transport(e.to_string()))?;
        Ok(())
    }

    fn skill_catalog(&self) -> SkillCatalog {
        // When repository restrictions are active, never project vault-authored skills from
        // potentially revoked repositories; serve only built-in core skills.
        let restricted = self
            .policy
            .egress
            .as_ref()
            .is_some_and(EgressPolicy::has_repo_restrictions);
        if !restricted && let Some(snap) = self.dispatcher.local_snapshot() {
            SkillCatalog::from_snapshot(&snap)
        } else {
            SkillCatalog::from_snapshot(&VaultSnapshot::empty())
        }
    }

    /// Resolve facade router calls (`tb_query`, `tb_mutate`, `tb_analyze`, `tb_help`) BEFORE
    /// SEP-2663 `async_task` dispatch so raw tool names can never bypass facade mode and
    /// `tb_analyze(action="record_decision", args={async_task: true})` enters elicitation cleanly.
    fn resolve_entrypoint(
        &self,
        name: &str,
        args: &Map<String, Value>,
    ) -> Result<(String, Map<String, Value>), CallToolResult> {
        if self.policy.tools_mode != ToolsMode::Facade {
            return Ok((name.to_owned(), args.clone()));
        }
        match name {
            "tb_help" => Err(self.handle_facade_help(args)),
            "tb_query" | "tb_mutate" | "tb_analyze" => {
                let action = match req_str(args, "action") {
                    Ok(a) => a,
                    Err(e) => return Err(self.apply_payload_mode(err_text(e))),
                };
                let target = match facade::resolve_facade_action(name, action, &self.policy) {
                    Ok(t) => t,
                    Err(e) => {
                        let denied = err_text(e);
                        if let Err(audit_err) = self.record_audit_if_needed(name, args, &denied) {
                            eprintln!("2brain audit log write error: {audit_err}");
                        }
                        return Err(self.apply_payload_mode(denied));
                    }
                };
                let inner_args = match args.get("args") {
                    None | Some(Value::Null) => Map::new(),
                    Some(Value::Object(map)) => map.clone(),
                    Some(_) => {
                        return Err(self.apply_payload_mode(err_text(
                            "policy/arguments: 'args' must be a JSON object",
                        )));
                    }
                };
                Ok((target, inner_args))
            }
            other => {
                let denied = err_text(format!(
                    "unknown tool '{other}' (server is running in --tools facade mode; call tb_query, tb_mutate, tb_analyze, or tb_help)"
                ));
                if let Err(audit_err) = self.record_audit_if_needed(other, args, &denied) {
                    eprintln!("2brain audit log write error: {audit_err}");
                }
                Err(self.apply_payload_mode(denied))
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn dispatch_entrypoint(
        &self,
        name: &str,
        args: &Map<String, Value>,
    ) -> CallToolResult {
        match self.resolve_entrypoint(name, args) {
            Ok((target, inner_args)) => self.dispatch_tool(&target, &inner_args),
            Err(early) => early,
        }
    }

    pub(crate) fn dispatch_tool(&self, name: &str, args: &Map<String, Value>) -> CallToolResult {
        let pre_err = if let Err(reason) = self.check_egress_and_revocation(name, args) {
            Some(reason)
        } else if is_mutating_tool(name)
            && let Some(ref audit) = self.audit
            && let Err(audit_err) = audit.check_ready()
        {
            Some(format!(
                "policy/audit_unavailable: refusing unaudited mutation because audit log is not ready: {audit_err}"
            ))
        } else if let Err(grant_err) = check_launch_grant(name, &self.policy) {
            Some(grant_err)
        } else {
            schemas::validate_tool_args(name, args).err()
        };

        let mut res = if let Some(reason) = pre_err {
            err_text(reason)
        } else {
            self.dispatch_tool_inner(name, args)
        };
        // Attach disclosure boundary metadata to `tb_context` when egress policy is configured.
        if name == "tb_context"
            && res.is_error != Some(true)
            && let Some(ref egress) = self.policy.egress
            && let Some(ctx) = res
                .structured_content
                .as_mut()
                .and_then(|v| v.get_mut("context"))
                .and_then(Value::as_object_mut)
        {
            ctx.insert(
                "disclosure_boundary".to_owned(),
                json!({
                    "destination": egress.destination_label(),
                    "external_egress_allowed": egress.allow_external_egress,
                    "principal": self.policy.principal,
                }),
            );
            if let Some(ref sc) = res.structured_content
                && let Ok(txt) = serde_json::to_string(sc)
            {
                res.content = vec![ContentBlock::text(txt)];
            }
        }
        if let Err(audit_err) = self.record_audit_if_needed(name, args, &res) {
            if is_mutating_tool(name) && res.is_error != Some(true) {
                res = err_text(format!(
                    "outcome_unknown: mutation completed but durable audit append failed: {audit_err}"
                ));
            } else {
                eprintln!("2brain audit log write error: {audit_err}");
            }
        }
        self.notify_mutated_uri_if_needed(name, args, &res);
        // Apply unified response byte/token budget (exempting SEM-02 full reads and
        // workflow/integrity-critical tools, and never altering error responses).
        if !budget::is_budget_exempt_tool(name)
            && res.is_error != Some(true)
            && let Some(sc) = res.structured_content.take()
        {
            let resp_budget = budget::ResponseBudget::from_args_for_tool(name, args);
            let (bounded, was_trimmed) = budget::apply_response_budget(sc, resp_budget);
            if was_trimmed && let Ok(txt) = serde_json::to_string(&bounded) {
                res.content = vec![ContentBlock::text(txt)];
            }
            res.structured_content = Some(bounded);
        }
        self.apply_payload_mode(res)
    }

    fn handle_doctor(&self, args: &Map<String, Value>) -> CallToolResult {
        if !self.policy.allow_cognitive {
            return err_text(
                "policy/launch_grant: cognitive analytics tools require --allow-cognitive",
            );
        }
        let mut fwd = args.clone();
        // B4: strip untrusted internal governance keys before populating from trusted store.
        fwd.remove("governance_tasks");
        fwd.remove("governance_task_error");
        fwd.remove("governance_tasks_unavailable");
        if let Some(ref store) = self.task_store {
            let repo_filter = opt_str(args, "repo");
            match store.list_tasks() {
                Ok(tasks) => {
                    let filtered = tb_app::filter_governance_tasks(&tasks, repo_filter);
                    fwd.insert(
                        "governance_tasks".into(),
                        serde_json::to_value(filtered).unwrap_or(Value::Null),
                    );
                }
                Err(err) => {
                    fwd.insert(
                        "governance_task_error".into(),
                        Value::String(err.to_string()),
                    );
                }
            }
        } else {
            // NB3: allow daemon App::with_task_store to inspect workspace tasks; if neither
            // MCP nor daemon has a task store, report task_store unavailable transparently.
            fwd.insert("governance_tasks_unavailable".into(), Value::Bool(true));
        }
        map_app(self.dispatcher.call_read("doctor", &fwd))
    }

    fn handle_cognitive_read(&self, name: &str, args: &Map<String, Value>) -> CallToolResult {
        if !self.policy.allow_cognitive {
            return err_text(
                "policy/launch_grant: cognitive analytics tools require --allow-cognitive",
            );
        }
        let verb = name.strip_prefix("tb_").unwrap_or(name);
        map_app(self.dispatcher.call_read(verb, args))
    }

    pub(crate) fn dispatch_tool_inner(
        &self,
        name: &str,
        args: &Map<String, Value>,
    ) -> CallToolResult {
        match name {
            "tb_describe_tool" => match req_str(args, "name") {
                Ok(tool_name) => {
                    if let Some(spec) = catalog::find_tool_spec(tool_name)
                        && spec.is_searchable(&self.policy)
                    {
                        let described =
                            make_tool_for_spec(spec, schemas::full_schema_for(spec.name));
                        ok_json(json!({ "describe_tool": described }))
                    } else {
                        err_text(format!("unknown tool '{tool_name}'"))
                    }
                }
                Err(e) => err_text(e),
            },
            "tb_search_tools" => match req_str(args, "query") {
                Ok(q) => {
                    let q_lower = q.to_lowercase();
                    let limit = opt_usize(args, "limit", 10).clamp(1, 100);
                    let matched: Vec<Tool> = catalog::TOOL_CATALOG
                        .iter()
                        .filter(|spec| spec.is_searchable(&self.policy))
                        .filter(|spec| {
                            spec.name.to_lowercase().contains(&q_lower)
                                || spec.description.to_lowercase().contains(&q_lower)
                        })
                        .take(limit)
                        .map(|spec| {
                            make_tool_for_spec(spec, schemas::compact_schema_for(spec.name))
                        })
                        .collect();
                    ok_json(json!({ "search_tools": matched }))
                }
                Err(e) => err_text(e),
            },
            "tb_response_ring" => self.handle_response_ring(args),
            "tb_preview_mutation" => self.handle_preview_mutation(args),
            "tb_context" => self.handle_context(args),
            "tb_content" => self.handle_content(args),
            "tb_create_file" => self.handle_create_file(args),
            "tb_write_file" => self.handle_guarded_mutation("write_file", args),
            "tb_edit_file" => self.handle_guarded_mutation("edit_file", args),
            "tb_delete_file" => self.handle_guarded_mutation("delete_file", args),
            "tb_rename" => self.handle_guarded_mutation("rename", args),
            "tb_assign_block_id" => self.handle_guarded_mutation("assign_block_id", args),
            "tb_rename_block_id" => self.handle_guarded_mutation("rename_block_id", args),
            "tb_inline" => self.handle_guarded_mutation("inline", args),
            "tb_promote" => self.handle_guarded_mutation("promote", args),
            "tb_rename_type" => {
                if !self.policy.allow_mutations {
                    return err_text("policy/launch_grant: mutations are disabled");
                }
                if self.policy.require_risk_ack
                    && let Err(reason) = self.check_risk_ack_for_rename_type(args)
                {
                    return err_text(reason);
                }
                let res = self.dispatcher.call_mutation("rename_type", args);
                if res.is_ok() {
                    if let Some(repo) = opt_str(args, "repo") {
                        if let Ok(mut ring) = self.ring.lock() {
                            ring.invalidate_repo(repo);
                        }
                    } else if let Ok(mut ring) = self.ring.lock() {
                        *ring = ring::ResponseRing::default();
                    }
                    if let Ok(mut ledger) = self.ledger.lock() {
                        ledger.clear();
                    }
                }
                map_mutation(res)
            }
            "tb_batch" => self.handle_batch(args),
            "tb_ingest" => self.handle_ingest(args),
            "tb_task_checkpoint" => self.handle_task_checkpoint(args),
            "tb_task_resume" => self.handle_task_resume(args),
            "tb_task_list" => self.handle_task_list(),
            "tb_task_next_step" => self.handle_task_next_step(args),
            "tb_run_procedure" => self.handle_run_procedure(args),
            "tb_add_dep" | "tb_remove_dep" => {
                if !self.policy.allow_mutations || !self.policy.allow_composition {
                    return err_text(
                        "policy/launch_grant: composition mutations require --allow-mutations and --allow-composition",
                    );
                }
                let verb = name.strip_prefix("tb_").unwrap_or(name);
                map_mutation(self.dispatcher.call_mutation(verb, args))
            }
            "tb_add_workspace_member"
            | "tb_remove_workspace_member"
            | "tb_set_workspace_member_role" => {
                if !self.policy.allow_mutations || !self.policy.allow_workspace_shape {
                    return err_text(
                        "policy/launch_grant: workspace-shape mutations require --allow-mutations and --allow-workspace-shape",
                    );
                }
                let verb = name.strip_prefix("tb_").unwrap_or(name);
                map_mutation(self.dispatcher.call_mutation(verb, args))
            }
            "tb_record_decision" => {
                if !self.policy.allow_cognitive {
                    return err_text(
                        "policy/launch_grant: cognitive analytics tools require --allow-cognitive",
                    );
                }
                // Translate `id` -> `target_id` before crossing IPC so the daemon's numeric
                // frame `id` field never collides with the decision target identifier.
                let mut normalized = args.clone();
                if !normalized.contains_key("target_id")
                    && let Some(id_val) = normalized.get("id").cloned()
                {
                    normalized.insert("target_id".into(), id_val);
                }
                map_app(self.dispatcher.call_read("record_decision", &normalized))
            }
            "tb_blast_radius" => {
                if !self.policy.allow_cognitive {
                    return err_text(
                        "policy/launch_grant: cognitive analytics tools require --allow-cognitive",
                    );
                }
                let mut scoped = args.clone();
                if self
                    .policy
                    .egress
                    .as_ref()
                    .is_some_and(EgressPolicy::has_repo_restrictions)
                    && let Some(repo) = opt_str(args, "repo")
                {
                    // Rule #18: confine traversal and epistemic caveats strictly to the validated repo.
                    scoped.insert("scope_repo".into(), Value::String(repo.to_owned()));
                }
                map_app(self.dispatcher.call_read("blast_radius", &scoped))
            }
            "tb_doctor" => self.handle_doctor(args),
            "tb_orient"
            | "tb_wakeup"
            | "tb_analyze_topology"
            | "tb_detect_gaps"
            | "tb_audit_bias"
            | "tb_audit_contradictions"
            | "tb_fragility_report"
            | "tb_health_grade"
            | "tb_surprising_connections"
            | "tb_actualization_queue"
            | "tb_diff_graphs"
            | "tb_list_decisions"
            | "tb_record_feedback" => self.handle_cognitive_read(name, args),
            other => {
                if !self
                    .underlying_tools
                    .iter()
                    .any(|t| t.name.as_ref() == other)
                {
                    return err_text(format!("unknown tool '{other}'"));
                }
                let Some(verb) = other.strip_prefix("tb_") else {
                    return err_text(format!("unknown tool '{other}'"));
                };
                if catalog::should_inject_scope_repo(other)
                    && self
                        .policy
                        .egress
                        .as_ref()
                        .is_some_and(EgressPolicy::has_repo_restrictions)
                    && let Some(repo) = opt_str(args, "repo")
                {
                    let mut scoped = args.clone();
                    scoped.insert("scope_repo".into(), Value::String(repo.to_owned()));
                    return map_app(self.dispatcher.call_read(verb, &scoped));
                }
                map_app(self.dispatcher.call_read(verb, args))
            }
        }
    }
    async fn dispatch_cancellable_blocking(
        &self,
        (name, args): (String, Map<String, Value>),
        rpc_cancel: CancellationToken,
        trace_id: Option<String>,
    ) -> CallToolResult {
        let req_cancel = CancellationToken::new();
        let _req_cancel_guard = req_cancel.clone().drop_guard();
        let cancel_for_worker = req_cancel.clone();
        let session_cancel = self.session_cancel.clone();
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            if cancel_for_worker.is_cancelled()
                || session_cancel.is_cancelled()
                || rpc_cancel.is_cancelled()
            {
                return err_text(
                    "cancelled: request was cancelled or timed out before tool execution",
                );
            }
            tb_app::trace_ctx::with_trace_id(trace_id, || this.dispatch_tool(&name, &args))
        })
        .await
        .unwrap_or_else(|e| err_text(format!("tool worker panicked: {e}")))
    }
    fn spawn_cognitive_async_task(
        &self,
        name: String,
        args: Map<String, Value>,
        trace_id: Option<String>,
    ) -> CallToolResponse {
        if !self.policy.allow_cognitive {
            return CallToolResponse::Complete(err_text(
                "policy/launch_grant: cognitive analytics tools require --allow-cognitive",
            ));
        }
        let Ok(permit) = Arc::clone(&self.task_slots).try_acquire_owned() else {
            return CallToolResponse::Complete(err_text(format!(
                "policy/task_quota: at most {MAX_CONCURRENT_TASKS} concurrent async tasks permitted"
            )));
        };
        let this = self.clone();
        let task_name = name.clone();
        let needs_decision_elicitation =
            name == "tb_record_decision" && opt_str(&args, "decision").is_none();
        let task = self.tasks.spawn(
            TaskOptions::new().with_status_message(format!("running {task_name}")),
            move |ctx| {
                Box::pin(async move {
                    if ctx.is_cancel_requested() {
                        drop(permit);
                        return Err(TaskExit::Cancelled);
                    }
                    let mut effective_args = args;
                    if needs_decision_elicitation {
                        let id_label = effective_args
                            .get("target_id")
                            .or_else(|| effective_args.get("id"))
                            .and_then(Value::as_str)
                            .unwrap_or("target");
                        let elicit_req = build_review_decision_elicitation(id_label)
                            .map_err(|e| TaskExit::Error(McpError::internal_error(e, None)))?;
                        ctx.set_status_message(format!("awaiting review decision for {id_label}"));
                        let response = ctx.request_input("review_decision", elicit_req).await?;
                        let payload = response.get("content").unwrap_or(&response);
                        if response.get("action").and_then(Value::as_str) == Some("cancel")
                            || response.get("action").and_then(Value::as_str) == Some("decline")
                        {
                            drop(permit);
                            return Err(TaskExit::Cancelled);
                        }
                        let Some(dec) = payload.get("decision").and_then(Value::as_str) else {
                            drop(permit);
                            return Ok(err_text(
                                "policy/arguments: elicitation response missing 'decision'",
                            ));
                        };
                        effective_args.insert("decision".into(), json!(dec));
                        if let Some(rat) = payload.get("rationale").and_then(Value::as_str) {
                            effective_args.insert("rationale".into(), json!(rat));
                        }
                    }
                    if ctx.is_cancel_requested() {
                        drop(permit);
                        return Err(TaskExit::Cancelled);
                    }
                    let is_mutating_task = name == "tb_record_decision";
                    let task_trace_id = trace_id.clone();
                    let res = tokio::task::spawn_blocking(move || {
                        let _slot = permit;
                        tb_app::trace_ctx::with_trace_id(task_trace_id, || {
                            this.dispatch_tool(&name, &effective_args)
                        })
                    })
                    .await
                    .map_err(|e| {
                        TaskExit::Error(McpError::internal_error(
                            format!("tool worker panicked: {e}"),
                            None,
                        ))
                    })?;
                    if !is_mutating_task && ctx.is_cancel_requested() {
                        return Err(TaskExit::Cancelled);
                    }
                    Ok(res)
                })
            },
        );
        CallToolResponse::Task(CreateTaskResult::new(task))
    }
}

fn extract_http_trace_id(context: &RequestContext<RoleServer>) -> Option<String> {
    context
        .extensions
        .get::<::http::request::Parts>()
        .and_then(|parts| parts.headers.get("x-request-id"))
        .and_then(|val| val.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 64)
        .map(ToOwned::to_owned)
}

impl ServerHandler for TwoBrainMcp {
    fn get_info(&self) -> ServerConfig {
        let base = ServerCapabilities::builder()
            .enable_tools()
            .enable_prompts()
            .enable_resources()
            .enable_completions();
        let subscribe_available = self.resource_updates.is_some()
            && !self
                .policy
                .egress
                .as_ref()
                .is_some_and(EgressPolicy::is_egress_blocked);
        let with_sub = if subscribe_available {
            base.enable_resources_subscribe()
        } else {
            base
        };
        let capabilities = with_sub
            .enable_skills_with_directory_read()
            .enable_tasks()
            .build();
        ServerConfig::new(capabilities)
            .with_server_info(Implementation::new("2brain", env!("CARGO_PKG_VERSION")))
            .with_instructions(SERVER_INSTRUCTIONS)
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(SUPPORTED_PROTOCOL_VERSIONS)
    }

    async fn complete(
        &self,
        request: CompleteRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CompleteResult, McpError> {
        completions::handle_complete(self, request)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(self.tools.to_vec()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let empty = Map::new();
        let raw_args = request.arguments.as_ref().unwrap_or(&empty).clone();
        let raw_name = request.name.into_owned();

        // Resolve facade routing FIRST so raw tool names can never bypass `--tools facade` via
        // SEP-2663 `async_task` AND `tb_analyze` properly supports async tasks & elicitation.
        let (name, args) = match self.resolve_entrypoint(&raw_name, &raw_args) {
            Ok(pair) => pair,
            Err(early) => return Ok(CallToolResponse::Complete(early)),
        };

        let trace_id = extract_http_trace_id(&context);
        let wants_async_task = args
            .get("async_task")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let client_supports_tasks = context
            .client_capabilities()
            .is_some_and(|caps| caps.supports_tasks());

        if wants_async_task && client_supports_tasks && is_cognitive_tool(&name) {
            return Ok(self.spawn_cognitive_async_task(name, args, trace_id));
        }

        let result = self
            .dispatch_cancellable_blocking((name, args), context.ct.clone(), trace_id)
            .await;
        Ok(CallToolResponse::Complete(result))
    }

    async fn get_task(
        &self,
        request: GetTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetTaskResult, McpError> {
        let detailed = self.tasks.get_task(&request.task_id)?;
        Ok(GetTaskResult::new(detailed))
    }

    async fn update_task(
        &self,
        request: UpdateTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        self.tasks
            .update_task(&request.task_id, request.input_responses)
    }

    async fn cancel_task(
        &self,
        request: CancelTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        self.tasks.cancel_task(&request.task_id)
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, McpError> {
        let prompts = vec![
            Prompt::new(
                "recall",
                Some(
                    "Orient, search, widen, read whole, answer with citations and explicit uncertainty.",
                ),
                Some(vec![PromptArgument::new("question").with_required(true)]),
            ),
            Prompt::new(
                "intake",
                Some(
                    "Check existing notes, choose type honestly, write with full-read CAS, verify diagnostics.",
                ),
                Some(vec![PromptArgument::new("record").with_required(true)]),
            ),
            Prompt::new(
                "handoff",
                Some(
                    "Decisions, cited evidence paths, unverified items, and concrete next tool action.",
                ),
                Some(vec![PromptArgument::new("state").with_required(true)]),
            ),
        ];
        Ok(ListPromptsResult::with_all_items(prompts))
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, McpError> {
        self.require_egress_allowed()?;
        let text = match request.name.as_str() {
            "recall" => {
                "Orient via tb_overview/tb_types, search via tb_search/tb_grep, read whole via tb_content, answer with citations."
            }
            "intake" => {
                "Search existing notes, verify schema via tb_types/tb_type, write via full-read CAS, confirm with tb_diagnostics."
            }
            "handoff" => {
                "List decisions, evidence paths, unverified checks, and one concrete next tool action."
            }
            other => {
                return Err(McpError::invalid_params(
                    format!("unknown prompt '{other}'"),
                    None,
                ));
            }
        };
        Ok(GetPromptResponse::Complete(GetPromptResult::new(vec![
            PromptMessage::new_text(Role::User, text),
        ])))
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        self.require_egress_allowed()?;
        let mut resources = vec![
            Resource::new("2brain://workflow/answer-shape", "Answer shape")
                .with_mime_type("text/markdown")
                .with_description("The six-part answer contract and honesty standard"),
            Resource::new("2brain://workflow/write-gates", "Write gates")
                .with_mime_type("text/markdown")
                .with_description("Fail-closed write gate stages and recovery rules"),
        ];
        let catalog = self.skill_catalog();
        for skill in catalog.list() {
            for f in &skill.files {
                resources.push(
                    Resource::new(&f.uri, &skill.name)
                        .with_mime_type(&f.mime_type)
                        .with_description(&skill.description),
                );
            }
        }
        Ok(ListResourcesResult::with_all_items(resources))
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        self.require_egress_allowed()?;
        let tmpl = ResourceTemplate::new("2brain://{repo}/{path}", "Workspace note")
            .with_mime_type("text/markdown")
            .with_description(
                "Subscribable typed Markdown note inside a 2brain workspace member repository",
            );
        Ok(ListResourceTemplatesResult::with_all_items(vec![tmpl]))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        self.require_egress_allowed()?;
        let uri = request.uri.as_str();
        if uri == "2brain://workflow/answer-shape" {
            return Ok(ReadResourceResponse::Complete(ReadResourceResult::new(
                vec![
                    ResourceContents::text(WORKFLOW_ANSWER_SHAPE, uri)
                        .with_mime_type("text/markdown"),
                ],
            )));
        }
        if uri == "2brain://workflow/write-gates" {
            return Ok(ReadResourceResponse::Complete(ReadResourceResult::new(
                vec![
                    ResourceContents::text(WORKFLOW_WRITE_GATES, uri)
                        .with_mime_type("text/markdown"),
                ],
            )));
        }
        if uri.starts_with("2brain://") {
            let loc =
                parse_note_resource_uri(uri).map_err(|e| McpError::invalid_params(e, None))?;
            if let Some(ref egress) = self.policy.egress
                && egress.is_repo_revoked(&loc.repo)
            {
                return Err(McpError::invalid_request(
                    format!(
                        "policy/revoked: access to repository '{}' is revoked by launch policy",
                        loc.repo
                    ),
                    None,
                ));
            }
            let args = json!({ "repo": loc.repo, "path": loc.path })
                .as_object()
                .expect("object")
                .clone();
            let val = self
                .dispatcher
                .call_read("content", &args)
                .map_err(|e| match e {
                    AppError::NotFound(msg) => McpError::resource_not_found(msg, None),
                    other => McpError::internal_error(other.to_string(), None),
                })?;
            let text = val
                .get("content")
                .and_then(|c| c.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("");
            return Ok(ReadResourceResponse::Complete(ReadResourceResult::new(
                vec![ResourceContents::text(text, uri).with_mime_type("text/markdown")],
            )));
        }
        if uri.starts_with("skill://") {
            let catalog = self.skill_catalog();
            if let Some(sf) = catalog.read_file(uri) {
                return Ok(ReadResourceResponse::Complete(ReadResourceResult::new(
                    vec![
                        ResourceContents::text(&sf.content, &sf.uri).with_mime_type(&sf.mime_type),
                    ],
                )));
            }
            return Err(McpError::resource_not_found(
                format!("unknown skill resource '{uri}'"),
                None,
            ));
        }
        Err(McpError::resource_not_found(
            format!("unknown resource '{uri}'"),
            None,
        ))
    }

    fn accepted_subscription_filter(
        &self,
        requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        // Fail closed when no live watcher hub is attached or external egress is blocked.
        self.resource_updates.as_ref()?;
        if let Some(ref egress) = self.policy.egress
            && egress.is_egress_blocked()
        {
            return None;
        }
        let mut accepted_uris = Vec::new();
        if let Some(ref uris) = requested.resource_subscriptions {
            for uri in uris {
                let Ok(loc) = parse_note_resource_uri(uri) else {
                    continue;
                };
                if let Some(ref egress) = self.policy.egress
                    && egress.is_repo_revoked(&loc.repo)
                {
                    continue;
                }
                if accepted_uris.len() < MAX_RESOURCE_SUBSCRIPTIONS && !accepted_uris.contains(uri)
                {
                    accepted_uris.push(uri.clone());
                }
            }
        }
        let mut filter = SubscriptionFilter::new();
        if !accepted_uris.is_empty() {
            filter.resource_subscriptions = Some(accepted_uris);
        }
        Some(filter)
    }

    async fn listen(&self, context: SubscriptionContext) -> Result<(), McpError> {
        self.require_egress_allowed()?;
        let Some(ref hub) = self.resource_updates else {
            return Err(McpError::invalid_request(
                "subscriptions/listen is unavailable without an active workspace watcher",
                None,
            ));
        };
        let accepted: HashSet<String> = context
            .accepted()
            .resource_subscriptions
            .clone()
            .unwrap_or_default()
            .into_iter()
            .collect();
        if accepted.is_empty() {
            context.cancelled().await;
            return Ok(());
        }
        let mut rx = hub.subscribe();
        loop {
            tokio::select! {
                () = context.cancelled() => break,
                recv = rx.recv() => {
                    let keep_running = match recv {
                        Ok(uri) if uri == subscriptions::LAGGED_SENTINEL => {
                            self.resync_accepted_subscriptions(&accepted, &context).await
                        }
                        Ok(uri) => {
                            self.forward_subscription_update(uri, &accepted, &context).await
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            self.resync_accepted_subscriptions(&accepted, &context).await
                        }
                        Err(broadcast::error::RecvError::Closed) => false,
                    };
                    if !keep_running {
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    async fn subscribe(
        &self,
        request: SubscribeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        self.require_egress_allowed()?;
        if self.resource_updates.is_none() {
            return Err(McpError::invalid_request(
                "resources/subscribe is unavailable without an active workspace watcher",
                None,
            ));
        }
        let loc =
            parse_note_resource_uri(&request.uri).map_err(|e| McpError::invalid_params(e, None))?;
        if let Some(ref egress) = self.policy.egress
            && egress.is_repo_revoked(&loc.repo)
        {
            return Err(McpError::invalid_request(
                format!(
                    "policy/revoked: subscription to repository '{}' is revoked by launch policy",
                    loc.repo
                ),
                None,
            ));
        }
        let canonical_uri = note_resource_uri(&loc);
        {
            let mut guard = self
                .legacy_subscriptions
                .lock()
                .map_err(|_| McpError::internal_error("subscription registry poisoned", None))?;
            guard
                .add(canonical_uri, context.peer)
                .map_err(|e| McpError::invalid_request(e, None))?;
        }
        self.ensure_legacy_fanout_running();
        Ok(())
    }

    async fn unsubscribe(
        &self,
        request: UnsubscribeRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        let key = parse_note_resource_uri(&request.uri)
            .map(|loc| note_resource_uri(&loc))
            .unwrap_or(request.uri);
        if let Ok(mut guard) = self.legacy_subscriptions.lock() {
            guard.remove(&key);
        }
        Ok(())
    }

    async fn list_skills(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListSkillsResult, McpError> {
        self.require_egress_allowed()?;
        let catalog = self.skill_catalog();
        let skills: Vec<Skill> = catalog.list().map(to_rmcp_skill).collect();
        Ok(ListSkillsResult::with_all_items(skills))
    }

    async fn get_skill(
        &self,
        request: GetSkillRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetSkillResult, McpError> {
        self.require_egress_allowed()?;
        let catalog = self.skill_catalog();
        let Some(entry) = catalog.get(&request.uri) else {
            return Err(McpError::resource_not_found(
                format!("unknown skill '{}'", request.uri),
                None,
            ));
        };
        Ok(GetSkillResult::new(to_rmcp_skill(entry))
            .with_ttl_ms(300_000)
            .with_cache_scope(CacheScope::Private))
    }

    async fn read_resource_directory(
        &self,
        request: ReadResourceDirectoryRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceDirectoryResult, McpError> {
        self.require_egress_allowed()?;
        let catalog = self.skill_catalog();
        let Some(files) = catalog.read_directory(&request.uri) else {
            return Err(McpError::resource_not_found(
                format!("unknown skill directory '{}'", request.uri),
                None,
            ));
        };
        let resources: Vec<Resource> = files
            .iter()
            .map(|f| Resource::new(&f.uri, &f.relative_path).with_mime_type(&f.mime_type))
            .collect();
        Ok(ListResourcesResult::with_all_items(resources))
    }
}

fn to_rmcp_skill(entry: &tb_skills::SkillEntry) -> Skill {
    let frontmatter = SkillFrontmatter::new(&entry.name, &entry.description)
        .with_field("source", entry.source.clone());
    let resources = SkillResources::Files(
        entry
            .files
            .iter()
            .map(|f| SkillResource::new(&f.uri, &f.digest, f.size))
            .collect(),
    );
    Skill::new(&entry.uri, frontmatter, resources)
}

pub(crate) fn ok_json(value: Value) -> CallToolResult {
    let text = serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_owned());
    let mut res = CallToolResult::success(vec![ContentBlock::text(text)]);
    res.structured_content = Some(value);
    res
}

pub(crate) fn err_text(msg: impl Into<String>) -> CallToolResult {
    let text = msg.into();
    let (reason_code, recovery_hint) = schemas::classify_error_with_hint(&text);
    let visible_text = if text.contains(recovery_hint) {
        text.clone()
    } else {
        format!("{text} | hint: {recovery_hint}")
    };
    let mut res = CallToolResult::error(vec![ContentBlock::text(visible_text)]);
    res.structured_content = Some(json!({
        "error": text,
        "reason_code": reason_code,
        "recovery_hint": recovery_hint,
    }));
    res
}

fn build_review_decision_elicitation(id_label: &str) -> Result<InputRequest, String> {
    let schema: ElicitationSchema = serde_json::from_value(json!({
        "type": "object",
        "properties": {
            "decision": {
                "type": "string",
                "enum": ["accept", "dismiss", "defer", "keep_separate"],
                "description": "Resolution for this ResearchQuestion or Contradiction"
            },
            "rationale": {
                "type": "string",
                "description": "Short rationale persisted in Negative Memory (D11)"
            }
        },
        "required": ["decision"]
    }))
    .map_err(|e| format!("invalid elicitation schema: {e}"))?;
    Ok(InputRequest::Elicitation(ElicitRequest::new(
        ElicitRequestParams::FormElicitationParams {
            meta: None,
            message: format!("Confirm D11 review decision for '{id_label}'"),
            requested_schema: schema,
        },
    )))
}

pub(crate) fn map_app(res: Result<Value, AppError>) -> CallToolResult {
    match res {
        Ok(v) => ok_json(v),
        Err(e) => err_text(e.to_string()),
    }
}

pub(crate) fn map_mutation(res: Result<tb_app::IdempotentOutcome, AppError>) -> CallToolResult {
    match res {
        Ok(out) => ok_json(out.payload),
        Err(e) => err_text(e.to_string()),
    }
}

pub(crate) fn opt_str<'a>(args: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

pub(crate) fn req_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    opt_str(args, key).ok_or_else(|| format!("policy/arguments: '{key}' is required"))
}

pub(crate) fn opt_usize(args: &Map<String, Value>, key: &str, default: usize) -> usize {
    args.get(key)
        .and_then(Value::as_u64)
        .map_or(default, |v| usize::try_from(v).unwrap_or(usize::MAX))
}

fn make_tool_for_spec(spec: &ToolSpec, input_schema: Arc<Map<String, Value>>) -> Tool {
    let mut tool = Tool::new(spec.name, spec.description, input_schema);
    tool.annotations = Some(spec.annotations());
    tool
}

/// Build the active tool catalogue driven directly from [`catalog::TOOL_CATALOG`].
/// Preserves exact 38 read-only / 54 core / +16 cognitive / +1 ingest / +5 workflow counts.
fn build_tool_catalog(policy: &LaunchPolicy) -> Vec<Tool> {
    catalog::TOOL_CATALOG
        .iter()
        .filter(|spec| spec.is_enabled(policy))
        .map(|spec| {
            let schema = match policy.tools_mode {
                ToolsMode::Concise => schemas::compact_schema_for(spec.name),
                ToolsMode::Full | ToolsMode::Facade => schemas::full_schema_for(spec.name),
            };
            make_tool_for_spec(spec, schema)
        })
        .collect()
}

const WORKFLOW_ANSWER_SHAPE: &str = "# Answer shape\n\n1. Direct answer first.\n2. Backing cited by (repo, path) from full tb_content reads.\n3. Implications in reader vocabulary.\n4. Tensions stated explicitly.\n5. Concrete next explorations.\n6. Sources consulted with counts.\n";

const WORKFLOW_WRITE_GATES: &str = "# Write gates\n\nFail-closed order: launch_grant -> arguments -> path_scope -> member_grant -> prior_read (whole file only, SEM-02; stateful ReadLedger or stateless HMAC read_receipt) -> freshness (expected_hash CAS).\n";
