//! Wave 44 task-series glue for `2brain garden intake` & `resume`:
//! actualization+discourse candidate prioritization (`--prioritize`), stage-dir
//! `finding.open` draft emission (`--emit-findings`), `EpisodeObservation` JSONL logging
//! (`--emit-episodes`), and durable `D10 RunReceipt` persistence on `--apply`.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use tb_app::{
    ActualizationOptions, App, IndexedFile, OperationStepResult, PostconditionResult,
    RUN_RECEIPT_SCHEMA_VERSION, RunReceipt, RunReceiptStorePort, VaultSnapshot, WorkspaceStore,
};
use tb_cognition::{EpisodeObservation, ExperienceArm, analyze_topology};
use tb_contracts::Locator;
use tb_gardener::ExecutionMode;
use tb_journal::RunReceiptStore;

use super::dlp_hygiene::build_scoped_graph;
use super::hygiene_apply::{sanitize_slug, short_hex8};
use super::intake::IntakeItemReport;
use super::rehearsal::PlannedPromotion;
use crate::enrich::{append_bytes_nofollow, write_file_atomic_nofollow};

static EPISODE_RUN_SEQ: AtomicU64 = AtomicU64::new(1);

pub(super) struct PrioritizeCtx<'a> {
    pub(super) snap: &'a VaultSnapshot,
    pub(super) target_repo: &'a str,
    pub(super) limit: Option<usize>,
}

