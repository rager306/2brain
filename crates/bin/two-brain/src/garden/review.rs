//! Subcommand `2brain garden review` (`2brain.garden-review/v1`): inspect held notes and checkpoints.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::json;
use tb_contracts::Locator;
use tb_gardener::{GardenerCheckpoint, GardenerState, RunManifest};

use super::stage_store::load_checkpoint_map;
use super::{load_snapshot_or_exit, validate_repo_filter_or_exit};
use crate::cmd_analytics::reject_empty_repo_flag;

#[derive(Serialize)]
struct ReviewHoldItem {
    path: String,
    recorded_hash: String,
    live_hash: Option<String>,
    stale_hold: bool,
    reasons: Vec<String>,
    manifest: Option<RunManifest>,
}

pub(super) fn run_review(
    workspace: &Path,
    repo: Option<&str>,
    stage_dir: Option<&Path>,
    as_json: bool,
) {
    reject_empty_repo_flag("--repo", repo);
    let canonical_ws = fs::canonicalize(workspace).unwrap_or_else(|e| {
        eprintln!("error resolving workspace '{}': {e}", workspace.display());
        std::process::exit(2);
    });
    let (_, snap) = load_snapshot_or_exit(&canonical_ws);
    validate_repo_filter_or_exit(&snap, repo);
    let target_repo = repo
        .map(str::to_owned)
        .or_else(|| tb_app::ingest::resolve_default_writable_repo(&snap).ok())
        .or_else(|| snap.members.keys().next().cloned())
        .unwrap_or_else(|| "primary".to_owned());

    let stage_root = stage_dir
        .map(PathBuf::from)
        .unwrap_or_else(|| canonical_ws.join(".2brain").join("gardener-stage"));
    let checkpoints =
        load_checkpoint_map(&stage_root.join("checkpoint.jsonl")).unwrap_or_else(|e| {
            eprintln!("error: {e}");
            std::process::exit(1);
        });
    let holds = load_checkpoint_map(&stage_root.join("hold.jsonl")).unwrap_or_else(|e| {
        eprintln!("error: {e}");
        std::process::exit(1);
    });

    let (items, by_reason, stale_holds) = build_hold_items(&holds, &snap, &target_repo);
    if as_json {
        let payload = json!({
            "schema_version": "2brain.garden-review/v1",
            "workspace": canonical_ws.display().to_string(),
            "repo": target_repo,
            "stage_dir": stage_root.display().to_string(),
            "total_checkpoints": checkpoints.len(),
            "total_held": items.len(),
            "stale_holds": stale_holds,
            "by_reason": by_reason,
            "items": items,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).expect("json serialization")
        );
        return;
    }

    println!(
        "2brain garden review repo={} checkpoints={} held={} stale_holds={}",
        target_repo,
        checkpoints.len(),
        items.len(),
        stale_holds
    );
    for item in &items {
        println!(
            "  [{}] stale={} reasons=[{}]",
            item.path,
            item.stale_hold,
            item.reasons.join(", ")
        );
    }
}

fn build_hold_items(
    holds: &BTreeMap<String, GardenerCheckpoint>,
    snap: &tb_app::VaultSnapshot,
    target_repo: &str,
) -> (Vec<ReviewHoldItem>, BTreeMap<String, usize>, usize) {
    let mut items = Vec::with_capacity(holds.len());
    let mut by_reason = BTreeMap::new();
    let mut stale_holds = 0usize;
    for cp in holds.values() {
        let reasons = match &cp.state {
            GardenerState::Hold { reasons } => reasons.clone(),
            other => vec![other.label().to_owned()],
        };
        for r in &reasons {
            *by_reason.entry(r.clone()).or_insert(0) += 1;
        }
        let live_hash = Locator::new(target_repo, &cp.path)
            .ok()
            .and_then(|loc| snap.files.get(&loc))
            .map(|f| f.sha256.to_hex());
        let stale = live_hash.as_deref() != Some(cp.note_hash.as_str());
        if stale {
            stale_holds += 1;
        }
        items.push(ReviewHoldItem {
            path: cp.path.clone(),
            recorded_hash: cp.note_hash.clone(),
            live_hash,
            stale_hold: stale,
            reasons,
            manifest: cp.manifest.clone(),
        });
    }
    (items, by_reason, stale_holds)
}
