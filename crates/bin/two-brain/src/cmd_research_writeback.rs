#![cfg(feature = "research")]
//! Stage-dir atomic writes, rehearsed `--apply` execution with independent postcondition
//! verification, `RunReceipt` persistence, `EpisodeObservation` emission, and output formatting
//! for `2brain research` (`ADR-0014`).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::json;
use tb_app::{
    OperationStepResult, RUN_RECEIPT_SCHEMA_VERSION, ResearchWritebackPlan, RunReceipt,
    RunReceiptStorePort, VaultSnapshot, build_research_episode_observation,
    verify_research_postconditions,
};
use tb_fs_git::FsWorkspaceStore;
use tb_journal::RunReceiptStore;
use tb_research::{FinalizedResearch, RESEARCH_SCHEMA_VERSION};

use crate::enrich::{append_bytes_nofollow, write_file_atomic_nofollow};
use crate::rehearsal::{RehearsalCreateContext, rehearse_and_apply_creates};

static RESEARCH_EPISODE_SEQ: AtomicU64 = AtomicU64::new(1);

pub(crate) struct WritebackExecCtx<'a> {
    pub(crate) canonical_ws: &'a Path,
    pub(crate) stage_root: &'a Path,
    pub(crate) target_repo: &'a str,
    pub(crate) snap: &'a VaultSnapshot,
    pub(crate) store: &'a FsWorkspaceStore,
    pub(crate) finalized: &'a FinalizedResearch,
    pub(crate) plan: &'a ResearchWritebackPlan,
    pub(crate) apply: bool,
    pub(crate) git_context: Option<&'a (PathBuf, PathBuf, String)>,
    pub(crate) emit_episodes: Option<&'a Path>,
}

pub(crate) struct WritebackExecOutcome {
    pub(crate) stage_dir: String,
    pub(crate) staged_files: Vec<String>,
    pub(crate) procedure_path: String,
    pub(crate) applied: bool,
    pub(crate) rollback_tag: Option<String>,
    pub(crate) commit_sha: Option<String>,
    pub(crate) run_receipt_sha256: Option<String>,
    pub(crate) postconditions_verified: Option<bool>,
    pub(crate) episodes_path: Option<String>,
    pub(crate) dlp_blocked: usize,
}

fn stage_drafts_and_procedure(
    ctx: &WritebackExecCtx<'_>,
) -> Result<(Vec<String>, PathBuf), (i32, String)> {
    let mut staged_files = Vec::with_capacity(ctx.finalized.drafts.len());
    for draft in &ctx.finalized.drafts {
        let out_path = ctx.stage_root.join(&draft.relative_path);
        write_file_atomic_nofollow(&out_path, draft.content.as_bytes())
            .map_err(|e| (1, format!("staging '{}': {e}", out_path.display())))?;
        staged_files.push(out_path.display().to_string());
    }
    let proc_path = ctx.stage_root.join("procedure.json");
    let proc_bytes = serde_json::to_vec_pretty(&ctx.plan.procedure)
        .map_err(|e| (1, format!("serializing procedure.json: {e}")))?;
    write_file_atomic_nofollow(&proc_path, &proc_bytes)
        .map_err(|e| (1, format!("writing procedure.json: {e}")))?;
    Ok((staged_files, proc_path))
}

