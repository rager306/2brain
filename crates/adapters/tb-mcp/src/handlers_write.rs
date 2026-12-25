//! Guarded file mutation, batch, ingest, and risk-ack verification handlers.

use rmcp::model::CallToolResult;
use serde_json::{Map, Value, json};
use tb_app::AppError;
use tb_contracts::Locator;

use crate::policy::EgressPolicy;
use crate::{TwoBrainMcp, err_text, map_mutation, opt_str, req_str};

impl TwoBrainMcp {
    pub(crate) fn check_risk_ack_for_file_op(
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

    pub(crate) fn check_risk_ack_for_rename_type(
        &self,
        args: &Map<String, Value>,
    ) -> Result<(), String> {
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

    pub(crate) fn handle_create_file(&self, args: &Map<String, Value>) -> CallToolResult {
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

    /// Enforce SEM-02 prior-read gate for every existing-file operation in `tb_batch`
    /// BEFORE executing step 0, and invalidate all modified `(repo, path)` ledger entries.
    pub(crate) fn handle_batch(&self, args: &Map<String, Value>) -> CallToolResult {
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

    pub(crate) fn handle_ingest(&self, args: &Map<String, Value>) -> CallToolResult {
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

    pub(crate) fn handle_guarded_mutation(
        &self,
        verb: &str,
        args: &Map<String, Value>,
    ) -> CallToolResult {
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

        let res = if matches!(verb, "write_file" | "edit_file" | "rename_block_id")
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
