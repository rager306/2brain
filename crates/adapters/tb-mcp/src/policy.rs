//! Launch/egress/revocation policy, audit preflight/recording, SEM-02 `ReadLedger`,
//! and stateless HMAC-SHA256 `ReceiptSigner` (`read_receipt` & `risk_ack_token`).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::time::{SystemTime, UNIX_EPOCH};

use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tb_app::{Postcondition, ProcedureSpec, ProcedureStep};
use tb_contracts::TaskPacket;
use thiserror::Error;

use crate::{ToolTier, TwoBrainMcp, catalog, opt_str};

pub(crate) const READ_RECEIPT_TTL_SECS: u64 = 900;
pub(crate) const RISK_ACK_TTL_SECS: u64 = 4 * 3600;
pub(crate) const MAX_ARMED_READS: usize = 1024;

pub(crate) fn is_mutating_tool(name: &str) -> bool {
    catalog::is_mutating_tool(name)
}

pub(crate) fn is_cognitive_tool(name: &str) -> bool {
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
    seq: u64,
}

/// Session-local bounded ledger of complete, non-truncated `tb_content` reads (SEM-02).
pub(crate) struct ReadLedger {
    armed: HashMap<(String, String), ArmedRead>,
    next_seq: u64,
    max_entries: usize,
}

impl Default for ReadLedger {
    fn default() -> Self {
        Self::with_capacity(MAX_ARMED_READS)
    }
}

impl ReadLedger {
    pub(crate) fn with_capacity(max_entries: usize) -> Self {
        Self {
            armed: HashMap::new(),
            next_seq: 0,
            max_entries: max_entries.max(1),
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.armed.len()
    }

    pub(crate) fn clear(&mut self) {
        self.armed.clear();
    }
    fn evict_oldest_if_full(&mut self, incoming: &(String, String)) {
        if self.armed.len() < self.max_entries || self.armed.contains_key(incoming) {
            return;
        }
        if let Some(evict_key) = self
            .armed
            .iter()
            .min_by(|(ka, va), (kb, vb)| va.seq.cmp(&vb.seq).then_with(|| ka.cmp(kb)))
            .map(|(k, _)| k.clone())
        {
            self.armed.remove(&evict_key);
        }
    }

    pub(crate) fn record_whole_read(
        &mut self,
        repo: &str,
        path: &str,
        short_hash: String,
        sha256: String,
    ) {
        let key = (repo.to_owned(), path.to_owned());
        self.evict_oldest_if_full(&key);
        self.next_seq = self.next_seq.saturating_add(1);
        self.armed.insert(
            key,
            ArmedRead {
                short_hash,
                sha256,
                seq: self.next_seq,
            },
        );
    }

    pub(crate) fn invalidate(&mut self, repo: &str, path: &str) {
        self.armed.remove(&(repo.to_owned(), path.to_owned()));
    }

    pub(crate) fn verify_write(
        &self,
        repo: &str,
        path: &str,
        expected_hash: &str,
    ) -> Result<(), String> {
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
pub(crate) struct ReceiptSigner {
    key: [u8; 32],
}

impl ReceiptSigner {
    pub(crate) fn try_ephemeral() -> Result<Self, McpServerError> {
        let mut key = [0u8; 32];
        getrandom::fill(&mut key).map_err(|e| {
            McpServerError::Transport(format!("OS CSPRNG entropy unavailable: {e}"))
        })?;
        Ok(Self { key })
    }

    pub(crate) fn sign(&self, repo: &str, path: &str, short_hash: &str, sha256: &str) -> String {
        let exp = now_unix_secs().saturating_add(READ_RECEIPT_TTL_SECS);
        let payload = format!("v1|{exp}|{repo}|{path}|{short_hash}|{sha256}|whole");
        let tag = hmac_sha256_hex(&self.key, payload.as_bytes());
        format!("{payload}|{tag}")
    }

    pub(crate) fn verify(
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
    pub(crate) fn sign_risk_ack(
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

    pub(crate) fn verify_risk_ack_file(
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

    pub(crate) fn verify_risk_ack_rename_type(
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

pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

impl LaunchPolicy {
    #[must_use]
    pub const fn capability_grants(&self) -> catalog::CapabilityGrants {
        catalog::CapabilityGrants {
            allow_mutations: self.allow_mutations,
            allow_composition: self.allow_composition,
            allow_workspace_shape: self.allow_workspace_shape,
            allow_ingest: self.allow_ingest,
            allow_cognitive: self.allow_cognitive,
            allow_workflows: self.allow_workflows,
        }
    }
}

impl catalog::ToolSpec {
    #[must_use]
    pub const fn is_enabled(&self, policy: &LaunchPolicy) -> bool {
        self.is_enabled_for(policy.capability_grants())
    }

    #[must_use]
    pub const fn is_searchable(&self, policy: &LaunchPolicy) -> bool {
        self.is_searchable_for(policy.capability_grants())
    }
}

pub(crate) fn check_launch_grant(name: &str, policy: &LaunchPolicy) -> Result<(), String> {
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

impl TwoBrainMcp {
    pub(crate) fn require_egress_allowed(&self) -> Result<(), McpError> {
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

    pub(crate) fn check_egress_and_revocation(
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

    pub(crate) fn apply_payload_mode(&self, mut res: CallToolResult) -> CallToolResult {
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

    pub(crate) fn record_audit_if_needed(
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
}