pub(crate) fn execute_writeback(
    ctx: &WritebackExecCtx<'_>,
    dlp_blocked: usize,
) -> Result<WritebackExecOutcome, (i32, String)> {
    let (staged_files, proc_path) = stage_drafts_and_procedure(ctx)?;
    let (applied, rollback_tag, commit_sha, run_receipt_sha256, postconditions_verified) =
        if ctx.apply && !ctx.plan.creates.is_empty() {
            let (repo_root, git_top, member_pfx) = ctx
                .git_context
                .ok_or_else(|| (2, "missing validated Git context for --apply".to_owned()))?;
            let commit_msg = format!(
                "2brain: research '{}' created {} note(s)",
                ctx.finalized.task_id,
                ctx.plan.creates.len()
            );
            let (tag, commit) = rehearse_and_apply_creates(&RehearsalCreateContext {
                canonical_ws: ctx.canonical_ws,
                repo_root: repo_root.as_path(),
                git_toplevel: git_top.as_path(),
                member_prefix: member_pfx.as_str(),
                target_repo: ctx.target_repo,
                store: ctx.store,
                snap: ctx.snap,
                creates: &ctx.plan.creates,
                commit_message: &commit_msg,
                tag_prefix: "pre-research",
            })
            .map_err(|e| (1, e))?;
            let (receipt_sha, verified) =
                verify_and_persist_receipt(ctx, &commit).map_err(|e| (1, e))?;
            (
                true,
                Some(tag),
                Some(commit),
                Some(receipt_sha),
                Some(verified),
            )
        } else {
            (false, None, None, None, None)
        };

    let episodes_path = match ctx.emit_episodes {
        Some(ep_path) => {
            append_research_episode(ep_path, ctx.finalized)
                .map_err(|e| (1, format!("appending EpisodeObservation: {e}")))?;
            Some(ep_path.display().to_string())
        }
        None => None,
    };

    Ok(WritebackExecOutcome {
        stage_dir: ctx.stage_root.display().to_string(),
        staged_files,
        procedure_path: proc_path.display().to_string(),
        applied,
        rollback_tag,
        commit_sha,
        run_receipt_sha256,
        postconditions_verified,
        episodes_path,
        dlp_blocked,
    })
}

fn evaluate_post_commit_conditions(
    ctx: &WritebackExecCtx<'_>,
) -> (Vec<tb_app::PostconditionResult>, Option<String>) {
    match tb_fs_git::load_snapshot(ctx.canonical_ws) {
        Ok((reloaded_store, reloaded_snap)) => (
            verify_research_postconditions(
                &reloaded_store,
                Ok(&reloaded_snap),
                &ctx.plan.procedure,
                ctx.target_repo,
            ),
            None,
        ),
        Err(e) => {
            let reason = format!("post-commit snapshot reload failed: {e}");
            let res = verify_research_postconditions(
                ctx.store,
                Err(&reason),
                &ctx.plan.procedure,
                ctx.target_repo,
            );
            (res, Some(reason))
        }
    }
}

fn build_committed_steps(ctx: &WritebackExecCtx<'_>, commit_sha: &str) -> Vec<OperationStepResult> {
    ctx.plan
        .creates
        .iter()
        .enumerate()
        .map(|(index, (loc, _))| OperationStepResult {
            index,
            op: "create_file".to_owned(),
            target: format!("{}::{}", loc.repo, loc.path),
            status: "committed".to_owned(),
            commit: Some(commit_sha.to_owned()),
            error: None,
        })
        .collect()
}

fn verify_and_persist_receipt(
    ctx: &WritebackExecCtx<'_>,
    commit_sha: &str,
) -> Result<(String, bool), String> {
    let (postconditions, reload_err) = evaluate_post_commit_conditions(ctx);
    let all_verified =
        !postconditions.is_empty() && postconditions.iter().all(|p| p.status == "verified");
    let outcome = if all_verified {
        "verified"
    } else if postconditions.iter().any(|p| p.status == "failed") {
        "failed"
    } else {
        "unverified"
    };
    let mut receipt = RunReceipt {
        schema_version: RUN_RECEIPT_SCHEMA_VERSION.to_owned(),
        procedure_id: ctx.plan.procedure.id.clone(),
        dry_run: false,
        operation_outcome: "committed".to_owned(),
        postcondition_outcome: outcome.to_owned(),
        verified_success: all_verified,
        steps: build_committed_steps(ctx, commit_sha),
        postconditions,
        receipt_sha256: String::new(),
        recorded_unix_ms: None,
        persisted: false,
    };
    receipt.receipt_sha256 = receipt.compute_content_sha256();
    let expected_sha = receipt.receipt_sha256.clone();
    receipt.validate_for_persistence()?;

    let store = RunReceiptStore::for_workspace(ctx.canonical_ws);
    let saved = store.record_receipt(receipt).map_err(|e| {
        format!(
            "outcome_unknown: commit {commit_sha} landed but persisting RunReceipt {expected_sha} failed: {e}"
        )
    })?;
    if let Some(reason) = reload_err {
        return Err(format!(
            "outcome_unknown: commit {commit_sha} landed (receipt {}) but {reason}",
            saved.receipt_sha256
        ));
    }
    if !all_verified {
        return Err(format!(
            "research --apply committed {commit_sha} (receipt {}) but postcondition verification failed",
            saved.receipt_sha256
        ));
    }
    Ok((saved.receipt_sha256, all_verified))
}

