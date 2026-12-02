//! Driving adapter: MCP 2.0 (`2026-07-28` stateless core + legacy handshake),
//! SEP-2640 Skills (`skills/list`, `skills/get`, `resources/directory/read`),
//! 38/54 progressive tool surface, stateful `ReadLedger` AND stateless HMAC-SHA256
//! `read_receipt` fail-closed SEM-02 write gate.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

pub mod budget;
pub mod catalog;
pub mod facade;
pub mod http;
pub mod ring;
pub mod savings;
pub mod schemas;

pub use catalog::{
    CatalogSummary, FacadeRouter, TOOL_CATALOG, ToolSpec, ToolTier, catalog_summary,
};
pub use http::{BoundHttpServer, HttpServerConfig};

use rmcp::model::{
    CacheScope, CallToolRequestParams, CallToolResponse, CallToolResult, CancelTaskParams,
    ContentBlock, CreateTaskResult, ElicitRequest, ElicitRequestParams, ElicitationSchema,
    GetPromptRequestParams, GetPromptResponse, GetPromptResult, GetSkillRequestParams,
    GetSkillResult, GetTaskParams, GetTaskResult, Implementation, InputRequest, ListPromptsResult,
    ListResourceTemplatesResult, ListResourcesResult, ListSkillsResult, ListToolsResult,
    PaginatedRequestParams, Prompt, PromptArgument, PromptMessage, ProtocolVersion,
    ReadResourceDirectoryRequestParams, ReadResourceDirectoryResult, ReadResourceRequestParams,
    ReadResourceResponse, ReadResourceResult, Resource, ResourceContents, ResourceTemplate,
    ResourceUpdatedNotificationParam, Role, ServerCapabilities, ServerConfig, Skill,
    SkillFrontmatter, SkillResource, SkillResources, SubscribeRequestParams, SubscriptionFilter,
    Tool, UnsubscribeRequestParams, UpdateTaskParams,
};
use rmcp::service::{Peer, RequestContext, SubscriptionContext};
use rmcp::task_manager::{TaskExit, TaskManager, TaskOptions};
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler, ServiceExt};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tb_app::{
    AppDispatcher, AppError, Postcondition, ProcedureSpec, ProcedureStep, TaskScopeGuard,
    TaskStorePort, VaultSnapshot,
};
use tb_contracts::{Locator, TaskPacket};
use tb_skills::SkillCatalog;
use thiserror::Error;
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

const READ_RECEIPT_TTL_SECS: u64 = 900;
const RISK_ACK_TTL_SECS: u64 = 4 * 3600;
const MAX_CONCURRENT_TASKS: usize = 8;
const MAX_RESOURCE_SUBSCRIPTIONS: usize = 1024;
const RESOURCE_EVENT_BUFFER: usize = 256;

/// Broadcast hub connecting workspace watchers and mutations to MCP resource subscribers
/// (`resources/subscribe` and MCP 2.0 `subscriptions/listen` -> `notifications/resources/updated`).
#[derive(Clone, Debug)]
pub struct ResourceUpdateHub {
    tx: broadcast::Sender<String>,
}

impl Default for ResourceUpdateHub {
    fn default() -> Self {
        Self::new()
    }
}

impl ResourceUpdateHub {
    #[must_use]
    pub fn new() -> Self {
        let (tx, _rx) = broadcast::channel(RESOURCE_EVENT_BUFFER);
        Self { tx }
    }

    /// Publish an updated resource URI (`2brain://<repo>/<path>`).
    pub fn notify_uri(&self, uri: impl Into<String>) {
        let _ = self.tx.send(uri.into());
    }

    /// Publish an updated workspace note locator as `2brain://<repo>/<path>`.
    pub fn notify_locator(&self, locator: &Locator) {
        self.notify_uri(note_resource_uri(locator));
    }

    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.tx.subscribe()
    }
}

/// Format a workspace [`Locator`] as its canonical MCP resource URI (`2brain://<repo>/<path>`).
#[must_use]
pub fn note_resource_uri(locator: &Locator) -> String {
    format!("2brain://{}/{}", locator.repo, locator.path)
}

/// Parse and validate a `2brain://<repo>/<path>` resource URI into a canonical [`Locator`].
pub fn parse_note_resource_uri(uri: &str) -> Result<Locator, String> {
    let rest = uri
        .strip_prefix("2brain://")
        .ok_or_else(|| format!("unsupported resource URI scheme in '{uri}'"))?;
    let (repo, path) = rest.split_once('/').ok_or_else(|| {
        format!("malformed resource URI '{uri}' (expected 2brain://<repo>/<path>)")
    })?;
    if repo == "workflow" {
        return Err(format!(
            "'{uri}' is a static workflow resource, not a subscribable note"
        ));
    }
    Locator::new(repo, path).map_err(|e| format!("invalid resource URI '{uri}': {e}"))
}

#[derive(Default)]
struct LegacySubscriptionStore {
    /// Session-scoped URI -> subscribed server peer.
    by_uri: HashMap<String, Peer<RoleServer>>,
}

impl LegacySubscriptionStore {
    fn add(&mut self, uri: String, peer: Peer<RoleServer>) -> Result<(), String> {
        if !self.by_uri.contains_key(&uri) && self.by_uri.len() >= MAX_RESOURCE_SUBSCRIPTIONS {
            return Err(format!(
                "policy/subscription_quota: at most {MAX_RESOURCE_SUBSCRIPTIONS} active resource subscriptions permitted"
            ));
        }
        self.by_uri.insert(uri, peer);
        Ok(())
    }

    fn remove(&mut self, uri: &str) {
        self.by_uri.remove(uri);
    }

    fn peer_for(&self, uri: &str) -> Option<Peer<RoleServer>> {
        self.by_uri.get(uri).cloned()
    }
}

fn is_mutating_tool(name: &str) -> bool {
    catalog::is_mutating_tool(name)
}

fn is_cognitive_tool(name: &str) -> bool {
    catalog::is_cognitive_tool(name)
}

#[derive(Debug, Error)]
pub enum McpServerError {
    #[error("MCP transport error: {0}")]
    Transport(String),
}

/// Tool list schema verbosity (`--tools full|concise|facade`, default `full`, `ADR-0010`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ToolsMode {
    /// Complete JSON Schema (`inputSchema`) for every advertised tool (default — Pit of Success).
    #[default]
    Full,
    /// Compact typed schemas (`type`, `required`, typed `properties` with nested prose
    /// `description` strings stripped); `tb_describe_tool` and `tb_search_tools` always emit
    /// their complete `inputSchema`.
    Concise,
    /// Ultra-compact 2–4 effect-partitioned domain routers (`tb_query`, `tb_help`, `tb_mutate`,
    /// `tb_analyze`).
    Facade,
}

impl ToolsMode {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "full" => Ok(Self::Full),
            "concise" => Ok(Self::Concise),
            "facade" => Ok(Self::Facade),
            other => Err(format!(
                "invalid --tools '{other}' (expected 'full', 'concise', or 'facade')"
            )),
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Concise => "concise",
            Self::Facade => "facade",
        }
    }
}

/// Output representation for MCP tool results (`--payload both|text|structured`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PayloadMode {
    #[default]
    Both,
    Text,
    Structured,
}

impl PayloadMode {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "both" => Ok(Self::Both),
            "text" => Ok(Self::Text),
            "structured" => Ok(Self::Structured),
            other => Err(format!(
                "invalid --payload '{other}' (expected both|text|structured)"
            )),
        }
    }
}

/// Fail-closed repository revocation & provider egress boundary policy (`--policy <file>`, Issue #7 R24 / AE24).
#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
#[serde(default)]
pub struct EgressPolicy {
    /// If non-empty, ONLY these repository slugs may be read or mutated.
    pub allowed_repos: Vec<String>,
    /// Repositories explicitly revoked (always denied, takes precedence over `allowed_repos`).
    pub revoked_repos: Vec<String>,
    /// Named destination label (e.g. `"local"`, `"cloud-llm"`). Defaults to `"local"`.
    pub egress_destination: String,
    /// When `false` (default), non-local destinations are blocked fail-closed.
    pub allow_external_egress: bool,
    /// Optional path to a hash-chained JSONL audit log file.
    pub audit_log_path: Option<String>,
}

impl EgressPolicy {
    #[must_use]
    pub fn is_repo_revoked(&self, repo: &str) -> bool {
        if self.revoked_repos.iter().any(|r| r == repo) {
            return true;
        }
        !self.allowed_repos.is_empty() && !self.allowed_repos.iter().any(|r| r == repo)
    }

    #[must_use]
    pub fn has_repo_restrictions(&self) -> bool {
        !self.revoked_repos.is_empty() || !self.allowed_repos.is_empty()
    }

    #[must_use]
    pub fn is_egress_blocked(&self) -> bool {
        let dest = self.egress_destination.trim();
        !dest.is_empty() && !dest.eq_ignore_ascii_case("local") && !self.allow_external_egress
    }

    #[must_use]
    pub fn destination_label(&self) -> &str {
        let dest = self.egress_destination.trim();
        if dest.is_empty() { "local" } else { dest }
    }
}

/// Driven port for appending hash-chained audit records from MCP mutations and policy refusals.
pub trait AuditRecorder: Send + Sync {
    /// Fail-closed preflight check before executing a mutation (ensures log is lockable and intact).
    fn check_ready(&self) -> Result<(), String> {
        Ok(())
    }

    fn record(
        &self,
        principal: &str,
        tool: &str,
        repo: &str,
        path: &str,
        outcome: &str,
        reason_code: &str,
    ) -> Result<(), String>;
}

/// Launch-time capability grants (fail-closed by default).
#[derive(Clone, Debug, Default)]
pub struct LaunchPolicy {
    pub allow_mutations: bool,
    pub allow_composition: bool,
    pub allow_workspace_shape: bool,
    pub allow_ingest: bool,
    pub allow_workflows: bool,
    pub outcome_registry: bool,
    pub allow_cognitive: bool,
    pub require_risk_ack: bool,
    pub tools_mode: ToolsMode,
    pub payload_mode: PayloadMode,
    pub principal: Option<String>,
    pub egress: Option<EgressPolicy>,
}

#[derive(Clone, Debug)]
struct ArmedRead {
    short_hash: String,
    sha256: String,
}

/// Process-local ledger of complete, non-truncated `tb_content` reads (SEM-02).
#[derive(Default)]
struct ReadLedger {
    armed: HashMap<(String, String), ArmedRead>,
}

impl ReadLedger {
    fn record_whole_read(&mut self, repo: &str, path: &str, short_hash: String, sha256: String) {
        self.armed.insert(
            (repo.to_owned(), path.to_owned()),
            ArmedRead { short_hash, sha256 },
        );
    }

    fn invalidate(&mut self, repo: &str, path: &str) {
        self.armed.remove(&(repo.to_owned(), path.to_owned()));
    }

    fn verify_write(&self, repo: &str, path: &str, expected_hash: &str) -> Result<(), String> {
        let Some(armed) = self.armed.get(&(repo.to_owned(), path.to_owned())) else {
            return Err(
                "policy/prior_read: read this file whole with tb_content before writing it (partial reads do not arm writes)".to_owned(),
            );
        };
        if expected_hash != armed.short_hash && !expected_hash.eq_ignore_ascii_case(&armed.sha256) {
            return Err(format!(
                "policy/freshness: expected_hash '{}' does not match the last whole read '{}'",
                expected_hash, armed.short_hash
            ));
        }
        Ok(())
    }
}

/// Stateless HMAC-SHA256 signer for MCP 2.0 `read_receipt` tokens.
#[derive(Clone)]
struct ReceiptSigner {
    key: [u8; 32],
}

impl ReceiptSigner {
    fn try_ephemeral() -> Result<Self, McpServerError> {
        let mut key = [0u8; 32];
        getrandom::fill(&mut key).map_err(|e| {
            McpServerError::Transport(format!("OS CSPRNG entropy unavailable: {e}"))
        })?;
        Ok(Self { key })
    }

    fn sign(&self, repo: &str, path: &str, short_hash: &str, sha256: &str) -> String {
        let exp = now_unix_secs().saturating_add(READ_RECEIPT_TTL_SECS);
        let payload = format!("v1|{exp}|{repo}|{path}|{short_hash}|{sha256}|whole");
        let tag = hmac_sha256_hex(&self.key, payload.as_bytes());
        format!("{payload}|{tag}")
    }

    fn verify(
        &self,
        token: &str,
        repo: &str,
        path: &str,
        expected_hash: &str,
    ) -> Result<(), String> {
        let Some((payload, tag)) = token.rsplit_once('|') else {
            return Err("policy/prior_read: malformed read_receipt".to_owned());
        };
        let expected_tag = hmac_sha256_hex(&self.key, payload.as_bytes());
        if !ct_eq(tag.as_bytes(), expected_tag.as_bytes()) {
            return Err("policy/prior_read: invalid read_receipt signature".to_owned());
        }
        let parts: Vec<&str> = payload.split('|').collect();
        if parts.len() != 7 || parts[0] != "v1" || parts[6] != "whole" {
            return Err("policy/prior_read: invalid read_receipt payload".to_owned());
        }
        let exp: u64 = parts[1]
            .parse()
            .map_err(|_| "policy/prior_read: invalid read_receipt expiry".to_owned())?;
        if now_unix_secs() > exp {
            return Err(
                "policy/prior_read: read_receipt expired; re-read with tb_content".to_owned(),
            );
        }
        if parts[2] != repo || parts[3] != path {
            return Err(
                "policy/prior_read: read_receipt does not match target (repo, path)".to_owned(),
            );
        }
        if expected_hash != parts[4] && !expected_hash.eq_ignore_ascii_case(parts[5]) {
            return Err("policy/freshness: expected_hash does not match read_receipt".to_owned());
        }
        Ok(())
    }

    fn risk_ack_mac_input(
        exp: u64,
        op: &str,
        repo: &str,
        target: &str,
        new_target: Option<&str>,
        binding_a: &str,
        binding_b: &str,
    ) -> Vec<u8> {
        let mut buf = Vec::with_capacity(160);
        let push_lp = |out: &mut Vec<u8>, s: &str| {
            let bytes = s.as_bytes();
            out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
            out.extend_from_slice(bytes);
        };
        push_lp(&mut buf, "ra2");
        buf.extend_from_slice(&exp.to_le_bytes());
        push_lp(&mut buf, op);
        push_lp(&mut buf, repo);
        push_lp(&mut buf, target);
        match new_target {
            Some(nt) => {
                buf.push(1);
                push_lp(&mut buf, nt);
            }
            None => buf.push(0),
        }
        push_lp(&mut buf, binding_a);
        push_lp(&mut buf, binding_b);
        buf
    }

    /// Issue a short-lived HMAC-SHA256 `risk_ack_token` bound to
    /// `(op, repo, target, new_target, binding_a, binding_b)`.
    /// Length-prefixed MAC input prevents delimiter-injection forgery (Rule #9).
    fn sign_risk_ack(
        &self,
        op: &str,
        repo: &str,
        target: &str,
        new_target: Option<&str>,
        binding_a: &str,
        binding_b: &str,
    ) -> String {
        let exp = now_unix_secs().saturating_add(RISK_ACK_TTL_SECS);
        let mac_in =
            Self::risk_ack_mac_input(exp, op, repo, target, new_target, binding_a, binding_b);
        let tag = hmac_sha256_hex(&self.key, &mac_in);
        format!("ra2|{exp}|{binding_a}|{binding_b}|{tag}")
    }

    fn verify_risk_ack_file(
        &self,
        token: &str,
        op: &str,
        repo: &str,
        path: &str,
        new_path: Option<&str>,
        expected_hash: &str,
    ) -> Result<(), String> {
        let parts: Vec<&str> = token.split('|').collect();
        if parts.len() != 5 || parts[0] != "ra2" {
            return Err("policy/risk_ack: malformed risk_ack_token".to_owned());
        }
        let exp: u64 = parts[1]
            .parse()
            .map_err(|_| "policy/risk_ack: invalid risk_ack_token expiry".to_owned())?;
        let short_hash = parts[2];
        let sha256 = parts[3];
        let tag = parts[4];
        let mac_in = Self::risk_ack_mac_input(exp, op, repo, path, new_path, short_hash, sha256);
        let expected_tag = hmac_sha256_hex(&self.key, &mac_in);
        if !ct_eq(tag.as_bytes(), expected_tag.as_bytes()) {
            return Err(
                "policy/risk_ack: invalid risk_ack_token signature or mismatched (op, repo, path, new_path)"
                    .to_owned(),
            );
        }
        if now_unix_secs() > exp {
            return Err(
                "policy/risk_ack: risk_ack_token expired; re-run tb_preview_mutation".to_owned(),
            );
        }
        if expected_hash != short_hash && !expected_hash.eq_ignore_ascii_case(sha256) {
            return Err(
                "policy/risk_ack: risk_ack_token does not match target expected_hash; re-run tb_preview_mutation"
                    .to_owned(),
            );
        }
        Ok(())
    }

