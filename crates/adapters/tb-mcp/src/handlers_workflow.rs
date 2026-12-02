//! Durable task-packet and bounded procedure workflow handlers (`--allow-workflows`).

use std::collections::HashSet;

use rmcp::model::CallToolResult;
use serde_json::{Map, Value, json};
use tb_app::{Postcondition, ProcedureSpec, ProcedureStep, TaskScopeGuard};
use tb_contracts::TaskPacket;

use crate::{TwoBrainMcp, err_text, map_app, map_mutation, ok_json, req_str};

impl TwoBrainMcp {
    pub(crate) fn handle_task_checkpoint(&self, args: &Map<String, Value>) -> CallToolResult {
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

    pub(crate) fn handle_task_resume(&self, args: &Map<String, Value>) -> CallToolResult {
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

    pub(crate) fn handle_task_list(&self) -> CallToolResult {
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

    pub(crate) fn handle_task_next_step(&self, args: &Map<String, Value>) -> CallToolResult {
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

    pub(crate) fn handle_run_procedure(&self, args: &Map<String, Value>) -> CallToolResult {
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
}
