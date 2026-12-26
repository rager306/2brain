//! Read, preview, context, response-ring, facade-help, and SEM-02/historical `tb_content` handlers.

use rmcp::model::CallToolResult;
use serde_json::{Map, Value, json};

use crate::policy::{EgressPolicy, RISK_ACK_TTL_SECS};
use crate::{TwoBrainMcp, err_text, ok_json, opt_str, opt_usize, schemas};

impl TwoBrainMcp {
    pub(crate) fn handle_facade_help(&self, args: &Map<String, Value>) -> CallToolResult {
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

    pub(crate) fn handle_preview_mutation(&self, args: &Map<String, Value>) -> CallToolResult {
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

    pub(crate) fn handle_context(&self, args: &Map<String, Value>) -> CallToolResult {
        match self.dispatcher.call_read("context", args) {
            Ok(payload) => {
                if payload["context"]["not_modified"].as_bool() == Some(true) {
                    let saved_tokens = usize::try_from(
                        payload["context"]["budget"]["saved_tokens"]
                            .as_u64()
                            .unwrap_or(0),
                    )
                    .unwrap_or(usize::MAX);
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

    pub(crate) fn handle_response_ring(&self, args: &Map<String, Value>) -> CallToolResult {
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

    pub(crate) fn handle_content(&self, args: &Map<String, Value>) -> CallToolResult {
        let dedup = args.get("dedup").and_then(Value::as_bool).unwrap_or(false);
        let caller_historical = args.get("at_commit").is_some_and(|v| !v.is_null());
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
                let retained = content_obj
                    .get("retention")
                    .and_then(|r| r.get("retained"))
                    .and_then(Value::as_bool)
                    == Some(true);
                let is_historical = caller_historical || retained;
                // SEM-02 + U3/R2: ONLY a complete, non-truncated LIVE read arms the stateful
                // ReadLedger, emits a stateless HMAC `read_receipt`, or interacts with
                // `ResponseRing`/`SavingsLedger`. Historical Git-object reads NEVER arm writes
                // or touch session caches (even when `dedup: true`).
                if !truncated
                    && !is_historical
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
}