    fn verify_risk_ack_rename_type(
        &self,
        token: &str,
        repo: &str,
        old_name: &str,
        new_name: &str,
    ) -> Result<(), String> {
        let parts: Vec<&str> = token.split('|').collect();
        if parts.len() != 5 || parts[0] != "ra2" {
            return Err("policy/risk_ack: malformed risk_ack_token".to_owned());
        }
        let exp: u64 = parts[1]
            .parse()
            .map_err(|_| "policy/risk_ack: invalid risk_ack_token expiry".to_owned())?;
        let binding_a = parts[2];
        let binding_b = parts[3];
        let tag = parts[4];
        // Case-sensitive binding on BOTH old_name and new_name via MAC input + exact check.
        let mac_in = Self::risk_ack_mac_input(
            exp,
            "rename_type",
            repo,
            old_name,
            Some(new_name),
            binding_a,
            binding_b,
        );
        let expected_tag = hmac_sha256_hex(&self.key, &mac_in);
        if !ct_eq(tag.as_bytes(), expected_tag.as_bytes()) {
            return Err(
                "policy/risk_ack: invalid risk_ack_token signature or mismatched (repo, old_name, new_name)"
                    .to_owned(),
            );
        }
        if now_unix_secs() > exp {
            return Err(
                "policy/risk_ack: risk_ack_token expired; re-run tb_preview_mutation".to_owned(),
            );
        }
        if binding_a != new_name {
            return Err(
                "policy/risk_ack: risk_ack_token does not match exact case-sensitive new_name"
                    .to_owned(),
            );
        }
        Ok(())
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// RFC 2104 HMAC-SHA256 over pure `sha2` (zero extra dependencies).
fn hmac_sha256_hex(key: &[u8; 32], data: &[u8]) -> String {
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..32 {
        ipad[i] ^= key[i];
        opad[i] ^= key[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let digest = outer.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Thin driving MCP adapter over [`AppDispatcher`] (in-process OR Unix-socket daemon) + [`SkillCatalog`].
#[derive(Clone)]
pub struct TwoBrainMcp {
    dispatcher: Arc<dyn AppDispatcher>,
    policy: LaunchPolicy,
    ledger: Arc<Mutex<ReadLedger>>,
    ring: Arc<Mutex<ring::ResponseRing>>,
    savings: Arc<Mutex<savings::SavingsLedger>>,
    signer: ReceiptSigner,
    tools: Arc<Vec<Tool>>,
    underlying_tools: Arc<Vec<Tool>>,
    tasks: TaskManager,
    task_slots: Arc<Semaphore>,
    audit: Option<Arc<dyn AuditRecorder>>,
    task_store: Option<Arc<dyn TaskStorePort>>,
    resource_updates: Option<ResourceUpdateHub>,
    local_mutation_notifications: bool,
    legacy_subscriptions: Arc<Mutex<LegacySubscriptionStore>>,
    legacy_fanout_started: Arc<AtomicBool>,
    session_cancel: CancellationToken,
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
        let underlying_tools = Arc::new(build_tool_catalog(&policy));
        let tools = if policy.tools_mode == ToolsMode::Facade {
            Arc::new(facade::build_facade_catalog(&policy))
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
    /// HTTP session its own `LegacySubscriptionStore`, `CancellationToken`, and fan-out lifecycle.
    #[must_use]
    pub fn for_session(&self) -> Self {
        let session_cancel = CancellationToken::new();
        let session_guard = Arc::new(session_cancel.clone().drop_guard());
        let mut cloned = self.clone();
        cloned.ring = Arc::new(Mutex::new(ring::ResponseRing::default()));
        cloned.savings = Arc::new(Mutex::new(savings::SavingsLedger::default()));
        cloned.legacy_subscriptions = Arc::new(Mutex::new(LegacySubscriptionStore::default()));
        cloned.legacy_fanout_started = Arc::new(AtomicBool::new(false));
        cloned.session_cancel = session_cancel;
        cloned._session_guard = session_guard;
        cloned
    }

    fn ensure_legacy_fanout_running(&self) {
        let Some(ref hub) = self.resource_updates else {
            return;
        };
        if self.legacy_fanout_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut rx = hub.subscribe();
        let weak_subs: Weak<Mutex<LegacySubscriptionStore>> =
            Arc::downgrade(&self.legacy_subscriptions);
        let cancel = self.session_cancel.clone();
        let egress = self.policy.egress.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = cancel.cancelled() => break,
                    recv = rx.recv() => match recv {
                        Ok(uri) => {
                            // Defense-in-depth: never emit notifications for a revoked repository.
                            if let Some(ref pol) = egress {
                                if pol.is_egress_blocked() {
                                    continue;
                                }
                                if let Ok(loc) = parse_note_resource_uri(&uri)
                                    && pol.is_repo_revoked(&loc.repo)
                                {
                                    continue;
                                }
                            }
                            let Some(subs) = weak_subs.upgrade() else {
                                break;
                            };
                            let peer = subs.lock().ok().and_then(|s| s.peer_for(&uri));
                            let Some(peer) = peer else {
                                continue;
                            };
                            if peer
                                .notify_resource_updated(ResourceUpdatedNotificationParam::new(
                                    uri.clone(),
                                ))
                                .await
                                .is_err()
                                && let Ok(mut guard) = subs.lock()
                            {
                                guard.remove(&uri);
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        });
    }

    fn notify_mutated_uri_if_needed(
        &self,
        name: &str,
        args: &Map<String, Value>,
        res: &CallToolResult,
    ) {
        if !self.local_mutation_notifications
            || res.is_error == Some(true)
            || !is_mutating_tool(name)
        {
            return;
        }
        let Some(ref hub) = self.resource_updates else {
            return;
        };
        if let (Some(repo), Some(path)) = (opt_str(args, "repo"), opt_str(args, "path"))
            && let Ok(loc) = Locator::new(repo, path)
        {
            hub.notify_locator(&loc);
        }
        if name == "tb_rename"
            && let (Some(repo), Some(new_path)) = (opt_str(args, "repo"), opt_str(args, "new_path"))
            && let Ok(loc) = Locator::new(repo, new_path)
        {
            hub.notify_locator(&loc);
        }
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

    fn require_egress_allowed(&self) -> Result<(), McpError> {
        if let Some(ref egress) = self.policy.egress
            && egress.is_egress_blocked()
        {
            return Err(McpError::invalid_request(
                format!(
                    "policy/egress: external egress to '{}' is denied by launch policy",
                    egress.destination_label()
                ),
                None,
            ));
        }
        Ok(())
    }

    fn check_egress_and_revocation(
        &self,
        name: &str,
        args: &Map<String, Value>,
    ) -> Result<(), String> {
        let Some(ref egress) = self.policy.egress else {
            return Ok(());
        };
        // Static schema discovery never discloses vault content.
        if matches!(name, "tb_describe_tool" | "tb_search_tools") {
            return Ok(());
        }
        if egress.is_egress_blocked() {
            return Err(format!(
                "policy/egress: external egress to '{}' is denied by launch policy",
                egress.destination_label()
            ));
        }
        for key in [
            "repo",
            "from_repo",
            "to_repo",
            "source_repo",
            "target_repo",
            "scope_repo",
        ] {
            if let Some(repo) = opt_str(args, key)
                && egress.is_repo_revoked(repo)
            {
                return Err(format!(
                    "policy/revoked: access to repository '{repo}' is revoked by launch policy"
                ));
            }
        }
        if name == "tb_batch"
            && let Some(ops) = args.get("operations").and_then(Value::as_array)
        {
            for (idx, op) in ops.iter().enumerate() {
                let Some(obj) = op.as_object() else {
                    continue;
                };
                if egress.has_repo_restrictions() && opt_str(obj, "repo").is_none() {
                    return Err(format!(
                        "policy/revoked: operation[{idx}] must specify an explicit allowed 'repo'"
                    ));
                }
                for key in ["repo", "from_repo", "to_repo"] {
                    if let Some(repo) = opt_str(obj, key)
                        && egress.is_repo_revoked(repo)
                    {
                        return Err(format!(
                            "policy/revoked: operation[{idx}] targets revoked repository '{repo}'"
                        ));
                    }
                }
            }
        }
        if egress.has_repo_restrictions() {
            // Deny workspace-wide tools that aggregate across all repositories without per-repo isolation.
            if catalog::is_blocked_under_repo_policy(name) {
                return Err(format!(
                    "policy/revoked: workspace-wide tool '{name}' is blocked while repository access restrictions are active"
                ));
            }
            if !catalog::is_exempt_from_explicit_repo_arg(name) && opt_str(args, "repo").is_none() {
                return Err(format!(
                    "policy/revoked: tool '{name}' requires an explicit allowed 'repo' while repository access restrictions are active"
                ));
            }
            if name == "tb_follow"
                && let Some(target) = opt_str(args, "target")
                && let Some((_, explicit_repo)) = target.split_once("::")
            {
                let trimmed_repo = explicit_repo.trim();
                if egress.is_repo_revoked(trimmed_repo) {
                    return Err(format!(
                        "policy/revoked: follow target references revoked repository '{trimmed_repo}'"
                    ));
                }
            }
            if matches!(
                name,
                "tb_type"
                    | "tb_subtypes"
                    | "tb_instances_of"
                    | "tb_candidates"
                    | "tb_validate_value"
            ) && let Some(type_ref) = opt_str(args, "type").or_else(|| opt_str(args, "name"))
                && let Some((_, explicit_repo)) = type_ref.split_once("::")
            {
                let trimmed_repo = explicit_repo.trim();
                if egress.is_repo_revoked(trimmed_repo) {
                    return Err(format!(
                        "policy/revoked: type reference '{type_ref}' targets revoked repository '{trimmed_repo}'"
                    ));
                }
            }
            if name == "tb_record_feedback"
                && let Some(arr) = args.get("skipped_above").and_then(Value::as_array)
            {
                for item in arr {
                    let r_opt = item
                        .as_object()
                        .and_then(|o| o.get("repo"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .or_else(|| {
                            item.as_str()
                                .and_then(|s| s.split_once("::").map(|(r, _)| r.trim()))
                        });
                    if let Some(r) = r_opt
                        && egress.is_repo_revoked(r)
                    {
                        return Err(format!(
                            "policy/revoked: feedback skipped_above references revoked repository '{r}'"
                        ));
                    }
                }
            }
        }
        if name == "tb_run_procedure"
            && let Some(spec_val) = args.get("spec")
            && let Ok(spec) = serde_json::from_value::<ProcedureSpec>(spec_val.clone())
        {
            for step in &spec.steps {
                let repo = match step {
                    ProcedureStep::CreateFile { repo, .. }
                    | ProcedureStep::WriteFile { repo, .. }
                    | ProcedureStep::EditFile { repo, .. } => repo.as_str(),
                };
                if egress.is_repo_revoked(repo) {
                    return Err(format!(
                        "policy/revoked: procedure step targets revoked repository '{repo}'"
                    ));
                }
            }
            for pc in &spec.postconditions {
                let repo = match pc {
                    Postcondition::FileExists { repo, .. }
                    | Postcondition::ContainsText { repo, .. }
                    | Postcondition::NotContainsText { repo, .. }
                    | Postcondition::Sha256Matches { repo, .. }
                    | Postcondition::ZeroDiagnostics { repo, .. }
                    | Postcondition::LinkResolves { repo, .. } => repo.as_str(),
                };
                if egress.is_repo_revoked(repo) {
                    return Err(format!(
                        "policy/revoked: procedure postcondition targets revoked repository '{repo}'"
                    ));
                }
                if let Postcondition::LinkResolves { target, .. } = pc
                    && let Some((_, explicit_repo)) = target.split_once("::")
                {
                    let trimmed_repo = explicit_repo.trim();
                    if egress.is_repo_revoked(trimmed_repo) {
                        return Err(format!(
                            "policy/revoked: procedure LinkResolves target '{target}' references revoked repository '{trimmed_repo}'"
                        ));
                    }
                }
            }
        }
        if name == "tb_task_checkpoint"
            && let Some(pkt_val) = args.get("packet")
            && let Ok(pkt) = serde_json::from_value::<TaskPacket>(pkt_val.clone())
        {
            for repo in &pkt.scope_repos {
                if egress.is_repo_revoked(repo) {
                    return Err(format!(
                        "policy/revoked: task packet scope references revoked repository '{repo}'"
                    ));
                }
            }
        }
        Ok(())
    }

    fn apply_payload_mode(&self, mut res: CallToolResult) -> CallToolResult {
        match self.policy.payload_mode {
            PayloadMode::Both => res,
            PayloadMode::Text => {
                res.structured_content = None;
                res
            }
            PayloadMode::Structured => {
                if res.structured_content.is_some() {
                    res.content.clear();
                }
                res
            }
        }
    }

    fn record_audit_if_needed(
        &self,
        name: &str,
        args: &Map<String, Value>,
        res: &CallToolResult,
    ) -> Result<(), String> {
        let Some(ref audit) = self.audit else {
            return Ok(());
        };
        let is_error = res.is_error == Some(true);
        let reason_code = res
            .structured_content
            .as_ref()
            .and_then(|v| v.get("reason_code"))
            .and_then(Value::as_str)
            .unwrap_or(if is_error { "error" } else { "ok" });
        let is_policy_denial = matches!(
            reason_code,
            "launch_grant" | "revoked" | "egress_denied" | "prior_read" | "path_scope"
        );
        if !is_mutating_tool(name) && !is_policy_denial {
            return Ok(());
        }
        let principal = self.policy.principal.as_deref().unwrap_or("anonymous");
        let repo = opt_str(args, "repo").unwrap_or("");
        let path = opt_str(args, "path")
            .or_else(|| opt_str(args, "stem"))
            .unwrap_or("");
        let outcome = if is_error { "denied" } else { "allowed" };
        audit.record(principal, name, repo, path, outcome, reason_code)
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
    fn dispatch_entrypoint(&self, name: &str, args: &Map<String, Value>) -> CallToolResult {
        match self.resolve_entrypoint(name, args) {
            Ok((target, inner_args)) => self.dispatch_tool(&target, &inner_args),
            Err(early) => early,
        }
    }

    fn handle_facade_help(&self, args: &Map<String, Value>) -> CallToolResult {
        let action = opt_str(args, "action").unwrap_or("capabilities");
        // Consistent with non-facade `check_egress_and_revocation`: `describe_tool` / `search_tools`
        // return static schema metadata even when egress is blocked, while `capabilities` checks egress.
        if action == "capabilities"
            && let Err(reason) = self.require_egress_allowed()
        {
            let denied = err_text(reason.message.into_owned());
            if let Err(audit_err) = self.record_audit_if_needed("tb_help", args, &denied) {
                eprintln!("2brain audit log write error: {audit_err}");
            }
            return self.apply_payload_mode(denied);
        }
        let res = match action {
            "capabilities" => {
                let routers: Vec<&str> = self.tools.iter().map(|t| t.name.as_ref()).collect();
                let restricted = self
                    .policy
                    .egress
                    .as_ref()
                    .is_some_and(EgressPolicy::has_repo_restrictions);
                let session_savings = self
                    .savings
                    .lock()
                    .map(|s| {
                        s.report(restricted, |repo| {
                            self.policy
                                .egress
                                .as_ref()
                                .is_none_or(|p| !p.is_repo_revoked(repo))
                        })
                    })
                    .unwrap_or(Value::Null);
                ok_json(json!({
                    "capabilities": {
                        "mode": "facade",
                        "routers": routers,
                        "underlying_tool_count": self.underlying_tools.len(),
                        "grants": {
                            "mutations": self.policy.allow_mutations,
                            "composition": self.policy.allow_composition,
                            "workspace_shape": self.policy.allow_workspace_shape,
                            "ingest": self.policy.allow_ingest,
                            "cognitive": self.policy.allow_cognitive,
                            "workflows": self.policy.allow_workflows,
                            "outcome_registry": self.policy.outcome_registry,
                            "require_risk_ack": self.policy.require_risk_ack,
                        },
                        "session_savings": session_savings,
                    }
                }))
            }
            "describe_tool" => {
                if let Err(reason) = schemas::validate_tool_args("tb_describe_tool", args) {
                    err_text(reason)
                } else {
                    self.dispatch_tool_inner("tb_describe_tool", args)
                }
            }
            "search_tools" => {
                if let Err(reason) = schemas::validate_tool_args("tb_search_tools", args) {
                    err_text(reason)
                } else {
                    self.dispatch_tool_inner("tb_search_tools", args)
                }
            }
            other => err_text(format!(
                "policy/arguments: invalid tb_help action '{other}' (expected capabilities|describe_tool|search_tools)"
            )),
        };
        self.apply_payload_mode(res)
    }

    fn dispatch_tool(&self, name: &str, args: &Map<String, Value>) -> CallToolResult {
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

    fn dispatch_tool_inner(&self, name: &str, args: &Map<String, Value>) -> CallToolResult {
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
                        ledger.armed.clear();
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
            "tb_doctor" => {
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
            "tb_orient"
            | "tb_wakeup"
            | "tb_analyze_topology"
            | "tb_detect_gaps"
            | "tb_audit_bias"
            | "tb_audit_contradictions"
            | "tb_fragility_report"
            | "tb_health_grade"
            | "tb_surprising_connections"
            | "tb_diff_graphs"
            | "tb_list_decisions"
            | "tb_record_feedback" => {
                if !self.policy.allow_cognitive {
                    return err_text(
                        "policy/launch_grant: cognitive analytics tools require --allow-cognitive",
                    );
                }
                let verb = name.strip_prefix("tb_").unwrap_or(name);
                map_app(self.dispatcher.call_read(verb, args))
            }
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

    fn handle_preview_mutation(&self, args: &Map<String, Value>) -> CallToolResult {
        let mut scoped = args.clone();
        if self
            .policy
            .egress
            .as_ref()
            .is_some_and(EgressPolicy::has_repo_restrictions)
            && let Some(repo) = opt_str(args, "repo")
        {
            // Rule #18: confine blast radius, inbound refs, and speculative overlay to validated repo.
            scoped.insert("scope_repo".into(), Value::String(repo.to_owned()));
        }
        match self.dispatcher.call_read("preview_mutation", &scoped) {
            Ok(mut payload) => {
                if let Some(pm) = payload
                    .get_mut("preview_mutation")
                    .and_then(Value::as_object_mut)
                {
                    let would_succeed = pm
                        .get("would_succeed")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let requires_ack = pm
                        .get("blast_radius")
                        .and_then(|b| b.get("requires_risk_ack"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let op = pm
                        .get("op")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let repo = pm
                        .get("repo")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    if would_succeed && requires_ack && !repo.is_empty() {
                        let token_opt = match op.as_str() {
                            "delete_file" => {
                                let path = pm.get("path").and_then(Value::as_str);
                                let short_h = pm.get("target_hash").and_then(Value::as_str);
                                let sha_h = pm.get("target_sha256").and_then(Value::as_str);
                                match (path, short_h, sha_h) {
                                    (Some(p), Some(sh), Some(s256)) => {
                                        Some(self.signer.sign_risk_ack(
                                            "delete_file",
                                            &repo,
                                            p,
                                            None,
                                            sh,
                                            s256,
                                        ))
                                    }
                                    _ => None,
                                }
                            }
                            "rename" => {
                                let path = pm.get("path").and_then(Value::as_str);
                                let new_p =
                                    pm.get("new_path").and_then(Value::as_str).or_else(|| {
                                        opt_str(args, "new_path").or_else(|| opt_str(args, "to"))
                                    });
                                let short_h = pm.get("target_hash").and_then(Value::as_str);
                                let sha_h = pm.get("target_sha256").and_then(Value::as_str);
                                match (path, new_p, short_h, sha_h) {
                                    (Some(p), Some(np), Some(sh), Some(s256)) => {
                                        Some(self.signer.sign_risk_ack(
                                            "rename",
                                            &repo,
                                            p,
                                            Some(np),
                                            sh,
                                            s256,
                                        ))
                                    }
                                    _ => None,
                                }
                            }
                            "rename_type" => {
                                let old_n = pm.get("old_name").and_then(Value::as_str);
                                let new_n = pm.get("new_name").and_then(Value::as_str);
                                match (old_n, new_n) {
                                    (Some(o), Some(n)) => Some(self.signer.sign_risk_ack(
                                        "rename_type",
                                        &repo,
                                        o,
                                        Some(n),
                                        n,
                                        "exact",
                                    )),
                                    _ => None,
                                }
                            }
                            _ => None,
                        };
                        if let Some(tok) = token_opt {
                            pm.insert("risk_ack_token".into(), json!(tok));
                            pm.insert("risk_ack_ttl_secs".into(), json!(RISK_ACK_TTL_SECS));
                        }
                    }
                }
                ok_json(payload)
            }
            Err(err) => err_text(err.to_string()),
        }
    }

    fn handle_context(&self, args: &Map<String, Value>) -> CallToolResult {
        match self.dispatcher.call_read("context", args) {
            Ok(payload) => {
                if payload["context"]["not_modified"].as_bool() == Some(true) {
                    let saved_tokens = payload["context"]["budget"]["saved_tokens"]
                        .as_u64()
                        .unwrap_or(0) as usize;
                    let saved_locators: Vec<(String, String)> =
                        payload["context"]["budget"]["saved_locators"]
                            .as_array()
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|item| {
                                        let r = item.get("repo")?.as_str()?;
                                        let p = item.get("path")?.as_str()?;
                                        Some((r.to_owned(), p.to_owned()))
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                    if let Ok(mut savings) = self.savings.lock() {
                        savings.record_context_etag(
                            opt_str(args, "repo"),
                            saved_tokens,
                            &saved_locators,
                        );
                    }
                }
                ok_json(payload)
            }
            Err(err) => err_text(err.to_string()),
        }
    }

    fn check_risk_ack_for_file_op(
        &self,
        verb: &str,
        repo: &str,
        path: &str,
        new_path: Option<&str>,
        expected_hash: &str,
        risk_ack_token: Option<&str>,
    ) -> Result<(), String> {
        if !matches!(verb, "delete_file" | "rename") {
            return Ok(());
        }
        // Validate canonical locator before querying snapshot graph (defense-in-depth for B2).
        let canonical = Locator::new(repo, path)
            .map_err(|e| format!("policy/arguments: invalid target locator: {e}"))?;
        let canonical_new = if verb == "rename" {
            let np = new_path.ok_or_else(|| {
                "policy/arguments: 'new_path' (or 'to') is required for rename".to_owned()
            })?;
            Some(
                Locator::new(repo, np)
                    .map_err(|e| format!("policy/arguments: invalid rename target: {e}"))?
                    .path,
            )
        } else {
            None
        };
        let mut br_args = Map::new();
        br_args.insert("repo".into(), json!(canonical.repo));
        br_args.insert("path".into(), json!(canonical.path));
        br_args.insert("max_hops".into(), json!(3));
        br_args.insert("limit".into(), json!(1));
        if self
            .policy
            .egress
            .as_ref()
            .is_some_and(EgressPolicy::has_repo_restrictions)
        {
            br_args.insert("scope_repo".into(), json!(canonical.repo));
        }
        let br = self
            .dispatcher
            .call_read("blast_radius", &br_args)
            .map_err(|e| {
                format!(
                    "policy/risk_ack: failed to evaluate blast radius for {verb} '{}/{}': {e}",
                    canonical.repo, canonical.path
                )
            })?;
        // Defense-in-depth (B2): if target is absent from snapshot graph, fail closed instead of
        // treating missing snapshot entry as zero blast radius.
        if br["blast_radius"]["target_present"].as_bool() == Some(false) {
            return Err(format!(
                "policy/risk_ack: target '{}/{}' is not indexed in the current snapshot; refresh or inspect with tb_preview_mutation",
                canonical.repo, canonical.path
            ));
        }
        let requires_ack = br["blast_radius"]["requires_risk_ack"]
            .as_bool()
            .unwrap_or(true);
        if !requires_ack {
            return Ok(());
        }
        let Some(tok) = risk_ack_token else {
            let risk = br["blast_radius"]["risk_level"].as_str().unwrap_or("high");
            let fan_in = br["blast_radius"]["fan_in"].as_u64().unwrap_or(0);
            return Err(format!(
                "policy/risk_ack: destructive {verb} on high blast-radius target '{}/{}' (risk={risk}, fan_in={fan_in}) requires 'risk_ack_token' from tb_preview_mutation",
                canonical.repo, canonical.path
            ));
        };
        self.signer.verify_risk_ack_file(
            tok,
            verb,
            &canonical.repo,
            &canonical.path,
            canonical_new.as_deref(),
            expected_hash,
        )
    }

    fn check_risk_ack_for_rename_type(&self, args: &Map<String, Value>) -> Result<(), String> {
        let old_name = req_str(args, "old_name")?;
        let new_name = req_str(args, "new_name")?;
        let mut pm_args = Map::new();
        pm_args.insert("op".into(), json!("rename_type"));
        if let Some(repo) = opt_str(args, "repo") {
            pm_args.insert("repo".into(), json!(repo));
            if self
                .policy
                .egress
                .as_ref()
                .is_some_and(EgressPolicy::has_repo_restrictions)
            {
                pm_args.insert("scope_repo".into(), json!(repo));
            }
        }
        pm_args.insert("old_name".into(), json!(old_name));
        pm_args.insert("new_name".into(), json!(new_name));
        let pm = self
            .dispatcher
            .call_read("preview_mutation", &pm_args)
            .map_err(|e| {
                format!("policy/risk_ack: failed to preview blast radius for rename_type '{old_name}': {e}")
            })?;
        let requires_ack = pm["preview_mutation"]["blast_radius"]["requires_risk_ack"]
            .as_bool()
            .unwrap_or(true);
        if !requires_ack {
            return Ok(());
        }
        let resolved_repo = pm["preview_mutation"]["repo"].as_str().unwrap_or("");
        let resolved_old = pm["preview_mutation"]["old_name"]
            .as_str()
            .unwrap_or(old_name);
        let resolved_new = pm["preview_mutation"]["new_name"]
            .as_str()
            .unwrap_or(new_name);
        let Some(tok) = opt_str(args, "risk_ack_token") else {
            let risk = pm["preview_mutation"]["blast_radius"]["risk_level"]
                .as_str()
                .unwrap_or("high");
            let fan_in = pm["preview_mutation"]["blast_radius"]["fan_in"]
                .as_u64()
                .unwrap_or(0);
            return Err(format!(
                "policy/risk_ack: destructive rename_type '{resolved_repo}::{resolved_old}' -> '{resolved_new}' (risk={risk}, affected_instances={fan_in}) requires 'risk_ack_token' from tb_preview_mutation"
            ));
        };
        self.signer
            .verify_risk_ack_rename_type(tok, resolved_repo, resolved_old, resolved_new)
    }

    fn handle_response_ring(&self, args: &Map<String, Value>) -> CallToolResult {
        let op = opt_str(args, "op").unwrap_or("peek");
        let repo_allowed = |repo: &str| {
            self.policy
                .egress
                .as_ref()
                .is_none_or(|p| !p.is_repo_revoked(repo))
        };
        if op == "savings" {
            let restricted = self
                .policy
                .egress
                .as_ref()
                .is_some_and(EgressPolicy::has_repo_restrictions);
            let Ok(savings) = self.savings.lock() else {
                return err_text("internal: savings ledger lock poisoned");
            };
            return ok_json(json!({
                "response_ring": {
                    "op": "savings",
                    "savings": savings.report(restricted, repo_allowed),
                }
            }));
        }
        let ring_id = args.get("ring_id").and_then(Value::as_u64);
        let offset_chars = opt_usize(args, "offset_chars", 0);
        let max_chars = opt_usize(args, "max_chars", 4000);
        let pattern = opt_str(args, "pattern");

        // Rule #2: before returning cached text for `slice` or `grep`, verify live disk SHA-256
        // so external edits or concurrent sessions can never silently serve stale content.
        if matches!(op, "slice" | "grep")
            && let Some(id) = ring_id
        {
            let meta = match self.ring.lock() {
                Ok(r) => r.lookup_meta(id),
                Err(_) => return err_text("internal: response ring lock poisoned"),
            };
            if let Some((repo, path, cached_sha)) = meta {
                if !repo_allowed(&repo) {
                    return err_text(format!("ring entry {id} not found"));
                }
                let mut check_args = Map::new();
                check_args.insert("repo".into(), json!(repo));
                check_args.insert("path".into(), json!(path));
                check_args.insert("expected".into(), json!({ "sha256": cached_sha }));
                let live_matches = match self.dispatcher.call_read("content", &check_args) {
                    Ok(v) => v["content"]["sha256"].as_str() == Some(cached_sha.as_str()),
                    Err(_) => false,
                };
                if !live_matches {
                    match self.ring.lock() {
                        Ok(mut ring) => ring.invalidate(&repo, &path),
                        Err(_) => return err_text("internal: response ring lock poisoned"),
                    }
                    return err_text(format!(
                        "snapshot_stale: cached ResponseRing entry {id} ({repo}/{path}) changed or was removed on disk; re-read via tb_content"
                    ));
                }
            }
        }

        let Ok(ring) = self.ring.lock() else {
            return err_text("internal: response ring lock poisoned");
        };
        match ring.inspect(op, ring_id, offset_chars, max_chars, pattern, repo_allowed) {
            Ok(val) => ok_json(val),
            Err(e) => err_text(e),
        }
    }

    fn handle_content(&self, args: &Map<String, Value>) -> CallToolResult {
        let dedup = args.get("dedup").and_then(Value::as_bool).unwrap_or(false);
        match self.dispatcher.call_read("content", args) {
            Ok(mut payload) => {
                let Some(content_obj) = payload.get_mut("content").and_then(Value::as_object_mut)
                else {
                    return ok_json(payload);
                };
                let truncated = content_obj
                    .get("truncated")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                // SEM-02: ONLY a complete, non-truncated read arms the stateful ledger
                // AND emits a stateless MCP 2.0 HMAC `read_receipt`.
                if !truncated
                    && let (Some(repo), Some(path), Some(short_hash), Some(sha256)) = (
                        content_obj
                            .get("repo")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        content_obj
                            .get("path")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        content_obj
                            .get("hash")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        content_obj
                            .get("sha256")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                    )
                {
                    let receipt = self.signer.sign(&repo, &path, &short_hash, &sha256);
                    content_obj.insert("read_receipt".into(), json!(receipt));
                    if let Ok(mut ledger) = self.ledger.lock() {
                        ledger.record_whole_read(&repo, &path, short_hash.clone(), sha256.clone());
                    }
                    if let Some(text) = content_obj
                        .get("text")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        && let Ok(mut ring) = self.ring.lock()
                    {
                        if dedup && let Some(existing) = ring.find_exact(&repo, &path, &sha256) {
                            let ring_id = existing.id;
                            let saved_bytes = existing.content.len();
                            if let Ok(mut savings) = self.savings.lock() {
                                savings.record_content_dedup(&repo, &path, saved_bytes);
                            }
                            content_obj.insert("text".into(), json!(""));
                            content_obj.insert("deduplicated".into(), json!(true));
                            content_obj.insert("ring_id".into(), json!(ring_id));
                            content_obj.insert("saved_bytes".into(), json!(saved_bytes));
                        } else {
                            if let Some(id) = ring.record(&repo, &path, &sha256, &short_hash, &text)
                            {
                                content_obj.insert("ring_id".into(), json!(id));
                            }
                            content_obj.insert("deduplicated".into(), json!(false));
                        }
                    }
                }
                ok_json(payload)
            }
            Err(err) => err_text(err.to_string()),
        }
    }

    fn handle_create_file(&self, args: &Map<String, Value>) -> CallToolResult {
        if !self.policy.allow_mutations {
            return err_text("policy/launch_grant: mutations are disabled");
        }
        let res = if self
            .policy
            .egress
            .as_ref()
            .is_some_and(EgressPolicy::has_repo_restrictions)
            && let Some(repo) = opt_str(args, "repo")
        {
            let mut scoped = args.clone();
            scoped.insert("scope_repo".into(), Value::String(repo.to_owned()));
            self.dispatcher.call_mutation("create_file", &scoped)
        } else {
            let mut clean = args.clone();
            clean.remove("scope_repo");
            self.dispatcher.call_mutation("create_file", &clean)
        };
        if (res.is_ok() || matches!(res, Err(AppError::OutcomeUnknown(_))))
            && let (Some(repo), Some(path)) = (opt_str(args, "repo"), opt_str(args, "path"))
            && let Ok(mut ring) = self.ring.lock()
        {
            ring.invalidate(repo, path);
        }
        map_mutation(res)
    }

    fn handle_task_checkpoint(&self, args: &Map<String, Value>) -> CallToolResult {
        if !self.policy.allow_workflows {
            return err_text(
                "policy/launch_grant: task/procedure workflow tools require --allow-workflows",
            );
        }
        let Some(ref store) = self.task_store else {
            return err_text("unsupported: task packet store is not configured for this server");
        };
        let Some(pkt_val) = args.get("packet") else {
            return err_text("policy/arguments: 'packet' object is required");
        };
        let mut packet: TaskPacket = match serde_json::from_value(pkt_val.clone()) {
            Ok(p) => p,
            Err(e) => return err_text(format!("policy/arguments: invalid task packet: {e}")),
        };
        if let Some(ref egress) = self.policy.egress {
            if egress.has_repo_restrictions() && packet.scope_repos.is_empty() {
                return err_text(
                    "policy/revoked: task packet must declare explicit allowed 'scope_repos' while repository restrictions are active",
                );
            }
            for repo in &packet.scope_repos {
                if egress.is_repo_revoked(repo) {
                    return err_text(format!(
                        "policy/revoked: task packet scope references revoked repository '{repo}'"
                    ));
                }
            }
        }
        if packet.updated_by.trim().is_empty()
            && let Some(ref p) = self.policy.principal
        {
            packet.updated_by = p.clone();
        }
        let expected_rev = args
            .get("expected_revision")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        // Critical obligations (e.g. publish=false) may NEVER be dropped by an MCP caller.
        let scope_guard = self.policy.egress.as_ref().map(|e| TaskScopeGuard {
            allowed_repos: e.allowed_repos.clone(),
            revoked_repos: e.revoked_repos.clone(),
        });
        let res = if expected_rev == 0 {
            store.create_task(packet)
        } else {
            let task_id = packet.task_id.clone();
            store.checkpoint_task(&task_id, expected_rev, packet, false, scope_guard.as_ref())
        };
        map_app(res.map(|saved| json!({ "task_packet": saved })))
    }

    fn handle_task_resume(&self, args: &Map<String, Value>) -> CallToolResult {
        if !self.policy.allow_workflows {
            return err_text(
                "policy/launch_grant: task/procedure workflow tools require --allow-workflows",
            );
        }
        let Some(ref store) = self.task_store else {
            return err_text("unsupported: task packet store is not configured for this server");
        };
        let task_id = match req_str(args, "task_id") {
            Ok(id) => id,
            Err(e) => return err_text(e),
        };
        let pkt = match store.load_task(task_id) {
            Ok(p) => p,
            Err(e) => return err_text(e.to_string()),
        };
        if let Some(ref egress) = self.policy.egress
            && egress.has_repo_restrictions()
        {
            // NB5: uniform redacted policy error without leaking revoked repository names.
            if pkt.scope_repos.is_empty()
                || pkt.scope_repos.iter().any(|r| egress.is_repo_revoked(r))
            {
                return err_text(format!(
                    "policy/revoked: task '{}' is outside authorized repository scope",
                    pkt.task_id
                ));
            }
        }
        ok_json(json!({ "task_packet": pkt }))
    }

    fn handle_task_list(&self) -> CallToolResult {
        if !self.policy.allow_workflows {
            return err_text(
                "policy/launch_grant: task/procedure workflow tools require --allow-workflows",
            );
        }
        let Some(ref store) = self.task_store else {
            return err_text("unsupported: task packet store is not configured for this server");
        };
        let tasks = match store.list_tasks() {
            Ok(t) => t,
            Err(e) => return err_text(e.to_string()),
        };
        let visible: Vec<TaskPacket> = if let Some(ref egress) = self.policy.egress {
            if egress.has_repo_restrictions() {
                tasks
                    .into_iter()
                    .filter(|p| {
                        !p.scope_repos.is_empty()
                            && p.scope_repos.iter().all(|r| !egress.is_repo_revoked(r))
                    })
                    .collect()
            } else {
                tasks
            }
        } else {
            tasks
        };
        ok_json(json!({ "tasks": visible, "count": visible.len() }))
    }

    fn handle_task_next_step(&self, args: &Map<String, Value>) -> CallToolResult {
        if !self.policy.allow_workflows {
            return err_text(
                "policy/launch_grant: task/procedure workflow tools require --allow-workflows",
            );
        }
        let Some(ref store) = self.task_store else {
            return err_text("unsupported: task packet store is not configured for this server");
        };
        let task_id = match req_str(args, "task_id") {
            Ok(id) => id,
            Err(e) => return err_text(e),
        };
        let pkt = match store.load_task(task_id) {
            Ok(p) => p,
            Err(e) => return err_text(e.to_string()),
        };
        if let Some(ref egress) = self.policy.egress
            && egress.has_repo_restrictions()
        {
            // NB5: uniform redacted policy error without leaking revoked repository names.
            if pkt.scope_repos.is_empty()
                || pkt.scope_repos.iter().any(|r| egress.is_repo_revoked(r))
            {
                return err_text(format!(
                    "policy/revoked: task '{}' is outside authorized repository scope",
                    pkt.task_id
                ));
            }
        }
        let mut fwd = Map::new();
        fwd.insert(
            "packet".to_owned(),
            serde_json::to_value(&pkt).unwrap_or(Value::Null),
        );
        for key in [
            "candidates",
            "source_generation",
            "policy_digest",
            "cancelled",
        ] {
            if let Some(val) = args.get(key) {
                fwd.insert(key.to_owned(), val.clone());
            }
        }
        map_app(self.dispatcher.call_read("task_next_step", &fwd))
    }

    fn handle_run_procedure(&self, args: &Map<String, Value>) -> CallToolResult {
        if !self.policy.allow_workflows {
            return err_text(
                "policy/launch_grant: task/procedure workflow tools require --allow-workflows",
            );
        }
        let Some(spec_val) = args.get("spec") else {
            return err_text("policy/arguments: 'spec' object is required");
        };
        let mut spec: ProcedureSpec = match serde_json::from_value(spec_val.clone()) {
            Ok(s) => s,
            Err(e) => return err_text(format!("policy/arguments: invalid procedure spec: {e}")),
        };
        if args.get("dry_run").and_then(Value::as_bool) == Some(true) {
            spec.dry_run = true;
        }
        // Fail-closed: non-dry-run procedure mutations always require --allow-mutations too.
        if !spec.dry_run && !self.policy.allow_mutations {
            return err_text(
                "policy/launch_grant: executing non-dry-run procedures requires both --allow-workflows and --allow-mutations",
            );
        }

        // Enforce SEM-02 prior-read for every WriteFile / EditFile step before executing.
        let receipts_map = args.get("read_receipts").and_then(Value::as_object);
        let mut to_invalidate: Vec<(String, String)> = Vec::new();
        if !spec.dry_run {
            for (idx, step) in spec.steps.iter().enumerate() {
                match step {
                    ProcedureStep::WriteFile {
                        repo,
                        path,
                        expected_hash,
                        ..
                    }
                    | ProcedureStep::EditFile {
                        repo,
                        path,
                        expected_hash,
                        ..
                    } => {
                        let key = format!("{repo}/{path}");
                        let receipt = receipts_map
                            .and_then(|m| m.get(&key).or_else(|| m.get(path)))
                            .and_then(Value::as_str);
                        if let Some(r) = receipt {
                            if let Err(e) = self.signer.verify(r, repo, path, expected_hash) {
                                return err_text(format!("step[{idx}]: {e}"));
                            }
                        } else {
                            let Ok(ledger) = self.ledger.lock() else {
                                return err_text(format!(
                                    "step[{idx}]: internal: read ledger lock poisoned"
                                ));
                            };
                            if let Err(e) = ledger.verify_write(repo, path, expected_hash) {
                                return err_text(format!("step[{idx}]: {e}"));
                            }
                        }
                        to_invalidate.push((repo.clone(), path.clone()));
                    }
                    ProcedureStep::CreateFile { repo, path, .. } => {
                        to_invalidate.push((repo.clone(), path.clone()));
                    }
                }
            }
        }

        // Derive grants STRICTLY from launch policy (never trust client-supplied held_grants).
        let mut held_grants: Vec<&str> = vec!["workflows", "procedures"];
        if self.policy.allow_mutations {
            held_grants.push("mutations");
        }
        let mut fwd = Map::new();
        fwd.insert(
            "spec".to_owned(),
            serde_json::to_value(&spec).unwrap_or(Value::Null),
        );
        fwd.insert("held_grants".to_owned(), json!(held_grants));
        if let Some(ref egress) = self.policy.egress
            && egress.has_repo_restrictions()
        {
            let mut repos: HashSet<&str> = HashSet::new();
            for step in &spec.steps {
                let r = match step {
                    ProcedureStep::CreateFile { repo, .. }
                    | ProcedureStep::WriteFile { repo, .. }
                    | ProcedureStep::EditFile { repo, .. } => repo.as_str(),
                };
                repos.insert(r);
            }
            for pc in &spec.postconditions {
                let r = match pc {
                    Postcondition::FileExists { repo, .. }
                    | Postcondition::ContainsText { repo, .. }
                    | Postcondition::NotContainsText { repo, .. }
                    | Postcondition::Sha256Matches { repo, .. }
                    | Postcondition::ZeroDiagnostics { repo, .. }
                    | Postcondition::LinkResolves { repo, .. } => repo.as_str(),
                };
                repos.insert(r);
            }
            if repos.len() == 1 {
                let only_repo = *repos.iter().next().expect("len == 1");
                fwd.insert("scope_repo".to_owned(), Value::String(only_repo.to_owned()));
            } else if egress.allowed_repos.len() == 1 {
                fwd.insert(
                    "scope_repo".to_owned(),
                    Value::String(egress.allowed_repos[0].clone()),
                );
            } else if spec
                .postconditions
                .iter()
                .any(|pc| matches!(pc, Postcondition::LinkResolves { .. }))
            {
                return err_text(
                    "policy/revoked: multi-repo procedure with LinkResolves is blocked while repository access restrictions are active",
                );
            }
        }

        let res = map_mutation(self.dispatcher.call_mutation("run_procedure", &fwd));
        if !spec.dry_run && !to_invalidate.is_empty() {
            if let Ok(mut ledger) = self.ledger.lock() {
                for (repo, path) in &to_invalidate {
                    ledger.invalidate(repo, path);
                }
            }
            if let Ok(mut ring) = self.ring.lock() {
                for (repo, path) in &to_invalidate {
                    ring.invalidate(repo, path);
                }
            }
        }
        res
    }

    /// Enforce SEM-02 prior-read gate for every existing-file operation in `tb_batch`
    /// BEFORE executing step 0, and invalidate all modified `(repo, path)` ledger entries.
    fn handle_batch(&self, args: &Map<String, Value>) -> CallToolResult {
        if !self.policy.allow_mutations {
            return err_text("policy/launch_grant: mutations are disabled");
        }
        let Some(ops) = args.get("operations").and_then(Value::as_array) else {
            return err_text("policy/arguments: 'operations' array is required");
        };
        let mut to_invalidate: Vec<(String, String)> = Vec::new();
        for (idx, item) in ops.iter().enumerate() {
            let Some(obj) = item.as_object() else {
                return err_text(format!(
                    "policy/arguments: operation[{idx}] must be an object"
                ));
            };
            let op_name = obj
                .get("op")
                .or_else(|| obj.get("tool"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let verb = op_name.strip_prefix("tb_").unwrap_or(op_name);
            if matches!(
                verb,
                "write_file" | "edit_file" | "delete_file" | "rename" | "assign_block_id"
            ) {
                let repo = match req_str(obj, "repo") {
                    Ok(r) => r,
                    Err(e) => return err_text(format!("operation[{idx}]: {e}")),
                };
                let path = match req_str(obj, "path") {
                    Ok(p) => p,
                    Err(e) => return err_text(format!("operation[{idx}]: {e}")),
                };
                let expected_hash = match req_str(obj, "expected_hash") {
                    Ok(h) => h,
                    Err(e) => return err_text(format!("operation[{idx}]: {e}")),
                };
                if let Some(receipt) = opt_str(obj, "read_receipt") {
                    if let Err(reason) = self.signer.verify(receipt, repo, path, expected_hash) {
                        return err_text(format!("operation[{idx}]: {reason}"));
                    }
                } else if let Ok(ledger) = self.ledger.lock() {
                    if let Err(reason) = ledger.verify_write(repo, path, expected_hash) {
                        return err_text(format!("operation[{idx}]: {reason}"));
                    }
                } else {
                    return err_text("internal: read ledger lock poisoned");
                }
                if self.policy.require_risk_ack
                    && let Err(reason) = self.check_risk_ack_for_file_op(
                        verb,
                        repo,
                        path,
                        opt_str(obj, "new_path").or_else(|| opt_str(obj, "to")),
                        expected_hash,
                        opt_str(obj, "risk_ack_token"),
                    )
                {
                    return err_text(format!("operation[{idx}]: {reason}"));
                }
                to_invalidate.push((repo.to_owned(), path.to_owned()));
                if verb == "rename"
                    && let Some(new_p) = opt_str(obj, "new_path").or_else(|| opt_str(obj, "to"))
                {
                    to_invalidate.push((repo.to_owned(), new_p.to_owned()));
                }
            } else if verb == "create_file"
                && let (Some(repo), Some(path)) = (opt_str(obj, "repo"), opt_str(obj, "path"))
            {
                to_invalidate.push((repo.to_owned(), path.to_owned()));
            }
        }
        let res = if self
            .policy
            .egress
            .as_ref()
            .is_some_and(EgressPolicy::has_repo_restrictions)
        {
            let mut scoped = args.clone();
            scoped.insert("scope_to_op_repo".into(), Value::Bool(true));
            self.dispatcher.call_mutation("batch", &scoped)
        } else {
            let mut clean = args.clone();
            clean.remove("scope_to_op_repo");
            self.dispatcher.call_mutation("batch", &clean)
        };
        if res.is_ok() || matches!(res, Err(AppError::OutcomeUnknown(_))) {
            if let Ok(mut ledger) = self.ledger.lock() {
                for (repo, path) in &to_invalidate {
                    ledger.invalidate(repo, path);
                }
            }
            if let Ok(mut ring) = self.ring.lock() {
                for (repo, path) in &to_invalidate {
                    ring.invalidate(repo, path);
                }
            }
        }
        map_mutation(res)
    }

    fn handle_ingest(&self, args: &Map<String, Value>) -> CallToolResult {
        if !self.policy.allow_mutations || !self.policy.allow_ingest {
            return err_text(
                "policy/launch_grant: ingest mutations require --allow-mutations and --allow-ingest",
            );
        }
        let dry_run = args
            .get("dry_run")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let refresh = args
            .get("refresh")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let mut to_invalidate: Vec<(String, String)> = Vec::new();
        if refresh && !dry_run {
            let repo = match req_str(args, "repo") {
                Ok(r) => r,
                Err(_) => {
                    return err_text(
                        "policy/arguments: 'repo' is required when refresh=true so SEM-02 prior-read can be verified",
                    );
                }
            };
            let content = match req_str(args, "content") {
                Ok(c) => c,
                Err(e) => return err_text(e),
            };
            let stem = match args
                .get("stem")
                .or_else(|| args.get("title"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(s) => s,
                None => return err_text("policy/arguments: 'stem' (or 'title') is required"),
            };
            let format_str = opt_str(args, "format").unwrap_or("md");
            let format = match tb_app::ingest::IngestFormat::parse_flag(format_str) {
                Ok(f) => f.unwrap_or(tb_app::ingest::IngestFormat::Markdown),
                Err(e) => return err_text(format!("policy/arguments: {e}")),
            };
            let dest = opt_str(args, "dest").unwrap_or("inbox");
            let conv_opts = tb_app::ingest::ConvertOptions {
                repo: repo.to_owned(),
                dest_dir: dest.to_owned(),
                default_type: opt_str(args, "type").map(str::to_owned),
                captured_date: opt_str(args, "date").map(str::to_owned),
                source_label: opt_str(args, "source").unwrap_or(stem).to_owned(),
            };
            // Derive the EXACT target paths using the same converter as `App::ingest_payload` so
            // JSON/JSONL `slug`/`title` records can never bypass SEM-02 prior-read verification.
            let drafts = match tb_app::ingest::convert_source(
                stem,
                format,
                content.as_bytes(),
                &conv_opts,
            ) {
                Ok(d) => d,
                Err(e) => return err_text(format!("policy/arguments: {e}")),
            };

            let mut hash_entries: Vec<(String, String)> = Vec::new();
            if let Some(map) = args.get("expected_hashes").and_then(Value::as_object) {
                for (path, val) in map {
                    let Some(h) = val.as_str() else {
                        return err_text(format!(
                            "policy/arguments: expected_hashes['{path}'] must be a string"
                        ));
                    };
                    hash_entries.push((path.clone(), h.to_owned()));
                }
            }
            if let Some(single_hash) = opt_str(args, "expected_hash") {
                if drafts.len() != 1 {
                    return err_text(
                        "policy/arguments: multi-record refresh requires 'expected_hashes' map keyed by target path",
                    );
                }
                let actual_path = drafts[0].locator.path.clone();
                if !hash_entries.iter().any(|(p, _)| p == &actual_path) {
                    hash_entries.push((actual_path, single_hash.to_owned()));
                }
            }
            if hash_entries.is_empty() {
                return err_text(
                    "policy/prior_read: refresh=true requires expected_hash (or expected_hashes map) armed by a whole tb_content read (SEM-02)",
                );
            }

            let receipts_map = args.get("read_receipts").and_then(Value::as_object);
            let single_receipt = opt_str(args, "read_receipt");
            for (path, expected_hash) in &hash_entries {
                let receipt = receipts_map
                    .and_then(|m| m.get(path))
                    .and_then(Value::as_str)
                    .or(if hash_entries.len() == 1 {
                        single_receipt
                    } else {
                        None
                    });
                if let Some(tok) = receipt {
                    if let Err(reason) = self.signer.verify(tok, repo, path, expected_hash) {
                        return err_text(format!("{path}: {reason}"));
                    }
                } else if let Ok(ledger) = self.ledger.lock() {
                    if let Err(reason) = ledger.verify_write(repo, path, expected_hash) {
                        return err_text(format!("{path}: {reason}"));
                    }
                } else {
                    return err_text("internal: read ledger lock poisoned");
                }
                to_invalidate.push((repo.to_owned(), path.clone()));
            }
        }

        let res = self.dispatcher.call_mutation("ingest", args);
        if (res.is_ok() || matches!(res, Err(AppError::OutcomeUnknown(_)))) && !dry_run {
            if let Ok(mut ledger) = self.ledger.lock() {
                for (repo, path) in &to_invalidate {
                    ledger.invalidate(repo, path);
                }
            }
            if let Ok(mut ring) = self.ring.lock() {
                if to_invalidate.is_empty() {
                    if let Some(repo) = opt_str(args, "repo") {
                        ring.invalidate_repo(repo);
                    }
                } else {
                    for (repo, path) in &to_invalidate {
                        ring.invalidate(repo, path);
                    }
                }
            }
        }
        map_mutation(res)
    }

    fn handle_guarded_mutation(&self, verb: &str, args: &Map<String, Value>) -> CallToolResult {
        if !self.policy.allow_mutations {
            return err_text("policy/launch_grant: mutations are disabled");
        }
        let repo = match req_str(args, "repo") {
            Ok(r) => r,
            Err(e) => return err_text(e),
        };
        let path = match req_str(args, "path") {
            Ok(p) => p,
            Err(e) => return err_text(e),
        };
        let expected_hash = match req_str(args, "expected_hash") {
            Ok(h) => h,
            Err(e) => return err_text(e),
        };

        // Fail-closed SEM-02 gate: accept EITHER a valid stateless HMAC `read_receipt`
        // (MCP 2.0 stateless mode) OR an armed whole-file `ReadLedger` entry (legacy mode).
        if let Some(receipt) = opt_str(args, "read_receipt") {
            if let Err(reason) = self.signer.verify(receipt, repo, path, expected_hash) {
                return err_text(reason);
            }
        } else {
            let Ok(ledger) = self.ledger.lock() else {
                return err_text("internal: read ledger lock poisoned");
            };
            if let Err(reason) = ledger.verify_write(repo, path, expected_hash) {
                return err_text(reason);
            }
        }

        // Fail-closed Risk-Ack gate (when `--require-risk-ack` is enabled): require a signed
        // `risk_ack_token` from `tb_preview_mutation` before destructive high blast-radius ops.
        if self.policy.require_risk_ack
            && let Err(reason) = self.check_risk_ack_for_file_op(
                verb,
                repo,
                path,
                opt_str(args, "new_path").or_else(|| opt_str(args, "to")),
                expected_hash,
                opt_str(args, "risk_ack_token"),
            )
        {
            return err_text(reason);
        }

        let res = if matches!(verb, "write_file" | "edit_file")
            && self
                .policy
                .egress
                .as_ref()
                .is_some_and(EgressPolicy::has_repo_restrictions)
        {
            let mut scoped = args.clone();
            scoped.insert("scope_repo".into(), Value::String(repo.to_owned()));
            self.dispatcher.call_mutation(verb, &scoped)
        } else {
            let mut clean = args.clone();
            clean.remove("scope_repo");
            self.dispatcher.call_mutation(verb, &clean)
        };
        if res.is_ok() || matches!(res, Err(AppError::OutcomeUnknown(_))) {
            let extra_path = opt_str(args, "new_path").or_else(|| opt_str(args, "to"));
            if let Ok(mut ledger) = self.ledger.lock() {
                ledger.invalidate(repo, path);
                if let Some(np) = extra_path {
                    ledger.invalidate(repo, np);
                }
            }
            if let Ok(mut ring) = self.ring.lock() {
                if matches!(verb, "rename" | "rename_block_id") {
                    // Rename / block-id rename can rewrite inbound wikilinks across the repo.
                    ring.invalidate_repo(repo);
                } else {
                    ring.invalidate(repo, path);
                    if let Some(np) = extra_path {
                        ring.invalidate(repo, np);
                    }
                }
            }
        }
        map_mutation(res)
    }
}

impl ServerHandler for TwoBrainMcp {
    fn get_info(&self) -> ServerConfig {
        let base = ServerCapabilities::builder()
            .enable_tools()
            .enable_prompts()
            .enable_resources();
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

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items((*self.tools).clone()))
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

        let wants_async_task = args
            .get("async_task")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let client_supports_tasks = context
            .client_capabilities()
            .is_some_and(|caps| caps.supports_tasks());

        if wants_async_task && client_supports_tasks && is_cognitive_tool(&name) {
            if !self.policy.allow_cognitive {
                return Ok(CallToolResponse::Complete(err_text(
                    "policy/launch_grant: cognitive analytics tools require --allow-cognitive",
                )));
            }
            let Ok(permit) = Arc::clone(&self.task_slots).try_acquire_owned() else {
                return Ok(CallToolResponse::Complete(err_text(format!(
                    "policy/task_quota: at most {MAX_CONCURRENT_TASKS} concurrent async tasks permitted"
                ))));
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
                            ctx.set_status_message(format!(
                                "awaiting review decision for {id_label}"
                            ));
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
                        let res = tokio::task::spawn_blocking(move || {
                            let _slot = permit;
                            this.dispatch_tool(&name, &effective_args)
                        })
                        .await
                        .map_err(|e| {
                            TaskExit::Error(McpError::internal_error(
                                format!("tool worker panicked: {e}"),
                                None,
                            ))
                        })?;
                        // Commit boundary: once a mutating task (tb_record_decision) has
                        // durably persisted its decision, never misreport it as Cancelled.
                        if !is_mutating_task && ctx.is_cancel_requested() {
                            return Err(TaskExit::Cancelled);
                        }
                        Ok(res)
                    })
                },
            );
            return Ok(CallToolResponse::Task(CreateTaskResult::new(task)));
        }

        let this = self.clone();
        let result = tokio::task::spawn_blocking(move || this.dispatch_tool(&name, &args))
            .await
            .unwrap_or_else(|e| err_text(format!("tool worker panicked: {e}")));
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
                recv = rx.recv() => match recv {
                    Ok(uri) => {
                        if !accepted.contains(&uri) {
                            continue;
                        }
                        if let Some(ref egress) = self.policy.egress {
                            if egress.is_egress_blocked() {
                                break;
                            }
                            if let Ok(loc) = parse_note_resource_uri(&uri)
                                && egress.is_repo_revoked(&loc.repo)
                            {
                                continue;
                            }
                        }
                        if context.sink().notify_resource_updated(uri).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
        Ok(())
    }

    #[allow(deprecated)]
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
                .add(canonical_uri, context.peer.clone())
                .map_err(|e| McpError::invalid_request(e, None))?;
        }
        self.ensure_legacy_fanout_running();
        Ok(())
    }

    #[allow(deprecated)]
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

fn ok_json(value: Value) -> CallToolResult {
    let text = serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_owned());
    let mut res = CallToolResult::success(vec![ContentBlock::text(text)]);
    res.structured_content = Some(value);
    res
}

fn err_text(msg: impl Into<String>) -> CallToolResult {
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

fn map_app(res: Result<Value, AppError>) -> CallToolResult {
    match res {
        Ok(v) => ok_json(v),
        Err(e) => err_text(e.to_string()),
    }
}

fn map_mutation(res: Result<tb_app::IdempotentOutcome, AppError>) -> CallToolResult {
    match res {
        Ok(out) => ok_json(out.payload),
        Err(e) => err_text(e.to_string()),
    }
}

fn opt_str<'a>(args: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn req_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    opt_str(args, key).ok_or_else(|| format!("policy/arguments: '{key}' is required"))
}

fn opt_usize(args: &Map<String, Value>, key: &str, default: usize) -> usize {
    args.get(key)
        .and_then(Value::as_u64)
        .map_or(default, |v| v as usize)
}

fn check_launch_grant(name: &str, policy: &LaunchPolicy) -> Result<(), String> {
    let Some(spec) = catalog::find_tool_spec(name) else {
        return Ok(());
    };
    if spec.is_searchable(policy) {
        return Ok(());
    }
    Err(match spec.tier {
        ToolTier::Mutation => "policy/launch_grant: mutations are disabled".to_owned(),
        ToolTier::Composition => {
            "policy/launch_grant: composition mutations require --allow-mutations and --allow-composition"
                .to_owned()
        }
        ToolTier::WorkspaceShape => {
            "policy/launch_grant: workspace-shape mutations require --allow-mutations and --allow-workspace-shape"
                .to_owned()
        }
        ToolTier::Ingest => {
            "policy/launch_grant: ingest mutations require --allow-mutations and --allow-ingest"
                .to_owned()
        }
        ToolTier::Cognitive => {
            "policy/launch_grant: cognitive analytics tools require --allow-cognitive".to_owned()
        }
        ToolTier::Workflow => {
            "policy/launch_grant: task/procedure workflow tools require --allow-workflows"
                .to_owned()
        }
        ToolTier::ReadOnly | ToolTier::SessionInternal => return Ok(()),
    })
}

fn make_tool_for_spec(spec: &ToolSpec, input_schema: Arc<Map<String, Value>>) -> Tool {
    let mut tool = Tool::new(spec.name, spec.description, input_schema);
    tool.annotations = Some(spec.annotations());
    tool
}

/// Build the active tool catalogue driven directly from [`catalog::TOOL_CATALOG`].
/// Preserves exact 38 read-only / 54 core / +15 cognitive / +1 ingest / +5 workflow counts.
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

#[cfg(test)]
mod tests {
    use super::*;
    use tb_app::{App, StoreError, WorkspaceStore};
    use tb_contracts::{CasVerified, EvidenceReceipt, Locator, WriteIntent};

    struct DummyStore;
    impl WorkspaceStore for DummyStore {
        fn read_exact(&self, locator: &Locator) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
            Err(StoreError::NotFound(locator.path.clone()))
        }
        fn commit_verified(&self, _intent: WriteIntent<CasVerified>) -> Result<String, StoreError> {
            Err(StoreError::Unsupported("dummy".into()))
        }
    }

    #[test]
    fn tool_surface_counts_match_38_readonly_and_54_full() {
        let ro = build_tool_catalog(&LaunchPolicy::default());
        assert_eq!(ro.len(), 38);

        let full = build_tool_catalog(&LaunchPolicy {
            allow_mutations: true,
            allow_composition: true,
            allow_workspace_shape: true,
            allow_ingest: false,
            outcome_registry: false,
            allow_cognitive: false,
            tools_mode: ToolsMode::Concise,
            ..LaunchPolicy::default()
        });
        assert_eq!(full.len(), 54);

        let with_ingest = build_tool_catalog(&LaunchPolicy {
            allow_mutations: true,
            allow_ingest: true,
            ..LaunchPolicy::default()
        });
        assert!(with_ingest.iter().any(|t| t.name.as_ref() == "tb_ingest"));

        let cognitive = build_tool_catalog(&LaunchPolicy {
            allow_cognitive: true,
            ..LaunchPolicy::default()
        });
        assert_eq!(cognitive.len(), 53);
        assert!(cognitive.iter().any(|t| t.name.as_ref() == "tb_wakeup"));
        assert!(cognitive.iter().any(|t| t.name.as_ref() == "tb_doctor"));
        assert!(
            cognitive
                .iter()
                .any(|t| t.name.as_ref() == "tb_blast_radius")
        );
        assert!(
            cognitive
                .iter()
                .any(|t| t.name.as_ref() == "tb_health_grade")
        );
        assert!(
            cognitive
                .iter()
                .any(|t| t.name.as_ref() == "tb_record_feedback")
        );
        assert!(
            cognitive
                .iter()
                .any(|t| t.name.as_ref() == "tb_surprising_connections")
        );

        let full_schema_cat = build_tool_catalog(&LaunchPolicy {
            tools_mode: ToolsMode::Full,
            ..LaunchPolicy::default()
        });
        let content_tool = full_schema_cat
            .iter()
            .find(|t| t.name.as_ref() == "tb_content")
            .unwrap();
        assert!(
            content_tool.input_schema["properties"]
                .get("path")
                .is_some()
        );
    }

    #[test]
    fn rmcp_skills_pass_sep2640_protocol_validation() {
        let app = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
        let server = TwoBrainMcp::new(app, LaunchPolicy::default());
        let catalog = server.skill_catalog();
        let skills: Vec<Skill> = catalog.list().map(to_rmcp_skill).collect();
        rmcp::model::validate_skills(&skills)
            .expect("all built-in skills must pass SEP-2640 validate()");
        assert_eq!(skills.len(), 5);
    }

    #[test]
    fn stateless_hmac_read_receipt_validates_and_rejects_tampering() {
        let signer = ReceiptSigner::try_ephemeral().expect("CSPRNG must succeed");
        let token = signer.sign(
            "vault",
            "ops/task.md",
            "1122334455667788",
            "a".repeat(64).as_str(),
        );
        signer
            .verify(&token, "vault", "ops/task.md", "1122334455667788")
            .expect("valid receipt must verify");
        assert!(
            signer
                .verify(&token, "vault", "ops/other.md", "1122334455667788")
                .is_err()
        );
        assert!(
            signer
                .verify(&token, "vault", "ops/task.md", "deadbeefdeadbeef")
                .is_err()
        );
        let tampered = format!("{token}0");
        assert!(
            signer
                .verify(&tampered, "vault", "ops/task.md", "1122334455667788")
                .is_err()
        );
    }

    #[test]
    fn repeated_prefix_cannot_bypass_cognitive_or_mutation_grants() {
        let app = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
        let server = TwoBrainMcp::new(app, LaunchPolicy::default());
        let empty = Map::new();
        for sneaky in [
            "tb_orient",
            "tb_tb_orient",
            "tb_tb_analyze_topology",
            "tb_tb_audit_contradictions",
            "tb_tb_fragility_report",
            "tb_tb_diff_graphs",
            "tb_tb_write_file",
        ] {
            let res = server.dispatch_tool(sneaky, &empty);
            assert_eq!(
                res.is_error,
                Some(true),
                "expected '{sneaky}' to be refused under default read-only launch policy"
            );
        }
    }

    #[tokio::test]
    async fn sep2663_task_manager_runs_cognitive_tool_and_reports_completed_state() {
        let app = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
        let server = TwoBrainMcp::new(
            app,
            LaunchPolicy {
                allow_cognitive: true,
                ..LaunchPolicy::default()
            },
        );
        assert!(server.get_info().capabilities.supports_tasks());

        let this = server.clone();
        let task = server.tasks.spawn(
            TaskOptions::new().with_status_message("running tb_fragility_report"),
            move |_ctx| {
                Box::pin(async move {
                    let empty = Map::new();
                    Ok(this.dispatch_tool("tb_fragility_report", &empty))
                })
            },
        );

        let mut completed = false;
        for _ in 0..40 {
            let detailed = server
                .tasks
                .get_task(&task.task_id)
                .expect("spawned task must be observable immediately");
            if detailed.task.status == rmcp::model::TaskStatus::Completed {
                completed = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(completed, "SEP-2663 task should reach Completed state");
    }

    #[test]
    fn task_slot_semaphore_enforces_exact_concurrency_cap_atomically() {
        let app = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
        let server = TwoBrainMcp::new(app, LaunchPolicy::default());
        let mut held = Vec::new();
        for _ in 0..MAX_CONCURRENT_TASKS {
            held.push(
                Arc::clone(&server.task_slots)
                    .try_acquire_owned()
                    .expect("slot within quota must succeed"),
            );
        }
        assert!(
            Arc::clone(&server.task_slots).try_acquire_owned().is_err(),
            "admission beyond MAX_CONCURRENT_TASKS must fail closed"
        );
        held.pop();
        assert!(
            Arc::clone(&server.task_slots).try_acquire_owned().is_ok(),
            "releasing a finished worker permit must re-open admission"
        );
    }

    #[test]
    fn batch_write_without_prior_read_is_refused_by_sem02_gate() {
        let app = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
        let server = TwoBrainMcp::new(
            app,
            LaunchPolicy {
                allow_mutations: true,
                ..LaunchPolicy::default()
            },
        );
        let args = json!({
            "operations": [
                {
                    "op": "write_file",
                    "repo": "vault",
                    "path": "a.md",
                    "expected_hash": "1122334455667788",
                    "content": "hacked\n"
                }
            ]
        });
        let res = server.dispatch_tool("tb_batch", args.as_object().unwrap());
        assert_eq!(res.is_error, Some(true));
        let txt = format!("{res:?}");
        assert!(
            txt.contains("policy/prior_read"),
            "expected SEM-02 policy/prior_read refusal on batch write, got {txt}"
        );
        let sc = res.structured_content.expect("structured error expected");
        assert_eq!(sc["reason_code"], "prior_read");
        assert!(sc["recovery_hint"].as_str().unwrap().contains("tb_content"));
    }

    #[test]
    fn describe_tool_returns_full_schema_even_in_concise_mode() {
        let app = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
        let server = TwoBrainMcp::new(app, LaunchPolicy::default());
        let args = json!({ "name": "tb_search" });
        let res = server.dispatch_tool("tb_describe_tool", args.as_object().unwrap());
        assert_ne!(res.is_error, Some(true));
        let sc = res.structured_content.unwrap();
        assert!(
            sc["describe_tool"]["inputSchema"]["properties"]
                .get("query")
                .is_some()
        );
    }

    #[tokio::test]
    async fn sep2663_elicitation_pauses_in_input_required_and_resumes_on_update() {
        let app = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
        let server = TwoBrainMcp::new(
            app,
            LaunchPolicy {
                allow_cognitive: true,
                ..LaunchPolicy::default()
            },
        );
        let req = build_review_decision_elicitation("q_12345678").expect("valid elicitation");
        let task = server.tasks.spawn(
            TaskOptions::new().with_status_message("awaiting decision"),
            move |ctx| {
                Box::pin(async move {
                    let ans = ctx.request_input("review_decision", req).await?;
                    Ok(ok_json(json!({ "accepted": ans })))
                })
            },
        );

        // Wait briefly for task to enter InputRequired state.
        let mut saw_input_required = false;
        for _ in 0..40 {
            let d = server.tasks.get_task(&task.task_id).unwrap();
            if d.task.status == rmcp::model::TaskStatus::InputRequired {
                saw_input_required = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(saw_input_required, "task must pause in InputRequired state");

        // Fulfill elicitation via tasks/update.
        let mut responses = rmcp::model::InputResponses::new();
        responses.insert(
            "review_decision".to_owned(),
            json!({ "action": "accept", "content": { "decision": "dismiss", "rationale": "intentional" } }),
        );
        server
            .tasks
            .update_task(&task.task_id, responses)
            .expect("update_task must succeed");

        let mut completed = false;
        for _ in 0..40 {
            let d = server.tasks.get_task(&task.task_id).unwrap();
            if d.task.status == rmcp::model::TaskStatus::Completed {
                completed = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(completed, "task must complete after elicitation response");
    }

    #[test]
    fn tb_ingest_enforces_launch_grant_and_sem02_refresh_gate() {
        let app: Arc<dyn AppDispatcher> = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));

        // 1. Refused without --allow-ingest even when --allow-mutations is on.
        let no_ingest = TwoBrainMcp::new(
            Arc::clone(&app),
            LaunchPolicy {
                allow_mutations: true,
                ..LaunchPolicy::default()
            },
        );
        let args = json!({
            "content": "# Hello\n\nBody text for ingest test.\n",
            "stem": "hello"
        });
        let denied = no_ingest.dispatch_tool("tb_ingest", args.as_object().unwrap());
        assert_eq!(denied.is_error, Some(true));
        assert_eq!(
            denied.structured_content.unwrap()["reason_code"],
            "launch_grant"
        );

        // 2. With --allow-ingest, refresh=true without SEM-02 prior read is refused.
        let with_ingest = TwoBrainMcp::new(
            app,
            LaunchPolicy {
                allow_mutations: true,
                allow_ingest: true,
                ..LaunchPolicy::default()
            },
        );
        let refresh_args = json!({
            "repo": "vault",
            "content": "# Updated\n\nBody text for refresh test.\n",
            "stem": "hello",
            "refresh": true,
            "expected_hash": "1122334455667788"
        });
        let refused = with_ingest.dispatch_tool("tb_ingest", refresh_args.as_object().unwrap());
        assert_eq!(refused.is_error, Some(true));
        assert_eq!(
            refused.structured_content.unwrap()["reason_code"],
            "prior_read"
        );

        // 3. Arming only the `stem` path cannot bypass SEM-02 when JSON overrides `slug`.
        with_ingest.ledger.lock().unwrap().record_whole_read(
            "vault",
            "inbox/decoy.md",
            "1122334455667788".to_owned(),
            "a".repeat(64),
        );
        let json_slug_bypass = json!({
            "repo": "vault",
            "format": "json",
            "stem": "decoy",
            "content": "{\"slug\":\"real-target\",\"title\":\"Real\",\"body\":\"Body text\"}",
            "refresh": true,
            "expected_hash": "1122334455667788"
        });
        let blocked = with_ingest.dispatch_tool("tb_ingest", json_slug_bypass.as_object().unwrap());
        assert_eq!(blocked.is_error, Some(true));
        assert_eq!(
            blocked.structured_content.unwrap()["reason_code"],
            "prior_read"
        );
    }

    #[test]
    fn egress_policy_enforces_revocation_external_egress_payload_mode_and_audit_log() {
        struct RecordingAudit(Arc<Mutex<Vec<(String, String, String)>>>);
        impl AuditRecorder for RecordingAudit {
            fn record(
                &self,
                principal: &str,
                tool: &str,
                _repo: &str,
                _path: &str,
                outcome: &str,
                reason_code: &str,
            ) -> Result<(), String> {
                self.0.lock().unwrap().push((
                    principal.to_owned(),
                    tool.to_owned(),
                    format!("{outcome}:{reason_code}"),
                ));
                Ok(())
            }
        }

        let app: Arc<dyn AppDispatcher> = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let audit: Arc<dyn AuditRecorder> = Arc::new(RecordingAudit(Arc::clone(&recorded)));

        // 1. Revoked repo fails closed with `revoked` and emits an audit event.
        let srv = TwoBrainMcp::try_new_with_audit(
            Arc::clone(&app),
            LaunchPolicy {
                principal: Some("agent-1".to_owned()),
                payload_mode: PayloadMode::Structured,
                egress: Some(EgressPolicy {
                    revoked_repos: vec!["secret".to_owned()],
                    egress_destination: "local".to_owned(),
                    allow_external_egress: false,
                    ..EgressPolicy::default()
                }),
                ..LaunchPolicy::default()
            },
            Some(audit),
        )
        .unwrap();
        let res = srv.dispatch_tool(
            "tb_content",
            json!({ "repo": "secret", "path": "a.md" })
                .as_object()
                .unwrap(),
        );
        assert_eq!(res.is_error, Some(true));
        assert!(
            res.content.is_empty(),
            "PayloadMode::Structured clears text"
        );
        assert_eq!(res.structured_content.unwrap()["reason_code"], "revoked");
        assert_eq!(recorded.lock().unwrap().len(), 1);
        assert_eq!(recorded.lock().unwrap()[0].2, "denied:revoked");

        // 2. External egress when allow_external_egress=false fails closed.
        let ext_srv = TwoBrainMcp::new(
            app,
            LaunchPolicy {
                payload_mode: PayloadMode::Text,
                egress: Some(EgressPolicy {
                    egress_destination: "cloud-llm".to_owned(),
                    allow_external_egress: false,
                    ..EgressPolicy::default()
                }),
                ..LaunchPolicy::default()
            },
        );
        let ext_res = ext_srv.dispatch_tool("tb_overview", &Map::new());
        assert_eq!(ext_res.is_error, Some(true));
        assert!(
            ext_res.structured_content.is_none(),
            "PayloadMode::Text clears structured"
        );
    }

    #[test]
    fn workflow_tools_are_opt_in_and_enforce_launch_grants() {
        let app: Arc<dyn AppDispatcher> = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
        let default_srv = TwoBrainMcp::new(Arc::clone(&app), LaunchPolicy::default());
        assert_eq!(default_srv.tools.len(), 38);

        let wf_srv = TwoBrainMcp::new(
            app,
            LaunchPolicy {
                allow_workflows: true,
                ..LaunchPolicy::default()
            },
        );
        assert_eq!(wf_srv.tools.len(), 43);
        assert!(
            wf_srv
                .tools
                .iter()
                .any(|t| t.name.as_ref() == "tb_task_next_step")
        );

        // Non-dry-run procedure without --allow-mutations MUST fail closed.
        let proc_args = json!({
            "spec": {
                "schema_version": "2brain.procedure/v1",
                "id": "p1",
                "title": "Test",
                "required_grants": [],
                "dry_run": false,
                "steps": [{ "op": "create_file", "repo": "vault", "path": "a.md", "content": "x" }],
                "postconditions": []
            }
        });
        let refused = wf_srv.dispatch_tool("tb_run_procedure", proc_args.as_object().unwrap());
        assert_eq!(refused.is_error, Some(true));
        assert_eq!(
            refused.structured_content.unwrap()["reason_code"],
            "launch_grant"
        );
    }

    #[test]
    fn resource_subscriptions_parse_uris_advertise_capability_and_enforce_revocation() {
        let app: Arc<dyn AppDispatcher> = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
        let hub = ResourceUpdateHub::new();
        let mut rx = hub.subscribe();

        let srv = TwoBrainMcp::new(
            app,
            LaunchPolicy {
                egress: Some(EgressPolicy {
                    revoked_repos: vec!["secret".to_owned()],
                    egress_destination: "local".to_owned(),
                    allow_external_egress: false,
                    ..EgressPolicy::default()
                }),
                ..LaunchPolicy::default()
            },
        )
        .with_resource_updates(hub.clone());

        // Capability advertises `resources.subscribe = true`.
        let info = srv.get_info();
        assert_eq!(
            info.capabilities
                .resources
                .as_ref()
                .and_then(|r| r.subscribe),
            Some(true)
        );

        // URI parsing validates locators and rejects traversal / workflow static URIs.
        let ok_loc = parse_note_resource_uri("2brain://vault/notes/a.md").unwrap();
        assert_eq!(ok_loc.repo, "vault");
        assert_eq!(ok_loc.path, "notes/a.md");
        assert!(parse_note_resource_uri("2brain://vault/../etc/passwd").is_err());
        assert!(parse_note_resource_uri("2brain://workflow/answer-shape").is_err());

        // Subscription filter strips revoked repos and malformed URIs while keeping allowed ones.
        let mut req = SubscriptionFilter::new();
        req.resource_subscriptions = Some(vec![
            "2brain://vault/notes/a.md".to_owned(),
            "2brain://secret/private.md".to_owned(),
            "2brain://vault/../escape.md".to_owned(),
        ]);
        let accepted = srv.accepted_subscription_filter(&req).unwrap();
        assert_eq!(
            accepted.resource_subscriptions,
            Some(vec!["2brain://vault/notes/a.md".to_owned()])
        );

        // Broadcast hub delivers canonical `2brain://<repo>/<path>` URI updates.
        hub.notify_locator(&ok_loc);
        assert_eq!(rx.try_recv().unwrap(), "2brain://vault/notes/a.md");

        // Without an attached watcher hub, `resources.subscribe` is NOT advertised and
        // `accepted_subscription_filter` fails closed with `None`.
        let no_hub = TwoBrainMcp::new(
            Arc::new(App::new(DummyStore, VaultSnapshot::empty())),
            LaunchPolicy::default(),
        );
        assert_ne!(
            no_hub
                .get_info()
                .capabilities
                .resources
                .as_ref()
                .and_then(|r| r.subscribe),
            Some(true)
        );
        assert!(no_hub.accepted_subscription_filter(&req).is_none());

        // Blocked external egress also fails closed (`None`).
        let blocked = TwoBrainMcp::new(
            Arc::new(App::new(DummyStore, VaultSnapshot::empty())),
            LaunchPolicy {
                egress: Some(EgressPolicy {
                    egress_destination: "cloud-llm".to_owned(),
                    allow_external_egress: false,
                    ..EgressPolicy::default()
                }),
                ..LaunchPolicy::default()
            },
        )
        .with_resource_updates(hub);
        assert!(blocked.accepted_subscription_filter(&req).is_none());
    }

    #[tokio::test]
    async fn resources_subscribe_pushes_notification_over_mcp_wire() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let app: Arc<dyn AppDispatcher> = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
        let hub = ResourceUpdateHub::new();
        let server =
            TwoBrainMcp::new(app, LaunchPolicy::default()).with_resource_updates(hub.clone());

        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let server_task = tokio::spawn(async move {
            let running = server.serve(server_io).await.expect("serve duplex");
            let _ = running.waiting().await;
        });

        let (client_read, mut client_write) = tokio::io::split(client_io);
        let mut lines = BufReader::new(client_read).lines();

        // 1. Legacy 2025-11-25 initialize handshake + initialized notification.
        let init_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "sub-test", "version": "1.0" }
            }
        });
        client_write
            .write_all(format!("{init_req}\n").as_bytes())
            .await
            .unwrap();
        let init_resp = lines.next_line().await.unwrap().unwrap();
        assert!(
            init_resp.contains("\"subscribe\":true"),
            "init: {init_resp}"
        );

        let inited = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        client_write
            .write_all(format!("{inited}\n").as_bytes())
            .await
            .unwrap();

        // 2. Subscribe to `2brain://vault/notes/live.md`.
        let sub_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "resources/subscribe",
            "params": { "uri": "2brain://vault/notes/live.md" }
        });
        client_write
            .write_all(format!("{sub_req}\n").as_bytes())
            .await
            .unwrap();
        let sub_resp = lines.next_line().await.unwrap().unwrap();
        assert!(sub_resp.contains("\"id\":2"), "sub resp: {sub_resp}");

        // Yield once so background fanout task is actively awaiting the broadcast receiver.
        tokio::task::yield_now().await;

        // 3. Emit watcher update for an unsubscribed note (ignored) and the subscribed note (pushed).
        hub.notify_locator(&Locator::new("vault", "notes/other.md").unwrap());
        hub.notify_locator(&Locator::new("vault", "notes/live.md").unwrap());

        let notif_line = tokio::time::timeout(std::time::Duration::from_secs(3), lines.next_line())
            .await
            .expect("timed out waiting for notifications/resources/updated")
            .unwrap()
            .unwrap();
        let notif: Value = serde_json::from_str(&notif_line).unwrap();
        assert_eq!(notif["method"], "notifications/resources/updated");
        assert_eq!(notif["params"]["uri"], "2brain://vault/notes/live.md");

        // 4. Unsubscribe cleanly.
        let unsub_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "resources/unsubscribe",
            "params": { "uri": "2brain://vault/notes/live.md" }
        });
        client_write
            .write_all(format!("{unsub_req}\n").as_bytes())
            .await
            .unwrap();
        let unsub_resp = lines.next_line().await.unwrap().unwrap();
        assert!(unsub_resp.contains("\"id\":3"), "unsub resp: {unsub_resp}");

        drop(client_write);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), server_task).await;
    }

    #[test]
    fn facade_mode_and_response_ring_enforce_effect_separation_and_sem02_dedup() {
        let app = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
        let mcp = TwoBrainMcp::new(
            app,
            LaunchPolicy {
                tools_mode: ToolsMode::Facade,
                allow_mutations: true,
                allow_cognitive: true,
                ..LaunchPolicy::default()
            },
        );
        // Facade advertises only 4 router tools while keeping full underlying catalog intact.
        assert_eq!(mcp.tools.len(), 4);
        assert!(mcp.underlying_tools.len() >= 58);

        // Raw underlying tool calls are refused in facade mode.
        let raw_call = mcp.dispatch_entrypoint("tb_overview", &Map::new());
        assert_eq!(raw_call.is_error, Some(true));

        // Read-only router refuses mutating actions (effect-class separation).
        let mut bad_q = Map::new();
        bad_q.insert("action".into(), json!("edit_file"));
        let bad_q_res = mcp.dispatch_entrypoint("tb_query", &bad_q);
        assert_eq!(bad_q_res.is_error, Some(true));

        // tb_help returns capabilities & full schema of underlying tools.
        let mut help_caps = Map::new();
        help_caps.insert("action".into(), json!("capabilities"));
        let caps_res = mcp.dispatch_entrypoint("tb_help", &help_caps);
        assert_ne!(caps_res.is_error, Some(true));
        assert_eq!(
            caps_res.structured_content.as_ref().unwrap()["capabilities"]["mode"],
            json!("facade")
        );

        let mut help_desc = Map::new();
        help_desc.insert("action".into(), json!("describe_tool"));
        help_desc.insert("name".into(), json!("tb_context"));
        let desc_res = mcp.dispatch_entrypoint("tb_help", &help_desc);
        assert_ne!(desc_res.is_error, Some(true));

        // tb_mutate still enforces SEM-02 prior-read fail-closed gate.
        let mut mut_args = Map::new();
        mut_args.insert("action".into(), json!("edit_file"));
        mut_args.insert(
            "args".into(),
            json!({
                "repo": "vault",
                "path": "a.md",
                "expected_hash": "deadbeef",
                "old_str": "x",
                "new_str": "y"
            }),
        );
        let mut_res = mcp.dispatch_entrypoint("tb_mutate", &mut_args);
        assert_eq!(mut_res.is_error, Some(true));
        let mut_msg = format!("{:?}", mut_res.content);
        assert!(
            mut_msg.contains("prior_read") || mut_msg.contains("tb_content"),
            "facade tb_mutate must enforce SEM-02: {mut_msg}"
        );

        // ResponseRing inspect works through tb_query(action="response_ring") and session clones stay isolated.
        let mut ring_q = Map::new();
        ring_q.insert("action".into(), json!("response_ring"));
        ring_q.insert("args".into(), json!({ "op": "peek" }));
        let ring_res = mcp.dispatch_entrypoint("tb_query", &ring_q);
        assert_ne!(ring_res.is_error, Some(true));
        assert_eq!(
            ring_res.structured_content.as_ref().unwrap()["response_ring"]["total_entries"],
            json!(0)
        );

        // Regression (B2 & NB2): resolve_entrypoint rejects raw cognitive tools in facade mode,
        // unwraps `tb_analyze` async_task cleanly, and `tb_help` describes `tb_response_ring` & `tb_record_feedback`.
        let mut raw_async = Map::new();
        raw_async.insert("async_task".into(), json!(true));
        assert!(
            mcp.resolve_entrypoint("tb_record_decision", &raw_async)
                .is_err()
        );

        let mut facade_async = Map::new();
        facade_async.insert("action".into(), json!("record_decision"));
        facade_async.insert(
            "args".into(),
            json!({ "target_id": "q_1", "target_kind": "question", "async_task": true }),
        );
        let (resolved_name, resolved_args) = mcp
            .resolve_entrypoint("tb_analyze", &facade_async)
            .expect("tb_analyze unwraps cleanly");
        assert_eq!(resolved_name, "tb_record_decision");
        assert_eq!(resolved_args.get("async_task"), Some(&json!(true)));

        for tool_name in [
            "tb_response_ring",
            "tb_record_feedback",
            "tb_blast_radius",
            "tb_health_grade",
        ] {
            let mut desc_args = Map::new();
            desc_args.insert("action".into(), json!("describe_tool"));
            desc_args.insert("name".into(), json!(tool_name));
            let res = mcp.dispatch_entrypoint("tb_help", &desc_args);
            assert_ne!(
                res.is_error,
                Some(true),
                "tb_help must describe {tool_name}"
            );
        }

        // Wave 12C: facade tb_analyze routes blast_radius and health_grade cleanly.
        let mut br_args = Map::new();
        br_args.insert("action".into(), json!("health_grade"));
        br_args.insert("args".into(), json!({}));
        let hg_res = mcp.dispatch_entrypoint("tb_analyze", &br_args);
        assert_ne!(hg_res.is_error, Some(true));
        assert!(hg_res.structured_content.as_ref().unwrap()["health_grade"].is_object());

        let mut bl_args = Map::new();
        bl_args.insert("action".into(), json!("blast_radius"));
        bl_args.insert("args".into(), json!({ "repo": "vault", "path": "a.md" }));
        let bl_res = mcp.dispatch_entrypoint("tb_analyze", &bl_args);
        assert_ne!(bl_res.is_error, Some(true));
        assert!(bl_res.structured_content.as_ref().unwrap()["blast_radius"].is_object());
    }

    #[test]
    fn blast_radius_and_health_grade_enforce_repo_revocation_isolation() {
        struct RecordingDispatcher(Mutex<Vec<(String, Value)>>);
        impl AppDispatcher for RecordingDispatcher {
            fn call_read(
                &self,
                verb: &str,
                args: &serde_json::Map<String, Value>,
            ) -> Result<Value, tb_app::AppError> {
                self.0
                    .lock()
                    .unwrap()
                    .push((verb.to_owned(), Value::Object(args.clone())));
                Ok(json!({ verb: { "ok": true } }))
            }
            fn call_mutation(
                &self,
                _verb: &str,
                _args: &serde_json::Map<String, Value>,
            ) -> Result<tb_app::IdempotentOutcome, tb_app::AppError> {
                Err(tb_app::AppError::InvalidArguments("unused".into()))
            }
        }

        let rec = Arc::new(RecordingDispatcher(Mutex::new(Vec::new())));
        let mcp = TwoBrainMcp::new(
            rec.clone(),
            LaunchPolicy {
                allow_cognitive: true,
                egress: Some(EgressPolicy {
                    allowed_repos: vec!["own".into()],
                    revoked_repos: vec!["secret".into()],
                    ..EgressPolicy::default()
                }),
                ..LaunchPolicy::default()
            },
        );

        // Missing repo is rejected under repo restrictions.
        let missing = mcp.dispatch_entrypoint("tb_health_grade", &Map::new());
        assert_eq!(missing.is_error, Some(true));

        // Revoked scope_repo is rejected.
        let mut bad_scope = Map::new();
        bad_scope.insert("repo".into(), json!("own"));
        bad_scope.insert("path".into(), json!("core.md"));
        bad_scope.insert("scope_repo".into(), json!("secret"));
        assert_eq!(
            mcp.dispatch_entrypoint("tb_blast_radius", &bad_scope)
                .is_error,
            Some(true)
        );

        // Allowed repo succeeds and forces scope_repo = "own" on blast_radius (Rule #18).
        let mut ok_args = Map::new();
        ok_args.insert("repo".into(), json!("own"));
        ok_args.insert("path".into(), json!("core.md"));
        let res = mcp.dispatch_entrypoint("tb_blast_radius", &ok_args);
        assert_ne!(res.is_error, Some(true));

        // Health grade scoped to `own` succeeds.
        let mut hg_args = Map::new();
        hg_args.insert("repo".into(), json!("own"));
        let hg = mcp.dispatch_entrypoint("tb_health_grade", &hg_args);
        assert_ne!(hg.is_error, Some(true));

        let calls = rec.0.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "blast_radius");
        assert_eq!(calls[0].1["scope_repo"], json!("own"));
        assert_eq!(calls[1].0, "health_grade");
        assert_eq!(calls[1].1["repo"], json!("own"));
    }

    #[test]
    fn risk_ack_gate_enforces_token_binding_for_delete_rename_batch_and_rename_type() {
        struct RiskDispatcher;
        impl AppDispatcher for RiskDispatcher {
            fn call_read(
                &self,
                verb: &str,
                args: &serde_json::Map<String, Value>,
            ) -> Result<Value, tb_app::AppError> {
                match verb {
                    "content" => Ok(json!({
                        "content": {
                            "repo": args["repo"],
                            "path": args["path"],
                            "hash": "deadbeef",
                            "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                            "truncated": false,
                            "text": "# High Impact Hub\n"
                        }
                    })),
                    "blast_radius" => {
                        let high = args["path"].as_str() == Some("hub.md");
                        Ok(json!({
                            "blast_radius": {
                                "target_present": true,
                                "fan_in": if high { 12 } else { 1 },
                                "risk_level": if high { "high" } else { "low" },
                                "requires_risk_ack": high
                            }
                        }))
                    }
                    "preview_mutation" => {
                        let op = args["op"].as_str().unwrap_or("");
                        if op == "rename_type" {
                            Ok(json!({
                                "preview_mutation": {
                                    "op": "rename_type",
                                    "repo": args.get("repo").and_then(Value::as_str).unwrap_or("vault"),
                                    "old_name": args["old_name"],
                                    "new_name": args["new_name"],
                                    "would_succeed": true,
                                    "blast_radius": {
                                        "fan_in": 10,
                                        "risk_level": "high",
                                        "requires_risk_ack": true
                                    }
                                }
                            }))
                        } else {
                            Ok(json!({
                                "preview_mutation": {
                                    "op": op,
                                    "repo": args["repo"],
                                    "path": args["path"],
                                    "new_path": args.get("new_path").cloned().unwrap_or(Value::Null),
                                    "would_succeed": true,
                                    "target_hash": "deadbeef",
                                    "target_sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                                    "blast_radius": {
                                        "fan_in": 12,
                                        "risk_level": "high",
                                        "requires_risk_ack": true
                                    }
                                }
                            }))
                        }
                    }
                    "context" => Ok(json!({
                        "context": {
                            "etag": "\"g1-abcd\"",
                            "not_modified": args.get("if_none_match").and_then(Value::as_str) == Some("\"g1-abcd\""),
                            "budget": {
                                "saved_tokens": 500,
                                "saved_notes": 1,
                                "saved_locators": [{ "repo": "vault", "path": "hub.md" }]
                            },
                            "fragments": []
                        }
                    })),
                    _ => Ok(json!({ verb: { "ok": true } })),
                }
            }

            fn call_mutation(
                &self,
                verb: &str,
                _args: &serde_json::Map<String, Value>,
            ) -> Result<tb_app::IdempotentOutcome, tb_app::AppError> {
                Ok(tb_app::IdempotentOutcome {
                    payload: json!({ verb: { "ok": true } }),
                    outcome_state: Some("committed"),
                    replayed: false,
                })
            }
        }

        let mcp = TwoBrainMcp::new(
            Arc::new(RiskDispatcher),
            LaunchPolicy {
                allow_mutations: true,
                require_risk_ack: true,
                ..LaunchPolicy::default()
            },
        );

        // Arm SEM-02 whole read for hub.md and leaf.md.
        let mut r_hub = Map::new();
        r_hub.insert("repo".into(), json!("vault"));
        r_hub.insert("path".into(), json!("hub.md"));
        let hub_read = mcp.dispatch_entrypoint("tb_content", &r_hub);
        let hub_receipt = hub_read.structured_content.as_ref().unwrap()["content"]["read_receipt"]
            .as_str()
            .unwrap()
            .to_owned();

        // Low blast-radius leaf delete succeeds without risk_ack_token.
        let mut r_leaf = Map::new();
        r_leaf.insert("repo".into(), json!("vault"));
        r_leaf.insert("path".into(), json!("leaf.md"));
        let leaf_read = mcp.dispatch_entrypoint("tb_content", &r_leaf);
        let leaf_receipt =
            leaf_read.structured_content.as_ref().unwrap()["content"]["read_receipt"]
                .as_str()
                .unwrap()
                .to_owned();
        let mut del_leaf = Map::new();
        del_leaf.insert("repo".into(), json!("vault"));
        del_leaf.insert("path".into(), json!("leaf.md"));
        del_leaf.insert("expected_hash".into(), json!("deadbeef"));
        del_leaf.insert("read_receipt".into(), json!(leaf_receipt));
        assert_ne!(
            mcp.dispatch_entrypoint("tb_delete_file", &del_leaf)
                .is_error,
            Some(true)
        );

        // High blast-radius hub delete FAILS CLOSED without risk_ack_token.
        let mut del_hub = Map::new();
        del_hub.insert("repo".into(), json!("vault"));
        del_hub.insert("path".into(), json!("hub.md"));
        del_hub.insert("expected_hash".into(), json!("deadbeef"));
        del_hub.insert("read_receipt".into(), json!(hub_receipt.clone()));
        let denied = mcp.dispatch_entrypoint("tb_delete_file", &del_hub);
        assert_eq!(denied.is_error, Some(true));
        let denied_msg = serde_json::to_string(&denied).unwrap();
        assert!(denied_msg.contains("policy/risk_ack"));

        // Preview issues signed risk_ack_token bound to ("delete_file", "vault", "hub.md", hash).
        let mut pm_del = Map::new();
        pm_del.insert("op".into(), json!("delete_file"));
        pm_del.insert("repo".into(), json!("vault"));
        pm_del.insert("path".into(), json!("hub.md"));
        let pm_res = mcp.dispatch_entrypoint("tb_preview_mutation", &pm_del);
        let del_tok =
            pm_res.structured_content.as_ref().unwrap()["preview_mutation"]["risk_ack_token"]
                .as_str()
                .expect("risk_ack_token issued by preview")
                .to_owned();

        // Cross-operation replay (using delete_file token on rename) MUST be rejected.
        let mut ren_hub = del_hub.clone();
        ren_hub.insert("new_path".into(), json!("hub-renamed.md"));
        ren_hub.insert("risk_ack_token".into(), json!(del_tok.clone()));
        assert_eq!(
            mcp.dispatch_entrypoint("tb_rename", &ren_hub).is_error,
            Some(true)
        );

        // Batch containing high-blast delete without token MUST fail closed.
        let mut batch_bad = Map::new();
        batch_bad.insert(
            "operations".into(),
            json!([{
                "op": "delete_file",
                "repo": "vault",
                "path": "hub.md",
                "expected_hash": "deadbeef",
                "read_receipt": hub_receipt
            }]),
        );
        assert_eq!(
            mcp.dispatch_entrypoint("tb_batch", &batch_bad).is_error,
            Some(true)
        );

        // B1: rename token binds exact `new_path` — token for archive/hub.md MUST fail on unrelated.md!
        let mut pm_ren = Map::new();
        pm_ren.insert("op".into(), json!("rename"));
        pm_ren.insert("repo".into(), json!("vault"));
        pm_ren.insert("path".into(), json!("hub.md"));
        pm_ren.insert("new_path".into(), json!("archive/hub.md"));
        let pm_ren_res = mcp.dispatch_entrypoint("tb_preview_mutation", &pm_ren);
        let ren_tok =
            pm_ren_res.structured_content.as_ref().unwrap()["preview_mutation"]["risk_ack_token"]
                .as_str()
                .expect("rename risk_ack_token")
                .to_owned();
        let mut ren_sub = del_hub.clone();
        ren_sub.insert("new_path".into(), json!("unrelated.md"));
        ren_sub.insert("risk_ack_token".into(), json!(ren_tok.clone()));
        assert_eq!(
            mcp.dispatch_entrypoint("tb_rename", &ren_sub).is_error,
            Some(true),
            "B1: rename risk_ack_token must reject substituted new_path"
        );
        ren_sub.insert("new_path".into(), json!("archive/hub.md"));
        assert_ne!(
            mcp.dispatch_entrypoint("tb_rename", &ren_sub).is_error,
            Some(true),
            "B1: rename risk_ack_token must accept matching new_path"
        );

        // B2: non-canonical path with empty segment (`notes//hub.md`) must be rejected.
        assert!(Locator::new("vault", "notes//hub.md").is_err());

        // Valid risk_ack_token unlocks tb_delete_file.
        del_hub.insert("risk_ack_token".into(), json!(del_tok));
        assert_ne!(
            mcp.dispatch_entrypoint("tb_delete_file", &del_hub).is_error,
            Some(true)
        );

        // B3: rename_type token is strictly case-sensitive on new_name (`Memo` != `memo`).
        let mut rt_args = Map::new();
        rt_args.insert("repo".into(), json!("vault"));
        rt_args.insert("old_name".into(), json!("note"));
        rt_args.insert("new_name".into(), json!("Memo"));
        assert_eq!(
            mcp.dispatch_entrypoint("tb_rename_type", &rt_args).is_error,
            Some(true)
        );
        let mut pm_rt = rt_args.clone();
        pm_rt.insert("op".into(), json!("rename_type"));
        let pm_rt_res = mcp.dispatch_entrypoint("tb_preview_mutation", &pm_rt);
        let rt_tok =
            pm_rt_res.structured_content.as_ref().unwrap()["preview_mutation"]["risk_ack_token"]
                .as_str()
                .unwrap()
                .to_owned();
        let mut rt_case_swap = rt_args.clone();
        rt_case_swap.insert("new_name".into(), json!("memo"));
        rt_case_swap.insert("risk_ack_token".into(), json!(rt_tok.clone()));
        assert_eq!(
            mcp.dispatch_entrypoint("tb_rename_type", &rt_case_swap)
                .is_error,
            Some(true),
            "B3: rename_type risk_ack_token must reject case-swapped new_name"
        );
        rt_args.insert("risk_ack_token".into(), json!(rt_tok));
        assert_ne!(
            mcp.dispatch_entrypoint("tb_rename_type", &rt_args).is_error,
            Some(true)
        );

        // Conservative session savings ledger credits dedup + context ETag once per note/etag.
        let mut dedup_read = r_hub.clone();
        dedup_read.insert("dedup".into(), json!(true));
        let _ = mcp.dispatch_entrypoint("tb_content", &r_hub);
        let _ = mcp.dispatch_entrypoint("tb_content", &dedup_read);
        let _ = mcp.dispatch_entrypoint("tb_content", &dedup_read); // repeat hit -> uncapped only
        let mut ctx_args = Map::new();
        ctx_args.insert("query".into(), json!("hub"));
        ctx_args.insert("if_none_match".into(), json!("\"g1-abcd\""));
        let _ = mcp.dispatch_entrypoint("tb_context", &ctx_args);
        let _ = mcp.dispatch_entrypoint("tb_context", &ctx_args); // repeat hit -> uncapped only

        let mut sav_args = Map::new();
        sav_args.insert("op".into(), json!("savings"));
        let sav = mcp.dispatch_entrypoint("tb_response_ring", &sav_args);
        let s = &sav.structured_content.as_ref().unwrap()["response_ring"]["savings"];
        assert_eq!(s["content_dedup_credits"], json!(1));
        assert_eq!(s["context_etag_credits"], json!(1));
        assert_eq!(s["repeat_hits_uncapped"], json!(2));
        assert!(s["credited_saved_tokens"].as_u64().unwrap() > 500);
    }

    #[test]
    fn tb_doctor_requires_cognitive_grant_works_via_facade_and_enforces_repo_isolation() {
        let mut snap = VaultSnapshot::empty();
        for repo in ["public", "secret"] {
            Arc::make_mut(&mut snap.members).insert(
                repo.to_owned(),
                tb_app::MemberMeta {
                    repo: repo.to_owned(),
                    root: format!("/tmp/{repo}"),
                    role: "own".to_owned(),
                    deps: Vec::new(),
                },
            );
        }

        let app = Arc::new(App::new(DummyStore, snap));
        // 1. Default read-only policy preserves 38-tool baseline and rejects tb_doctor.
        let ro_mcp = TwoBrainMcp::new(
            Arc::clone(&app) as Arc<dyn AppDispatcher>,
            LaunchPolicy::default(),
        );
        assert_eq!(ro_mcp.tools.len(), 38);
        assert_eq!(
            ro_mcp
                .dispatch_entrypoint("tb_doctor", &Map::new())
                .is_error,
            Some(true)
        );

        // 2. Facade + allow_cognitive + repo revocation enforces Rule #18 on tb_doctor.
        let pol = LaunchPolicy {
            allow_cognitive: true,
            tools_mode: ToolsMode::Facade,
            egress: Some(EgressPolicy {
                revoked_repos: vec!["secret".to_owned()],
                ..EgressPolicy::default()
            }),
            ..LaunchPolicy::default()
        };
        let mcp = TwoBrainMcp::new(app, pol);

        // Missing repo fails closed under repo restrictions.
        let mut missing_repo = Map::new();
        missing_repo.insert("action".into(), json!("doctor"));
        missing_repo.insert("args".into(), json!({}));
        assert_eq!(
            mcp.dispatch_entrypoint("tb_analyze", &missing_repo)
                .is_error,
            Some(true)
        );

        // Revoked repo fails closed.
        let mut revoked_call = Map::new();
        revoked_call.insert("action".into(), json!("doctor"));
        revoked_call.insert("args".into(), json!({ "repo": "secret" }));
        assert_eq!(
            mcp.dispatch_entrypoint("tb_analyze", &revoked_call)
                .is_error,
            Some(true)
        );

        // Allowed repo succeeds and returns valid 2brain.doctor/v1 scoped report.
        let mut ok_call = Map::new();
        ok_call.insert("action".into(), json!("doctor"));
        ok_call.insert("args".into(), json!({ "repo": "public" }));
        let res = mcp.dispatch_entrypoint("tb_analyze", &ok_call);
        assert_ne!(res.is_error, Some(true));
        let doc = &res.structured_content.as_ref().unwrap()["doctor"];
        assert_eq!(doc["schema_version"], json!("2brain.doctor/v1"));
        assert_eq!(doc["scope_repo"], json!("public"));
        assert_eq!(doc["summary"]["errored"], json!(0));

        // Wave 14B: tb_surprising_connections under facade + repo revocation enforces Rule #18.
        let mut sc_missing = Map::new();
        sc_missing.insert("action".into(), json!("surprising_connections"));
        sc_missing.insert("args".into(), json!({}));
        assert_eq!(
            mcp.dispatch_entrypoint("tb_analyze", &sc_missing).is_error,
            Some(true)
        );
        let mut sc_revoked = Map::new();
        sc_revoked.insert("action".into(), json!("surprising_connections"));
        sc_revoked.insert("args".into(), json!({ "repo": "secret" }));
        assert_eq!(
            mcp.dispatch_entrypoint("tb_analyze", &sc_revoked).is_error,
            Some(true)
        );
        let mut sc_ok = Map::new();
        sc_ok.insert("action".into(), json!("surprising_connections"));
        sc_ok.insert("args".into(), json!({ "repo": "public", "limit": 5 }));
        let sc_res = mcp.dispatch_entrypoint("tb_analyze", &sc_ok);
        assert_ne!(sc_res.is_error, Some(true));
        let sc = &sc_res.structured_content.as_ref().unwrap()["surprising_connections"];
        assert_eq!(sc["schema_version"], json!("2brain.surprising/v1"));
        assert_eq!(sc["scope_repo"], json!("public"));
    }

    #[test]
    fn wave19_schema_parity_rule18_link_isolation_and_poisoned_ledger_fail_closed() {
        struct RecordingDispatcher {
            calls: std::sync::Mutex<Vec<(String, Map<String, Value>)>>,
        }
        impl AppDispatcher for RecordingDispatcher {
            fn call_read(&self, verb: &str, args: &Map<String, Value>) -> Result<Value, AppError> {
                self.calls
                    .lock()
                    .unwrap()
                    .push((verb.to_owned(), args.clone()));
                Ok(json!({ verb: { "ok": true, "scope_repo": args.get("scope_repo") } }))
            }
            fn call_mutation(
                &self,
                _verb: &str,
                _args: &Map<String, Value>,
            ) -> Result<tb_app::IdempotentOutcome, AppError> {
                Ok(tb_app::IdempotentOutcome {
                    payload: json!({ "ok": true }),
                    outcome_state: Some("committed"),
                    replayed: false,
                })
            }
        }

        let rec = Arc::new(RecordingDispatcher {
            calls: std::sync::Mutex::new(Vec::new()),
        });
        let pol = LaunchPolicy {
            allow_mutations: true,
            allow_cognitive: true,
            allow_workflows: true,
            egress: Some(EgressPolicy {
                revoked_repos: vec!["secret".to_owned()],
                ..EgressPolicy::default()
            }),
            ..LaunchPolicy::default()
        };
        let mcp = TwoBrainMcp::new(Arc::clone(&rec) as Arc<dyn AppDispatcher>, pol);

        // 1. P1 Rule #18: tb_graph_health blocked and tb_follow to ::secret denied.
        let gh = mcp.dispatch_tool(
            "tb_graph_health",
            json!({ "repo": "public" }).as_object().unwrap(),
        );
        assert_eq!(gh.is_error, Some(true));

        let flw = mcp.dispatch_tool(
            "tb_follow",
            json!({ "repo": "public", "target": "hidden::secret" })
                .as_object()
                .unwrap(),
        );
        assert_eq!(flw.is_error, Some(true));

        // 2. P1 Rule #18: references/children/neighborhood/follow/resolved inject scope_repo="public".
        for (tool, args) in [
            ("tb_references", json!({ "repo": "public", "path": "a.md" })),
            ("tb_children", json!({ "repo": "public", "path": "a.md" })),
            (
                "tb_neighborhood",
                json!({ "repo": "public", "path": "a.md", "depth": 2 }),
            ),
            ("tb_resolved", json!({ "repo": "public", "path": "a.md" })),
            ("tb_follow", json!({ "repo": "public", "target": "b" })),
        ] {
            let res = mcp.dispatch_tool(tool, args.as_object().unwrap());
            assert_ne!(res.is_error, Some(true), "{tool} failed: {res:?}");
        }
        let logged = rec.calls.lock().unwrap();
        assert_eq!(logged.len(), 5);
        for (verb, forwarded) in logged.iter() {
            assert_eq!(
                forwarded.get("scope_repo").and_then(Value::as_str),
                Some("public"),
                "Rule #18: {verb} did not forward scope_repo='public'"
            );
        }
        drop(logged);

        // 3. P1 Poisoned ReadLedger fails closed on BOTH tb_write_file AND tb_run_procedure.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = mcp.ledger.lock().unwrap();
            panic!("intentional poison");
        }));
        let write_denied = mcp.dispatch_tool(
            "tb_write_file",
            json!({
                "repo": "public",
                "path": "a.md",
                "expected_hash": "0000000000000000",
                "content": "poison bypass attempt"
            })
            .as_object()
            .unwrap(),
        );
        assert_eq!(write_denied.is_error, Some(true));

        let proc_denied = mcp.dispatch_tool(
            "tb_run_procedure",
            json!({
                "spec": {
                    "schema_version": "2brain.procedure/v1",
                    "id": "p1",
                    "title": "Poison test",
                    "required_grants": ["mutations"],
                    "dry_run": false,
                    "steps": [{
                        "op": "write_file",
                        "repo": "public",
                        "path": "a.md",
                        "expected_hash": "0000000000000000",
                        "content": "poison bypass"
                    }],
                    "postconditions": []
                }
            })
            .as_object()
            .unwrap(),
        );
        assert_eq!(proc_denied.is_error, Some(true));
    }

    #[test]
    fn catalog_schema_facade_bijection_and_38_54_baseline_counts() {
        let sum = catalog_summary();
        assert_eq!(sum.readonly, 38, "default RO baseline must remain 38");
        assert_eq!(sum.core_total, 54, "core full baseline must remain 54");
        assert_eq!(sum.cognitive, 15, "cognitive tier must have 15 tools");
        assert_eq!(sum.workflows, 5, "workflow tier must have 5 tools");
        assert_eq!(sum.ingest, 1, "ingest tier must have 1 tool");
        assert_eq!(sum.session_internal, 1, "tb_response_ring internal spec");

        let all_policy = LaunchPolicy {
            allow_mutations: true,
            allow_composition: true,
            allow_workspace_shape: true,
            allow_ingest: true,
            allow_cognitive: true,
            allow_workflows: true,
            ..LaunchPolicy::default()
        };
        assert_eq!(build_tool_catalog(&all_policy).len(), sum.advertised_max);

        let mut seen_names = HashSet::new();
        let mut seen_actions = HashSet::new();
        let app = App::new(DummyStore, VaultSnapshot::empty());

        for spec in TOOL_CATALOG {
            assert!(
                seen_names.insert(spec.name),
                "duplicate tool name in TOOL_CATALOG: {}",
                spec.name
            );
            assert!(
                seen_actions.insert(spec.action),
                "duplicate tool action in TOOL_CATALOG: {}",
                spec.action
            );
            assert_eq!(
                spec.name.strip_prefix("tb_"),
                Some(spec.action),
                "tool name/action mismatch for {}",
                spec.name
            );
            assert!(
                schemas::has_explicit_schema(spec.name),
                "missing explicit schema in schemas::full_schema_for for '{}'",
                spec.name
            );
            let sch = schemas::full_schema_for(spec.name);
            assert_eq!(sch.get("type").and_then(Value::as_str), Some("object"));

            // Verify facade bijection.
            match spec.facade_router {
                FacadeRouter::Query => {
                    assert_eq!(
                        facade::resolve_facade_action("tb_query", spec.action, &all_policy)
                            .unwrap(),
                        spec.name
                    );
                }
                FacadeRouter::Mutate => {
                    assert_eq!(
                        facade::resolve_facade_action("tb_mutate", spec.action, &all_policy)
                            .unwrap(),
                        spec.name
                    );
                }
                FacadeRouter::Analyze => {
                    assert_eq!(
                        facade::resolve_facade_action("tb_analyze", spec.action, &all_policy)
                            .unwrap(),
                        spec.name
                    );
                }
                FacadeRouter::Help => {
                    assert!(matches!(spec.name, "tb_describe_tool" | "tb_search_tools"));
                }
            }

            // Verify AppDispatcher verb parity for every non-MCP-only tool.
            let mcp_only = matches!(
                spec.name,
                "tb_describe_tool"
                    | "tb_search_tools"
                    | "tb_response_ring"
                    | "tb_task_checkpoint"
                    | "tb_task_resume"
                    | "tb_task_list"
            );
            if !mcp_only {
                let empty = Map::new();
                // Note: `tb_record_decision` and `tb_record_feedback` route via call_read on AppDispatcher.
                let is_app_mutation = spec.is_mutating && spec.name != "tb_record_decision";
                let err_msg = if is_app_mutation {
                    app.call_mutation(spec.action, &empty)
                        .err()
                        .map(|e| e.to_string())
                        .unwrap_or_default()
                } else {
                    app.call_read(spec.action, &empty)
                        .err()
                        .map(|e| e.to_string())
                        .unwrap_or_default()
                };
                assert!(
                    !err_msg.contains("unknown read verb")
                        && !err_msg.contains("unknown mutation verb"),
                    "TOOL_CATALOG entry '{}' has no matching AppDispatcher verb (got: {err_msg})",
                    spec.name
                );
            }
        }

        // Verify tb_search_tools returns full catalog (>54) AND discovers tb_response_ring.
        let mcp_all = TwoBrainMcp::new(Arc::new(app), all_policy);
        let search_all = mcp_all.dispatch_tool(
            "tb_search_tools",
            json!({ "query": "tb_", "limit": 100 }).as_object().unwrap(),
        );
        assert_ne!(search_all.is_error, Some(true));
        let found = search_all.structured_content.as_ref().unwrap()["search_tools"]
            .as_array()
            .unwrap();
        assert_eq!(
            found.len(),
            sum.total_specs,
            "tb_search_tools(limit=100) must return every searchable spec including tb_response_ring"
        );
        assert!(
            found
                .iter()
                .any(|t| t["name"].as_str() == Some("tb_response_ring")),
            "tb_response_ring must be discoverable via tb_search_tools"
        );
    }

    #[test]
    fn tb_task_next_step_works_direct_facade_socket_and_enforces_rule18() {
        struct MemTaskStore(std::sync::Mutex<HashMap<String, TaskPacket>>);
        impl TaskStorePort for MemTaskStore {
            fn create_task(&self, packet: TaskPacket) -> Result<TaskPacket, AppError> {
                self.0
                    .lock()
                    .unwrap()
                    .insert(packet.task_id.clone(), packet.clone());
                Ok(packet)
            }
            fn load_task(&self, task_id: &str) -> Result<TaskPacket, AppError> {
                self.0
                    .lock()
                    .unwrap()
                    .get(task_id)
                    .cloned()
                    .ok_or_else(|| AppError::NotFound(task_id.to_owned()))
            }
            fn list_tasks(&self) -> Result<Vec<TaskPacket>, AppError> {
                Ok(self.0.lock().unwrap().values().cloned().collect())
            }
            fn checkpoint_task(
                &self,
                task_id: &str,
                _expected_revision: u64,
                next: TaskPacket,
                _allow_drop_critical: bool,
                _scope_guard: Option<&TaskScopeGuard>,
            ) -> Result<TaskPacket, AppError> {
                self.0
                    .lock()
                    .unwrap()
                    .insert(task_id.to_owned(), next.clone());
                Ok(next)
            }
        }

        let make_pkt = |id: &str, repos: Vec<&str>| TaskPacket {
            schema_version: tb_contracts::TASK_PACKET_SCHEMA_VERSION.to_owned(),
            task_id: id.to_owned(),
            revision: 1,
            title: format!("Task {id}"),
            status: tb_contracts::TaskStatus::Open,
            criterion_revision: "2brain.criterion/v1".to_owned(),
            scope_repos: repos.into_iter().map(str::to_owned).collect(),
            obligations: Vec::new(),
            budget: tb_contracts::TaskBudget {
                max_actions: 5,
                spent_actions: 0,
                max_tokens: 2000,
                spent_tokens: 0,
            },
            completed_steps: Vec::new(),
            unchecked_steps: vec!["verify".to_owned()],
            rejected_routes: Vec::new(),
            pending_operations: Vec::new(),
            evidence_digests: std::collections::BTreeMap::new(),
            updated_by: "test".to_owned(),
            updated_unix: 0,
        };

        let mut map = HashMap::new();
        map.insert("t-pub".to_owned(), make_pkt("t-pub", vec!["public"]));
        map.insert("t-unscoped".to_owned(), make_pkt("t-unscoped", vec![]));
        map.insert("t-rev".to_owned(), make_pkt("t-rev", vec!["secret"]));
        let task_store: Arc<dyn TaskStorePort> = Arc::new(MemTaskStore(std::sync::Mutex::new(map)));

        let mut snap = VaultSnapshot::empty();
        Arc::make_mut(&mut snap.members).insert(
            "public".to_owned(),
            tb_app::MemberMeta {
                repo: "public".to_owned(),
                root: "/tmp/public".to_owned(),
                role: "own".to_owned(),
                deps: Vec::new(),
            },
        );
        let app = Arc::new(App::new(DummyStore, snap));

        // 1. Gated behind --allow-workflows and budget-exempt.
        assert!(budget::is_budget_exempt_tool("tb_task_next_step"));
        let mcp_no_wf = TwoBrainMcp::new(
            Arc::clone(&app) as Arc<dyn AppDispatcher>,
            LaunchPolicy::default(),
        )
        .with_task_store(Arc::clone(&task_store));
        let denied = mcp_no_wf.dispatch_tool(
            "tb_task_next_step",
            json!({ "task_id": "t-pub" }).as_object().unwrap(),
        );
        assert_eq!(denied.is_error, Some(true));
        assert!(
            denied.structured_content.as_ref().unwrap()["error"]
                .as_str()
                .unwrap()
                .contains("policy/launch_grant")
        );

        // 2. Works directly AND via facade `tb_query(action="task_next_step")` while blocking
        //    unscoped and revoked TaskPackets under `--policy` (Rule #18).
        let wf_pol = LaunchPolicy {
            allow_workflows: true,
            tools_mode: ToolsMode::Facade,
            egress: Some(EgressPolicy {
                allowed_repos: vec!["public".to_owned()],
                revoked_repos: vec!["secret".to_owned()],
                ..EgressPolicy::default()
            }),
            ..LaunchPolicy::default()
        };
        assert_eq!(
            facade::resolve_facade_action("tb_query", "task_next_step", &wf_pol).unwrap(),
            "tb_task_next_step"
        );
        let mcp_wf = TwoBrainMcp::new(app, wf_pol).with_task_store(task_store);

        let ok = mcp_wf.dispatch_tool(
            "tb_task_next_step",
            json!({
                "task_id": "t-pub",
                "candidates": [{
                    "route_kind": "tb_search",
                    "route_params": "q=abc",
                    "estimated_calls": 1,
                    "estimated_tokens": 100,
                    "permitted": true,
                    "targets": ["verify"]
                }]
            })
            .as_object()
            .unwrap(),
        );
        assert_ne!(ok.is_error, Some(true), "expected ok, got: {ok:?}");
        assert_eq!(
            ok.structured_content.as_ref().unwrap()["decision"],
            "execute"
        );

        // Unscoped and revoked tasks fail closed under Rule #18 with uniform redacted errors (NB5).
        for blocked_id in ["t-unscoped", "t-rev"] {
            let blocked = mcp_wf.dispatch_tool(
                "tb_task_next_step",
                json!({ "task_id": blocked_id }).as_object().unwrap(),
            );
            assert_eq!(blocked.is_error, Some(true));
            let err_s = blocked.structured_content.as_ref().unwrap()["error"]
                .as_str()
                .unwrap();
            assert!(
                err_s.contains("policy/revoked")
                    && err_s.contains("outside authorized repository scope"),
                "expected uniform policy/revoked for {blocked_id}, got: {err_s}"
            );
            assert!(
                !err_s.contains("secret"),
                "NB5: revoked repo name leaked in tb_task_next_step error: {err_s}"
            );

            let resumed = mcp_wf.dispatch_tool(
                "tb_task_resume",
                json!({ "task_id": blocked_id }).as_object().unwrap(),
            );
            assert_eq!(resumed.is_error, Some(true));
            let res_err = resumed.structured_content.as_ref().unwrap()["error"]
                .as_str()
                .unwrap();
            assert!(res_err.contains("outside authorized repository scope"));
            assert!(!res_err.contains("secret"));
        }
    }

    #[test]
    fn rule18_blocks_mutation_outcome_and_cross_repo_schema_oracles() {
        let mut registry = tb_schema::SchemaRegistry::new();
        registry.add_dep("public", "revoked");
        registry.insert(
            tb_schema::parse_type_def("public", "base", "fields:\n  tldr: String\n").unwrap(),
        );
        registry.insert(tb_schema::parse_type_def("public", "pub_sub", "extends: base\n").unwrap());
        registry.insert(
            tb_schema::parse_type_def("revoked", "secret", "fields:\n  tldr: String\n").unwrap(),
        );
        registry.insert(
            tb_schema::parse_type_def("revoked", "rev_sub", "extends: base::public\n").unwrap(),
        );
        let mut snap = VaultSnapshot::empty();
        snap.registry = Arc::new(registry);
        let app = Arc::new(App::new(DummyStore, snap));
        let pol = LaunchPolicy {
            allow_mutations: true,
            allow_workflows: true,
            egress: Some(EgressPolicy {
                allowed_repos: vec!["public".to_owned()],
                revoked_repos: vec!["revoked".to_owned()],
                ..EgressPolicy::default()
            }),
            ..LaunchPolicy::default()
        };
        let mcp = TwoBrainMcp::new(app, pol);

        // 1. tb_mutation_outcome is blocked workspace-wide under repo restrictions.
        let mo = mcp.dispatch_tool(
            "tb_mutation_outcome",
            json!({ "repo": "public", "request_id": "0123456789abcdef0123456789abcdef" })
                .as_object()
                .unwrap(),
        );
        assert_eq!(mo.is_error, Some(true));
        assert!(
            mo.structured_content.as_ref().unwrap()["error"]
                .as_str()
                .unwrap()
                .contains("policy/revoked")
        );

        // 2. tb_type(type="secret::revoked") is rejected.
        let td = mcp.dispatch_tool(
            "tb_type",
            json!({ "repo": "public", "type": "secret::revoked" })
                .as_object()
                .unwrap(),
        );
        assert_eq!(td.is_error, Some(true));
        assert!(
            td.structured_content.as_ref().unwrap()["error"]
                .as_str()
                .unwrap()
                .contains("policy/revoked")
        );

        // 3. tb_subtypes and tb_type_tree leak 0 revoked subtypes.
        let subs = mcp.dispatch_tool(
            "tb_subtypes",
            json!({ "repo": "public", "type": "base" })
                .as_object()
                .unwrap(),
        );
        assert_ne!(subs.is_error, Some(true));
        let subs_json = serde_json::to_string(&subs.structured_content).unwrap();
        assert!(subs_json.contains("pub_sub"));
        assert!(!subs_json.contains("rev_sub") && !subs_json.contains("revoked"));

        // 4. tb_run_procedure rejects cross-repo LinkResolves to ::revoked.
        let proc_res = mcp.dispatch_tool(
            "tb_run_procedure",
            json!({
                "spec": {
                    "schema_version": "2brain.procedure/v1",
                    "id": "probe",
                    "title": "Probe",
                    "required_grants": ["procedures"],
                    "dry_run": true,
                    "steps": [{
                        "op": "create_file",
                        "repo": "public",
                        "path": "a.md",
                        "content": "[[secret::revoked]]"
                    }],
                    "postconditions": [{
                        "kind": "link_resolves",
                        "repo": "public",
                        "path": "a.md",
                        "target": "secret::revoked"
                    }]
                }
            })
            .as_object()
            .unwrap(),
        );
        assert_eq!(proc_res.is_error, Some(true));
        assert!(
            proc_res.structured_content.as_ref().unwrap()["error"]
                .as_str()
                .unwrap()
                .contains("policy/revoked")
        );

        // 5. NB1: whitespace around `::` in `secret:: revoked` is still rejected fail-closed.
        let ws_type = mcp.dispatch_tool(
            "tb_instances_of",
            json!({ "repo": "public", "type": "secret:: revoked" })
                .as_object()
                .unwrap(),
        );
        assert_eq!(ws_type.is_error, Some(true));
        assert!(
            ws_type.structured_content.as_ref().unwrap()["error"]
                .as_str()
                .unwrap()
                .contains("policy/revoked")
        );
    }

    #[test]
    fn tb_doctor_strips_caller_spoofed_governance_fields_and_falls_back_to_daemon_task_store() {
        struct PendingTaskStore;
        impl TaskStorePort for PendingTaskStore {
            fn create_task(&self, packet: TaskPacket) -> Result<TaskPacket, AppError> {
                Ok(packet)
            }
            fn load_task(&self, task_id: &str) -> Result<TaskPacket, AppError> {
                Err(AppError::NotFound(task_id.to_owned()))
            }
            fn list_tasks(&self) -> Result<Vec<TaskPacket>, AppError> {
                Ok(vec![TaskPacket {
                    schema_version: tb_contracts::TASK_PACKET_SCHEMA_VERSION.to_owned(),
                    task_id: "daemon-pending".to_owned(),
                    revision: 1,
                    title: "Daemon task".to_owned(),
                    status: tb_contracts::TaskStatus::Open,
                    criterion_revision: "2brain.criterion/v1".to_owned(),
                    scope_repos: vec!["public".to_owned()],
                    obligations: Vec::new(),
                    budget: tb_contracts::TaskBudget::default(),
                    completed_steps: Vec::new(),
                    unchecked_steps: vec!["step-1".to_owned()],
                    rejected_routes: Vec::new(),
                    pending_operations: vec![tb_contracts::PendingOperationRef {
                        request_id: "req-d".to_owned(),
                        verb: "edit".to_owned(),
                        target: "public/a.md".to_owned(),
                        state: "unknown".to_owned(),
                    }],
                    evidence_digests: std::collections::BTreeMap::new(),
                    updated_by: "test".to_owned(),
                    updated_unix: 0,
                }])
            }
            fn checkpoint_task(
                &self,
                _task_id: &str,
                _expected_revision: u64,
                next: TaskPacket,
                _allow_drop_critical: bool,
                _scope_guard: Option<&TaskScopeGuard>,
            ) -> Result<TaskPacket, AppError> {
                Ok(next)
            }
        }

        // B4: Without any task store, caller-spoofed governance_task_error & governance_tasks MUST
        // be stripped, and NB3 reports task_store unavailable transparently without erroring.
        let clean_app = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
        let cog_pol = LaunchPolicy {
            allow_cognitive: true,
            ..LaunchPolicy::default()
        };
        let mcp_no_ts = TwoBrainMcp::new(clean_app, cog_pol.clone());
        let spoofed = mcp_no_ts.dispatch_tool(
            "tb_doctor",
            json!({
                "only": ["governance"],
                "governance_task_error": "SPOOFED_ATTACKER_ERROR",
                "governance_tasks": [{
                    "task_id": "spoof",
                    "title": "Spoof",
                    "status": "blocked",
                    "unchecked_steps": 1,
                    "unresolved_pending_ops": 9
                }]
            })
            .as_object()
            .unwrap(),
        );
        assert_ne!(spoofed.is_error, Some(true));
        let sc = spoofed.structured_content.as_ref().unwrap();
        let chk = &sc["doctor"]["checks"][0];
        assert_eq!(chk["status"], "pass");
        assert!(
            chk["summary"]
                .as_str()
                .unwrap()
                .contains("task_store unavailable"),
            "NB3: expected transparent unavailable note, got: {}",
            chk["summary"]
        );
        assert!(
            !serde_json::to_string(sc)
                .unwrap()
                .contains("SPOOFED_ATTACKER_ERROR")
        );

        // NB3: When MCP has task_store=None (raw `.sock` mode) but daemon App has with_task_store,
        // tb_doctor still surfaces the daemon's unreconciled task AND strips caller spoof keys!
        let daemon_app = Arc::new(
            App::new(DummyStore, VaultSnapshot::empty())
                .with_task_store(Arc::new(PendingTaskStore)),
        );
        let mcp_sock = TwoBrainMcp::new(daemon_app, cog_pol);
        let sock_res = mcp_sock.dispatch_tool(
            "tb_doctor",
            json!({
                "only": ["governance"],
                "governance_task_error": "SPOOFED_ATTACKER_ERROR"
            })
            .as_object()
            .unwrap(),
        );
        assert_ne!(sock_res.is_error, Some(true));
        let sock_sc = sock_res.structured_content.as_ref().unwrap();
        let sock_chk = &sock_sc["doctor"]["checks"][0];
        assert_eq!(sock_chk["status"], "error");
        assert_eq!(
            sock_chk["findings"][0]["cause"],
            "unreconciled-task-operations"
        );
        assert!(
            !serde_json::to_string(sock_sc)
                .unwrap()
                .contains("SPOOFED_ATTACKER_ERROR")
        );
    }

    #[test]
    fn tb_wakeup_allowed_with_explicit_repo_under_policy_and_blocked_without() {
        let mut snap = VaultSnapshot::empty();
        for repo in ["public", "secret"] {
            Arc::make_mut(&mut snap.members).insert(
                repo.into(),
                tb_app::MemberMeta {
                    repo: repo.into(),
                    root: format!("/{repo}"),
                    role: "own".into(),
                    deps: Vec::new(),
                },
            );
        }
        for (repo, path, summary, decl) in [
            (
                "public",
                "gov/pub-corr.md",
                "Public governance reminder",
                Some("correction.open::tb-govern"),
            ),
            (
                "secret",
                "gov/sec-corr.md",
                "SECRET_CORRECTION_LEAK",
                Some("correction.open::tb-govern"),
            ),
        ] {
            let loc = Locator::new(repo, path).unwrap();
            let raw = format!("---\ntype: {}\ntldr: {summary}\n---\n", decl.unwrap());
            let doc = tb_syntax::parse_document(raw.as_bytes()).unwrap();
            snap.path_index
                .insert((loc.repo.clone(), loc.path.clone()), loc.clone());
            snap.files.insert(
                loc.clone(),
                Arc::new(tb_app::IndexedFile {
                    locator: loc,
                    sha256: tb_contracts::RevisionDigest::of_bytes(raw.as_bytes()),
                    short_hash: "abcd1234".into(),
                    size_bytes: raw.len(),
                    raw_text: raw.into_boxed_str(),
                    doc,
                    description: None,
                    declared_type: decl.map(str::to_owned),
                }),
            );
        }

        let app = Arc::new(App::new(DummyStore, snap));
        let mcp = TwoBrainMcp::new(
            app,
            LaunchPolicy {
                allow_cognitive: true,
                egress: Some(EgressPolicy {
                    allowed_repos: vec!["public".into()],
                    revoked_repos: vec!["secret".into()],
                    ..EgressPolicy::default()
                }),
                ..LaunchPolicy::default()
            },
        );

        // Missing repo is blocked under repo policy.
        let no_repo = mcp.dispatch_entrypoint("tb_wakeup", &Map::new());
        assert_eq!(no_repo.is_error, Some(true));

        // Revoked repo is blocked.
        let mut bad_args = Map::new();
        bad_args.insert("repo".into(), json!("secret"));
        let rev_res = mcp.dispatch_entrypoint("tb_wakeup", &bad_args);
        assert_eq!(rev_res.is_error, Some(true));

        // Explicit allowed repo succeeds with zero secret leakage.
        let mut ok_args = Map::new();
        ok_args.insert("repo".into(), json!("public"));
        let ok_res = mcp.dispatch_entrypoint("tb_wakeup", &ok_args);
        assert_ne!(ok_res.is_error, Some(true));
        let sc = ok_res.structured_content.as_ref().unwrap();
        let sc_str = serde_json::to_string(sc).unwrap();
        assert!(sc_str.contains("Public governance reminder"));
        assert!(!sc_str.contains("SECRET_CORRECTION_LEAK"));
        assert!(!sc_str.contains("secret"));
    }

    #[test]
    fn adr0010_tools_mode_default_full_repaired_concise_and_annotations_reflection() {
        // 1. Default LaunchPolicy uses ToolsMode::Full and emits complete schemas.
        let def = LaunchPolicy::default();
        assert_eq!(def.tools_mode, ToolsMode::Full);
        assert_eq!(ToolsMode::parse("full").unwrap(), ToolsMode::Full);
        assert_eq!(ToolsMode::parse("CONCISE").unwrap(), ToolsMode::Concise);
        assert_eq!(ToolsMode::parse("facade").unwrap(), ToolsMode::Facade);
        assert!(ToolsMode::parse("bogus").is_err());

        let all_full_pol = LaunchPolicy {
            allow_mutations: true,
            allow_composition: true,
            allow_workspace_shape: true,
            allow_ingest: true,
            allow_cognitive: true,
            allow_workflows: true,
            tools_mode: ToolsMode::Full,
            ..LaunchPolicy::default()
        };
        let full_tools = build_tool_catalog(&all_full_pol);
        let concise_pol = LaunchPolicy {
            tools_mode: ToolsMode::Concise,
            ..all_full_pol.clone()
        };
        let concise_tools = build_tool_catalog(&concise_pol);
        assert_eq!(full_tools.len(), concise_tools.len());

        // 2. Concise mode: tb_describe_tool & tb_search_tools keep complete schemas verbatim;
        //    all other tools keep required + typed properties (never empty `{}` for parameterized
        //    tools), strip nested prose description strings, and omit `additionalProperties: false`.
        for (ft, ct) in full_tools.iter().zip(concise_tools.iter()) {
            assert_eq!(ft.name, ct.name);
            let full_props = ft.input_schema["properties"].as_object().unwrap();
            let concise_props = ct.input_schema["properties"].as_object().unwrap();
            assert_eq!(
                full_props.len(),
                concise_props.len(),
                "concise mode dropped properties for {}",
                ct.name
            );
            assert_eq!(
                ft.input_schema.get("required"),
                ct.input_schema.get("required"),
                "concise mode altered required keys for {}",
                ct.name
            );
            assert_ne!(
                ct.input_schema.get("additionalProperties"),
                Some(&Value::Bool(false)),
                "must omit additionalProperties:false so legacy aliases remain valid ({})",
                ct.name
            );
            if matches!(ct.name.as_ref(), "tb_describe_tool" | "tb_search_tools") {
                assert_eq!(
                    ft.input_schema, ct.input_schema,
                    "{} must emit full schema verbatim in concise mode",
                    ct.name
                );
            } else {
                // Nested property descriptions are stripped in concise mode.
                for (pname, pval) in concise_props {
                    if let Some(pobj) = pval.as_object() {
                        assert!(
                            !pobj.contains_key("description"),
                            "concise mode should strip description on {}.{}",
                            ct.name,
                            pname
                        );
                    }
                }
            }

            // 3. Single-source ToolAnnotations reflection across every advertised tool.
            let spec = catalog::find_tool_spec(ft.name.as_ref()).expect("catalog spec");
            let ann = ft
                .annotations
                .as_ref()
                .expect("every tool must emit ToolAnnotations");
            assert_eq!(ann.read_only_hint, Some(spec.read_only));
            assert_eq!(ann.destructive_hint, Some(spec.destructive));
            assert_eq!(ann.idempotent_hint, Some(spec.idempotent));
            assert_eq!(ann.open_world_hint, Some(false));
            assert_eq!(ct.annotations, ft.annotations);
        }

        // Verify key semantic annotation assignments explicitly.
        for name in ["tb_record_decision", "tb_record_feedback"] {
            let spec = catalog::find_tool_spec(name).unwrap();
            assert!(!spec.read_only, "{name} mutates state");
            assert!(!spec.destructive, "{name} is non-destructive");
            assert!(!spec.idempotent, "{name} is append-only");
        }
        for name in [
            "tb_write_file",
            "tb_edit_file",
            "tb_delete_file",
            "tb_rename",
            "tb_rename_type",
        ] {
            let spec = catalog::find_tool_spec(name).unwrap();
            assert!(!spec.read_only);
            assert!(spec.destructive, "{name} must be destructive");
        }
        let setter = catalog::find_tool_spec("tb_set_workspace_member_role").unwrap();
        assert!(!setter.read_only && !setter.destructive && setter.idempotent);

        // 4. Facade routers fold annotations dynamically over their enabled ToolSpecs.
        let facade_pol = LaunchPolicy {
            tools_mode: ToolsMode::Facade,
            ..all_full_pol
        };
        let routers = facade::build_facade_catalog(&facade_pol);
        assert_eq!(routers.len(), 4);
        for r in &routers {
            let expected = match r.name.as_ref() {
                "tb_query" => facade::annotations_for_router(FacadeRouter::Query, &facade_pol),
                "tb_help" => facade::annotations_for_router(FacadeRouter::Help, &facade_pol),
                "tb_mutate" => facade::annotations_for_router(FacadeRouter::Mutate, &facade_pol),
                "tb_analyze" => facade::annotations_for_router(FacadeRouter::Analyze, &facade_pol),
                other => panic!("unexpected router {other}"),
            };
            assert_eq!(r.annotations.as_ref(), Some(&expected));
            assert_eq!(expected.open_world_hint, Some(false));
        }
    }

    #[test]
    fn adr0010_self_healing_validation_visible_hints_and_diagnostics_severity_filter() {
        let mut snap = VaultSnapshot::empty();
        Arc::make_mut(&mut snap.members).insert(
            "vault".to_owned(),
            tb_app::MemberMeta {
                repo: "vault".to_owned(),
                root: "/virtual".to_owned(),
                role: "primary".to_owned(),
                deps: vec![],
            },
        );
        snap.diagnostics = Arc::new(vec![
            tb_schema::Diagnostic {
                repo: "vault".to_owned(),
                path: "a.md".to_owned(),
                byte_start: 0,
                code: "broken-link".to_owned(),
                severity: tb_schema::Severity::Error,
                message: "err 1".to_owned(),
            },
            tb_schema::Diagnostic {
                repo: "vault".to_owned(),
                path: "b.md".to_owned(),
                byte_start: 0,
                code: "missing-desc".to_owned(),
                severity: tb_schema::Severity::Warning,
                message: "warn 1".to_owned(),
            },
            tb_schema::Diagnostic {
                repo: "vault".to_owned(),
                path: "c.md".to_owned(),
                byte_start: 0,
                code: "broken-link".to_owned(),
                severity: tb_schema::Severity::Error,
                message: "err 2".to_owned(),
            },
            tb_schema::Diagnostic {
                repo: "vault".to_owned(),
                path: "d.md".to_owned(),
                byte_start: 0,
                code: "location-mismatch".to_owned(),
                severity: tb_schema::Severity::Drift,
                message: "drift 1".to_owned(),
            },
        ]);
        let app: Arc<dyn AppDispatcher> = Arc::new(App::new(DummyStore, snap));

        let mcp = TwoBrainMcp::new(
            Arc::clone(&app),
            LaunchPolicy {
                allow_mutations: true,
                allow_cognitive: true,
                ..LaunchPolicy::default()
            },
        );

        // 1. Single-round validation returns ALL missing required fields + expected summary + visible hint.
        let bad_val = mcp.dispatch_tool("tb_validate_value", &Map::new());
        assert_eq!(bad_val.is_error, Some(true));
        let vis_text = format!("{:?}", bad_val.content[0]);
        assert!(vis_text.contains("missing required 'type'"), "{vis_text}");
        assert!(vis_text.contains("missing required 'field'"), "{vis_text}");
        assert!(vis_text.contains("missing required 'value'"), "{vis_text}");
        assert!(vis_text.contains("expected: {"), "{vis_text}");
        assert!(vis_text.contains(" | hint: "), "{vis_text}");
        let sc = bad_val.structured_content.as_ref().unwrap();
        assert_eq!(sc["reason_code"], "invalid_arguments");
        assert!(
            sc["recovery_hint"]
                .as_str()
                .unwrap()
                .contains("tb_describe_tool")
        );
        // Structured `error` keeps clean error text without duplicating ` | hint: `.
        assert!(!sc["error"].as_str().unwrap().contains(" | hint: "));

        // 2. Type mismatches are caught in one pass alongside missing required fields.
        let bad_types = mcp.dispatch_tool(
            "tb_search",
            json!({ "limit": "ten", "exact": "yes" })
                .as_object()
                .unwrap(),
        );
        assert_eq!(bad_types.is_error, Some(true));
        let bt_txt = bad_types.structured_content.as_ref().unwrap()["error"]
            .as_str()
            .unwrap();
        assert!(bt_txt.contains("missing required 'query'"), "{bt_txt}");
        assert!(
            bt_txt.contains("'limit' expected integer, got string"),
            "{bt_txt}"
        );
        assert!(
            bt_txt.contains("'exact' expected boolean, got string"),
            "{bt_txt}"
        );

        // 3. Legacy aliases remain accepted (including when canonical key is explicitly `null`),
        //    and wrong-typed alias keys are reported strictly once without duplicate pass-2 errors.
        let grep_alias =
            mcp.dispatch_tool("tb_grep", json!({ "query": "needle" }).as_object().unwrap());
        assert_ne!(grep_alias.is_error, Some(true));

        let grep_null_canon = mcp.dispatch_tool(
            "tb_grep",
            json!({ "pattern": null, "query": "needle" })
                .as_object()
                .unwrap(),
        );
        assert_ne!(grep_null_canon.is_error, Some(true));

        assert!(
            schemas::validate_tool_args(
                "tb_record_decision",
                json!({ "target_id": null, "id": "q_1", "target_kind": "question" })
                    .as_object()
                    .unwrap(),
            )
            .is_ok(),
            "null canonical target_id with valid legacy alias id must pass validation"
        );

        let dup_alias_err = schemas::validate_tool_args(
            "tb_record_decision",
            json!({ "id": 123, "target_kind": "question" })
                .as_object()
                .unwrap(),
        )
        .unwrap_err();
        assert_eq!(
            dup_alias_err
                .matches("'id' expected string, got integer")
                .count(),
            1,
            "alias key in properties must not emit duplicate errors: {dup_alias_err}"
        );

        let pm_alias_err = schemas::validate_tool_args(
            "tb_preview_mutation",
            json!({ "op": "edit_file", "old_string": 42, "to": 7 })
                .as_object()
                .unwrap(),
        )
        .unwrap_err();
        assert!(
            pm_alias_err.contains("'old_string' expected string, got integer"),
            "{pm_alias_err}"
        );
        assert!(
            pm_alias_err.contains("'to' expected string, got integer"),
            "{pm_alias_err}"
        );

        // 4. Unwrapped facade calls ALSO run single-round validation.
        let facade_mcp = TwoBrainMcp::new(
            Arc::clone(&app),
            LaunchPolicy {
                tools_mode: ToolsMode::Facade,
                allow_mutations: true,
                ..LaunchPolicy::default()
            },
        );
        let facade_err = facade_mcp.dispatch_entrypoint(
            "tb_mutate",
            json!({ "action": "write_file", "args": {} })
                .as_object()
                .unwrap(),
        );
        assert_eq!(facade_err.is_error, Some(true));
        let fe_err = facade_err.structured_content.as_ref().unwrap()["error"]
            .as_str()
            .unwrap();
        assert!(fe_err.contains("missing required 'repo'"), "{fe_err}");
        assert!(fe_err.contains("missing required 'path'"), "{fe_err}");
        assert!(
            fe_err.contains("missing required 'expected_hash'"),
            "{fe_err}"
        );
        assert!(fe_err.contains("missing required 'content'"), "{fe_err}");

        // 5. Launch grants still take precedence over argument validation (fail-closed order).
        let ro_mcp = TwoBrainMcp::new(Arc::clone(&app), LaunchPolicy::default());
        let grant_err = ro_mcp.dispatch_tool("tb_write_file", &Map::new());
        assert_eq!(grant_err.is_error, Some(true));
        assert_eq!(
            grant_err.structured_content.as_ref().unwrap()["reason_code"],
            "launch_grant"
        );

        // 6. `tb_diagnostics` optional `severity` filter (case-insensitive trim + paging + fail-closed).
        let err_page1 = mcp.dispatch_tool(
            "tb_diagnostics",
            json!({ "severity": " ERROR ", "limit": 1, "offset": 0 })
                .as_object()
                .unwrap(),
        );
        assert_ne!(err_page1.is_error, Some(true));
        let ep1 = err_page1.structured_content.as_ref().unwrap();
        assert_eq!(ep1["total"], 2);
        assert_eq!(ep1["diagnostics"].as_array().unwrap().len(), 1);
        assert_eq!(ep1["next_offset"], 1);
        assert_eq!(ep1["diagnostics"][0]["severity"], "error");

        let warn_res = mcp.dispatch_tool(
            "tb_diagnostics",
            json!({ "severity": "warning" }).as_object().unwrap(),
        );
        assert_ne!(warn_res.is_error, Some(true));
        assert_eq!(warn_res.structured_content.as_ref().unwrap()["total"], 1);

        let info_res = mcp.dispatch_tool(
            "tb_diagnostics",
            json!({ "severity": "info" }).as_object().unwrap(),
        );
        assert_ne!(info_res.is_error, Some(true));
        assert_eq!(info_res.structured_content.as_ref().unwrap()["total"], 1);

        let bad_sev = mcp.dispatch_tool(
            "tb_diagnostics",
            json!({ "severity": "critical" }).as_object().unwrap(),
        );
        assert_eq!(bad_sev.is_error, Some(true));
        assert_eq!(
            bad_sev.structured_content.as_ref().unwrap()["reason_code"],
            "invalid_arguments"
        );

        // Empty string severity also fails closed.
        let empty_sev = mcp.dispatch_tool(
            "tb_diagnostics",
            json!({ "severity": "   " }).as_object().unwrap(),
        );
        assert_eq!(empty_sev.is_error, Some(true));
        assert_eq!(
            empty_sev.structured_content.as_ref().unwrap()["reason_code"],
            "invalid_arguments"
        );
    }

    #[test]
    fn t2_t4_t5_t9_wave36_mcp_mutations_hints_and_mentions_surface() {
        // Verify exact tool catalog counts are 100% preserved (38 RO / 54 core / 15 cognitive).
        let summary = catalog_summary();
        assert_eq!(summary.readonly, 38);
        assert_eq!(summary.core_total, 54);
        assert_eq!(summary.cognitive, 15);

        struct LiveEditDispatcher {
            snapshot: Arc<VaultSnapshot>,
            seen_scope_repos: Mutex<Vec<Option<String>>>,
        }
        impl AppDispatcher for LiveEditDispatcher {
            fn local_snapshot(&self) -> Option<Arc<VaultSnapshot>> {
                Some(Arc::clone(&self.snapshot))
            }
            fn call_read(&self, verb: &str, args: &Map<String, Value>) -> Result<Value, AppError> {
                match verb {
                    "content" => {
                        let repo = args.get("repo").and_then(Value::as_str).unwrap_or("public");
                        let path = args
                            .get("path")
                            .and_then(Value::as_str)
                            .unwrap_or("note.md");
                        let raw = "# Note\n\nOriginal text.\n";
                        let digest =
                            tb_contracts::RevisionDigest::of_bytes(raw.as_bytes()).to_hex();
                        Ok(json!({
                            "content": {
                                "repo": repo,
                                "path": path,
                                "text": raw,
                                "sha256": digest,
                                "hash": &digest[..8],
                                "truncated": false
                            }
                        }))
                    }
                    "detect_gaps" => {
                        let inc = args
                            .get("include_mentions")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        if inc {
                            Ok(json!({
                                "detect_gaps": { "gaps": [] },
                                "unlinked_mentions": {
                                    "schema_version": "2brain.unlinked-mentions/v1",
                                    "mentions": []
                                },
                                "generation": 1
                            }))
                        } else {
                            Ok(json!({
                                "detect_gaps": { "gaps": [] },
                                "generation": 1
                            }))
                        }
                    }
                    other => Err(AppError::Unsupported(other.to_owned())),
                }
            }
            fn call_mutation(
                &self,
                verb: &str,
                args: &Map<String, Value>,
            ) -> Result<tb_app::IdempotentOutcome, AppError> {
                self.seen_scope_repos.lock().unwrap().push(
                    args.get("scope_repo")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                );
                if verb == "edit_file"
                    && args.get("old_str").and_then(Value::as_str) == Some("NON_EXISTENT")
                {
                    return Err(AppError::InvalidArguments(
                        "target text not found in current file".into(),
                    ));
                }
                Ok(tb_app::IdempotentOutcome {
                    payload: json!({
                        verb: {
                            "repo": args.get("repo").and_then(Value::as_str).unwrap_or("public"),
                            "path": args.get("path").and_then(Value::as_str).unwrap_or("note.md"),
                            "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                            "hash": "aaaaaaaa",
                            "commit": "c1"
                        },
                        "post_write_diagnostics": [],
                        "post_write_diagnostics_total": 0,
                        "post_write_diagnostics_truncated": false
                    }),
                    outcome_state: None,
                    replayed: false,
                })
            }
        }

        let mut snap = VaultSnapshot::empty();
        Arc::make_mut(&mut snap.members).insert(
            "public".into(),
            tb_app::MemberMeta {
                repo: "public".into(),
                root: "/public".into(),
                role: "own".into(),
                deps: Vec::new(),
            },
        );
        let disp = Arc::new(LiveEditDispatcher {
            snapshot: Arc::new(snap),
            seen_scope_repos: Mutex::new(Vec::new()),
        });
        let egress = EgressPolicy {
            allowed_repos: vec!["public".into()],
            ..EgressPolicy::default()
        };
        let mcp = TwoBrainMcp::new(
            Arc::clone(&disp) as Arc<dyn AppDispatcher>,
            LaunchPolicy {
                allow_mutations: true,
                allow_cognitive: true,
                egress: Some(egress),
                ..LaunchPolicy::default()
            },
        );

        // T2: Under repo restrictions, `tb_create_file` forwards `scope_repo == "public"`.
        let created = mcp.dispatch_tool(
            "tb_create_file",
            json!({ "repo": "public", "path": "new.md", "content": "# New\n[[secret::revoked]]\n" })
                .as_object()
                .unwrap(),
        );
        assert_ne!(created.is_error, Some(true));
        assert_eq!(
            disp.seen_scope_repos.lock().unwrap().as_slice(),
            &[Some("public".to_owned())]
        );

        // Arm ReadLedger via full `tb_content`.
        let content_res = mcp.dispatch_tool(
            "tb_content",
            json!({ "repo": "public", "path": "note.md" })
                .as_object()
                .unwrap(),
        );
        assert_ne!(content_res.is_error, Some(true));
        let expected_hash = content_res.structured_content.as_ref().unwrap()["content"]["sha256"]
            .as_str()
            .unwrap()
            .to_owned();

        // T5: Even AFTER ReadLedger is armed, a tampered/stale `read_receipt` stays 100% fail-closed
        //     (`is_error == true`, `reason_code == "prior_read"`) AND emits precision stdio hint in
        //     BOTH `content[0].text` and `structured_content`!
        let bad_rcpt = mcp.dispatch_tool(
            "tb_edit_file",
            json!({
                "repo": "public",
                "path": "note.md",
                "expected_hash": expected_hash,
                "read_receipt": "tampered.stale.receipt",
                "old_str": "Original text.",
                "new_str": "Updated text."
            })
            .as_object()
            .unwrap(),
        );
        assert_eq!(bad_rcpt.is_error, Some(true));
        let sc5 = bad_rcpt.structured_content.as_ref().unwrap();
        assert_eq!(sc5["reason_code"], "prior_read");
        let hint5 = sc5["recovery_hint"].as_str().unwrap();
        assert!(hint5.contains("omit read_receipt"), "hint5: {hint5}");
        let txt5 = bad_rcpt.content[0].as_text().unwrap().text.as_str();
        assert!(txt5.contains("omit read_receipt"), "txt5: {txt5}");

        // T4: Omitting `read_receipt` on stateful stdio uses armed ReadLedger -> reaches edit_file
        //     and returns `reason_code == "target_not_found"` with `tb_content` + `old_str` hint!
        let miss = mcp.dispatch_tool(
            "tb_edit_file",
            json!({
                "repo": "public",
                "path": "note.md",
                "expected_hash": expected_hash,
                "old_str": "NON_EXISTENT",
                "new_str": "Updated text."
            })
            .as_object()
            .unwrap(),
        );
        assert_eq!(miss.is_error, Some(true));
        let sc4 = miss.structured_content.as_ref().unwrap();
        assert_eq!(sc4["reason_code"], "target_not_found");
        let hint4 = sc4["recovery_hint"].as_str().unwrap();
        assert!(hint4.contains("tb_content") && hint4.contains("old_str"));
        let txt4 = miss.content[0].as_text().unwrap().text.as_str();
        assert!(txt4.contains("old_str"), "txt4: {txt4}");
        // Also verify `edit_file` forwarded `scope_repo == "public"`.
        assert_eq!(
            disp.seen_scope_repos.lock().unwrap().last(),
            Some(&Some("public".to_owned()))
        );

        // T9: `tb_detect_gaps` schema advertises `include_mentions`, `mention_max_df`, `mention_min_distance`
        //     and unrestricted MCP passes them cleanly.
        let unres_mcp = TwoBrainMcp::new(
            Arc::clone(&disp) as Arc<dyn AppDispatcher>,
            LaunchPolicy {
                allow_mutations: true,
                allow_cognitive: true,
                ..LaunchPolicy::default()
            },
        );
        // B2: Unrestricted writes MUST strip caller-spoofed `"scope_repo"`.
        let spoof_create = unres_mcp.dispatch_tool(
            "tb_create_file",
            json!({
                "repo": "public",
                "path": "spoof.md",
                "content": "# Spoof\n",
                "scope_repo": "other-repo"
            })
            .as_object()
            .unwrap(),
        );
        assert_ne!(spoof_create.is_error, Some(true));
        assert_eq!(
            disp.seen_scope_repos.lock().unwrap().last(),
            Some(&None),
            "unrestricted tb_create_file must strip caller-spoofed scope_repo"
        );
        let unres_content = unres_mcp.dispatch_tool(
            "tb_content",
            json!({ "repo": "public", "path": "note.md" })
                .as_object()
                .unwrap(),
        );
        let unres_hash = unres_content.structured_content.as_ref().unwrap()["content"]["sha256"]
            .as_str()
            .unwrap()
            .to_owned();
        let spoof_write = unres_mcp.dispatch_tool(
            "tb_write_file",
            json!({
                "repo": "public",
                "path": "note.md",
                "expected_hash": unres_hash,
                "content": "# Updated\n",
                "scope_repo": "other-repo"
            })
            .as_object()
            .unwrap(),
        );
        assert_ne!(spoof_write.is_error, Some(true));
        assert_eq!(
            disp.seen_scope_repos.lock().unwrap().last(),
            Some(&None),
            "unrestricted tb_write_file must strip caller-spoofed scope_repo"
        );

        let g_def = unres_mcp.dispatch_tool("tb_detect_gaps", &Map::new());
        assert_ne!(g_def.is_error, Some(true));
        assert!(
            g_def
                .structured_content
                .as_ref()
                .unwrap()
                .get("unlinked_mentions")
                .is_none()
        );
        let g_inc = unres_mcp.dispatch_tool(
            "tb_detect_gaps",
            json!({ "include_mentions": true, "mention_max_df": 5, "mention_min_distance": 3 })
                .as_object()
                .unwrap(),
        );
        assert_ne!(g_inc.is_error, Some(true));
        assert!(
            g_inc
                .structured_content
                .as_ref()
                .unwrap()
                .get("unlinked_mentions")
                .is_some()
        );
    }

    #[test]
    fn t8_wave37_mcp_catalog_invariant_context_as_of_and_record_decision_keep_separate() {
        // 1. MCP tool catalog counts remain bit-identical at 38 RO / 54 core / 15 cognitive / 5 workflow.
        let summary = catalog_summary();
        assert_eq!(summary.readonly, 38);
        assert_eq!(summary.core_total, 54);
        assert_eq!(summary.cognitive, 15);
        assert_eq!(summary.workflows, 5);

        // 2. `tb_context` schema advertises `as_of` string and validates cleanly.
        let ctx_schema = schemas::full_schema_for("tb_context");
        assert_eq!(ctx_schema["properties"]["as_of"]["type"], json!("string"));
        let ok_ctx = json!({ "query": "tls", "as_of": "2026-03-01" });
        assert!(schemas::validate_tool_args("tb_context", ok_ctx.as_object().unwrap()).is_ok());
        let bad_ctx = json!({ "query": "tls", "as_of": 20260301 });
        assert!(schemas::validate_tool_args("tb_context", bad_ctx.as_object().unwrap()).is_err());

        // 3. `tb_record_decision` schema advertises `keep_separate` + `wording_revision` integer,
        //    and SEP-2663 elicitation advertises `keep_separate`.
        let rd_schema = schemas::full_schema_for("tb_record_decision");
        let dec_enum = rd_schema["properties"]["decision"]["enum"]
            .as_array()
            .unwrap();
        assert!(dec_enum.contains(&json!("keep_separate")));
        assert_eq!(
            rd_schema["properties"]["wording_revision"]["type"],
            json!("integer")
        );
        let ok_rd = json!({
            "target_id": "q_1234",
            "target_kind": "question",
            "decision": "keep_separate",
            "wording_revision": 2
        });
        assert!(
            schemas::validate_tool_args("tb_record_decision", ok_rd.as_object().unwrap()).is_ok()
        );
        let bad_rd = json!({
            "target_id": "q_1234",
            "target_kind": "question",
            "decision": "keep_separate",
            "wording_revision": "two"
        });
        assert!(
            schemas::validate_tool_args("tb_record_decision", bad_rd.as_object().unwrap()).is_err()
        );

        let elicit = build_review_decision_elicitation("q_1234").expect("elicitation");
        let elicit_json = serde_json::to_value(&elicit).expect("serialize elicitation");
        assert!(
            elicit_json.to_string().contains("keep_separate"),
            "SEP-2663 elicitation must advertise keep_separate: {elicit_json}"
        );
    }

    #[test]
    fn t5_mcp_policy_rejects_procedure_history_and_preserves_catalog_counts() {
        // 1. Exact MCP catalog baseline counts remain unchanged (38 RO / 54 core / 15 cog / 5 wf).
        let summary = catalog_summary();
        assert_eq!(summary.readonly, 38);
        assert_eq!(summary.core_total, 54);
        assert_eq!(summary.cognitive, 15);
        assert_eq!(summary.workflows, 5);
        assert!(
            catalog::find_tool_spec("tb_procedure_history").is_none(),
            "procedure_history must stay strictly off TOOL_CATALOG"
        );
        assert!(
            catalog::find_tool_by_action("procedure_history").is_none(),
            "procedure_history action must stay strictly off facade routing"
        );

        // 2. Both `Full` and `Facade` modes with `--allow-workflows --allow-cognitive --policy`
        //    MUST reject `tb_procedure_history` and `tb_query(action="procedure_history")`.
        let disp: Arc<dyn AppDispatcher> = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
        let egress = EgressPolicy {
            allowed_repos: vec!["vault".to_owned()],
            revoked_repos: vec!["secret".to_owned()],
            ..EgressPolicy::default()
        };

        for mode in [ToolsMode::Full, ToolsMode::Facade] {
            let policy = LaunchPolicy {
                allow_workflows: true,
                allow_cognitive: true,
                tools_mode: mode,
                egress: Some(egress.clone()),
                ..LaunchPolicy::default()
            };

            let server = TwoBrainMcp::try_new(Arc::clone(&disp), policy).expect("mcp init");

            // 1. Direct `tb_procedure_history` entrypoint MUST be rejected as `unknown tool`
            //    even when supplying an explicitly allowed `repo: "vault"`.
            let direct_args = json!({ "repo": "vault", "limit": 20 });
            let res_direct = server
                .dispatch_entrypoint("tb_procedure_history", direct_args.as_object().unwrap());
            assert_eq!(
                res_direct.is_error,
                Some(true),
                "mode={mode:?}: tb_procedure_history must fail closed"
            );
            let txt_direct = format!("{:?}", res_direct.content);
            assert!(
                txt_direct.contains("unknown tool"),
                "mode={mode:?}: expected unknown tool, got {txt_direct}"
            );

            // 2. Without `repo`, active `--policy` also fails closed.
            let direct_no_repo = json!({ "limit": 20 });
            let res_no_repo = server
                .dispatch_entrypoint("tb_procedure_history", direct_no_repo.as_object().unwrap());
            assert_eq!(res_no_repo.is_error, Some(true));

            // 3. Exercise the actual `dispatch_entrypoint("tb_query", ...)` router path
            //    (in `ToolsMode::Facade` this walks `resolve_entrypoint` -> `facade::resolve_facade_action`
            //    and MUST reject `procedure_history` as `unknown action`; in `ToolsMode::Full` as `unknown tool`).
            let facade_args = match mode {
                ToolsMode::Facade => json!({
                    "action": "procedure_history",
                    "args": { "repo": "vault", "limit": 20 }
                }),
                ToolsMode::Full | ToolsMode::Concise => json!({
                    "action": "procedure_history",
                    "repo": "vault",
                    "limit": 20
                }),
            };
            let res_facade =
                server.dispatch_entrypoint("tb_query", facade_args.as_object().unwrap());
            assert_eq!(
                res_facade.is_error,
                Some(true),
                "mode={mode:?}: tb_query(action=procedure_history) must fail closed"
            );
            let txt_facade = format!("{:?}", res_facade.content);
            match mode {
                ToolsMode::Facade => assert!(
                    txt_facade.contains("unknown action"),
                    "mode=Facade: expected facade unknown action, got {txt_facade}"
                ),
                ToolsMode::Full | ToolsMode::Concise => assert!(
                    txt_facade.contains("unknown tool"),
                    "mode={mode:?}: expected unknown tool, got {txt_facade}"
                ),
            }
        }
    }
}