fn append_research_episode(path: &Path, done: &FinalizedResearch) -> Result<(), String> {
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let seq = RESEARCH_EPISODE_SEQ.fetch_add(1, Ordering::Relaxed);
    let obs = build_research_episode_observation(
        done,
        format!("research-{ts_ms}-{seq}"),
        "sparc-research".to_owned(),
    );
    let mut line =
        serde_json::to_string(&obs).map_err(|e| format!("serializing EpisodeObservation: {e}"))?;
    line.push('\n');
    append_bytes_nofollow(path, line.as_bytes())
}

fn build_research_json_payload(
    done: &FinalizedResearch,
    plan: &ResearchWritebackPlan,
    out: WritebackExecOutcome,
) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    obj.insert("schema_version".into(), json!(RESEARCH_SCHEMA_VERSION));
    obj.insert("task_id".into(), json!(done.task_id));
    obj.insert("topic".into(), json!(done.topic));
    obj.insert("scope_repo".into(), json!(done.scope_repo));
    obj.insert(
        "snapshot_generation".into(),
        json!(done.snapshot_generation),
    );
    obj.insert(
        "local_recall_digest".into(),
        json!(done.local_recall_digest),
    );
    obj.insert("verdict".into(), json!(done.evaluation.verdict));
    obj.insert("stopped_reason".into(), json!(done.stopped_reason));
    obj.insert("external_ops".into(), json!(done.external_ops));
    obj.insert("refinement_passes".into(), json!(done.refinement_passes));
    obj.insert("dlp_blocked".into(), json!(out.dlp_blocked));
    obj.insert("e_process".into(), json!(done.evaluation.e_process));
    obj.insert("conflicts".into(), json!(done.evaluation.conflicts));
    obj.insert(
        "incomplete_branches".into(),
        json!(done.evaluation.incomplete_branches),
    );
    obj.insert("branch_statuses".into(), json!(done.branch_statuses));
    obj.insert("retree_nodes".into(), json!(done.retree_nodes));
    obj.insert("stage_dir".into(), json!(out.stage_dir));
    obj.insert("staged_files".into(), json!(out.staged_files));
    obj.insert("procedure_path".into(), json!(out.procedure_path));
    obj.insert(
        "skipped_existing_evidence".into(),
        json!(plan.skipped_existing_evidence),
    );
    obj.insert("applied".into(), json!(out.applied));
    if let Some(tag) = out.rollback_tag {
        obj.insert("rollback_tag".into(), json!(tag));
    }
    if let Some(sha) = out.commit_sha {
        obj.insert("commit_sha".into(), json!(sha));
    }
    if let Some(rsha) = out.run_receipt_sha256 {
        obj.insert("run_receipt_sha256".into(), json!(rsha));
    }
    if let Some(ok) = out.postconditions_verified {
        obj.insert("postconditions_verified".into(), json!(ok));
    }
    if let Some(ep) = out.episodes_path {
        obj.insert("episodes_path".into(), json!(ep));
    }
    serde_json::Value::Object(obj)
}

pub(crate) fn emit_research_output(
    as_json: bool,
    done: &FinalizedResearch,
    plan: &ResearchWritebackPlan,
    out: WritebackExecOutcome,
) {
    if as_json {
        let payload = build_research_json_payload(done, plan, out);
        if let Ok(pretty) = serde_json::to_string_pretty(&payload) {
            println!("{pretty}");
        }
        return;
    }
    println!(
        "2brain research ({}) verdict={:?} stopped_reason={} external_ops={} refinement_passes={} conflicts={} applied={}",
        done.task_id,
        done.evaluation.verdict,
        done.stopped_reason,
        done.external_ops,
        done.refinement_passes,
        done.evaluation.conflicts.len(),
        out.applied
    );
    println!("  stage_dir: {}", out.stage_dir);
    println!("  procedure: {}", out.procedure_path);
}