pub(super) fn prioritize_candidates<'a, W: WorkspaceStore>(
    app: &App<W>,
    ctx: &PrioritizeCtx<'a>,
    candidates: Vec<(Locator, &'a IndexedFile)>,
) -> Vec<(Locator, &'a IndexedFile)> {
    let mut scores: BTreeMap<Locator, u32> = BTreeMap::new();
    if let Ok((queue, _)) = app.actualization_queue(ActualizationOptions {
        repo_filter: Some(ctx.target_repo),
        as_of: None,
        from_ref: None,
        limit: 200,
        max_cascade_hops: 2,
    }) {
        for item in queue.items {
            let cur = scores.entry(item.locator).or_insert(0);
            *cur = (*cur).max(item.priority);
        }
    }

    let scoped_graph = build_scoped_graph(ctx.snap, Some(ctx.target_repo));
    let topology = analyze_topology(&scoped_graph, 5, 10);
    for rec in &topology.discourse.recommendations {
        for loc in &rec.targets {
            let cur = scores.entry(loc.clone()).or_insert(0);
            *cur = cur.saturating_add(20);
        }
    }

    let mut ranked: Vec<(u32, Locator, &'a IndexedFile)> = candidates
        .into_iter()
        .map(|(loc, file)| (scores.get(&loc).copied().unwrap_or(0), loc, file))
        .collect();
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let mut out: Vec<(Locator, &'a IndexedFile)> = ranked
        .into_iter()
        .map(|(_, loc, file)| (loc, file))
        .collect();
    if let Some(lim) = ctx.limit {
        out.truncate(lim);
    }
    out
}

pub(super) fn emit_intake_findings(
    stage_root: &Path,
    target_repo: &str,
    items: &[IntakeItemReport],
) -> Result<Vec<String>, String> {
    let findings_dir = stage_root.join("findings");
    let mut paths = Vec::new();
    for item in items {
        if item.phase != "hold" && item.phase != "hard_blocked" {
            continue;
        }
        let key = format!("{target_repo}::{}", item.src_path);
        let slug = sanitize_slug(&key);
        let hash8 = short_hex8(&key);
        let out_path = findings_dir.join(format!("intake-{slug}-{hash8}.md"));
        let reasons_joined = if item.reasons.is_empty() {
            item.phase.clone()
        } else {
            item.reasons.join(", ")
        };
        let route_label = serde_json::to_value(item.route)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "unknown".to_owned());
        let tldr_q = serde_json::to_string(&format!("Gardener {} on {key}", item.phase))
            .unwrap_or_else(|_| "\"Gardener intake finding\"".into());
        let desc_q = serde_json::to_string(&format!(
            "Intake routed note to {} under {:?} ({reasons_joined})",
            item.phase, item.route
        ))
        .unwrap_or_else(|_| "\"Intake finding\"".into());
        let loc_q = serde_json::to_string(&key).unwrap_or_else(|_| "\"note\"".into());
        let doc = format!(
            "---\ntype: finding.open\ntldr: {tldr_q}\ndescription: {desc_q}\nlocator: {loc_q}\nphase: {}\nroute: {route_label}\n---\nIntake finding emitted by `2brain garden intake --emit-findings` (metadata only; no raw secrets included).\n\n- Source: `{}` (`{target_repo}`)\n- Phase: `{}`\n- DLP route: `{route_label}`\n- Reasons: `{reasons_joined}`\n",
            item.phase, item.src_path, item.phase,
        );
        write_file_atomic_nofollow(&out_path, doc.as_bytes())?;
        paths.push(out_path.display().to_string());
    }
    Ok(paths)
}

pub(super) fn append_intake_episodes(
    path: &Path,
    target_repo: &str,
    mode: ExecutionMode,
    items: &[IntakeItemReport],
) -> Result<(), String> {
    if items.is_empty() {
        return Ok(());
    }
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let run_seq = EPISODE_RUN_SEQ.fetch_add(1, Ordering::Relaxed);
    let family = format!("garden-intake:{}", mode.as_label());
    let mut buf = String::new();
    for (idx, item) in items.iter().enumerate() {
        if item.phase == "resumed_skip" {
            continue;
        }
        let obs = EpisodeObservation {
            episode_id: format!("intake-{ts_ms}-{run_seq}-{idx}"),
            task_id: format!("{target_repo}::{}", item.src_path),
            family: family.clone(),
            arm: ExperienceArm::CandidateLesson,
            fulfilled: item.phase == "ready_for_apply",
            critical_violation: item.phase == "hard_blocked",
            tokens_used: item.usage_tokens,
        };
        let line = serde_json::to_string(&obs).expect("json serialization");
        buf.push_str(&line);
        buf.push('\n');
    }
    if buf.is_empty() {
        return Ok(());
    }
    append_bytes_nofollow(path, buf.as_bytes())
}

pub(super) fn persist_intake_run_receipt(
    canonical_ws: &Path,
    target_repo: &str,
    commit_sha: &str,
    promotions: &[PlannedPromotion],
) -> Result<String, String> {
    let steps: Vec<OperationStepResult> = promotions
        .iter()
        .enumerate()
        .map(|(index, p)| OperationStepResult {
            index,
            op: "promote".to_owned(),
            target: format!("{target_repo}::{}", p.dst_loc.path),
            status: "committed".to_owned(),
            commit: Some(commit_sha.to_owned()),
            error: None,
        })
        .collect();
    let postconditions = vec![PostconditionResult {
        index: 0,
        kind: "worktree_doctor_strict".to_owned(),
        target: format!("{target_repo}::commit:{commit_sha}"),
        status: "passed".to_owned(),
        detail: format!(
            "Rehearsed {} promotion(s) in isolated git worktree under doctor --strict",
            promotions.len()
        ),
    }];
    let mut receipt = RunReceipt {
        schema_version: RUN_RECEIPT_SCHEMA_VERSION.to_owned(),
        procedure_id: "garden-intake".to_owned(),
        dry_run: false,
        operation_outcome: "committed".to_owned(),
        postcondition_outcome: "verified".to_owned(),
        verified_success: true,
        steps,
        postconditions,
        receipt_sha256: String::new(),
        recorded_unix_ms: None,
        persisted: false,
    };
    receipt.receipt_sha256 = receipt.compute_content_sha256();
    receipt.validate_for_persistence()?;

    let store = RunReceiptStore::for_workspace(canonical_ws);
    let saved = store
        .record_receipt(receipt)
        .map_err(|e| format!("persisting garden intake RunReceipt: {e}"))?;
    Ok(saved.receipt_sha256)
}
