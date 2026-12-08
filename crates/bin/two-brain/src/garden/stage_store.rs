//! Fail-closed, non-destructive JSONL persistence for `checkpoint.jsonl` and `hold.jsonl`.

use std::collections::BTreeMap;
use std::path::Path;

use tb_gardener::{GardenerCheckpoint, GardenerState};

use crate::cmd_daemon::read_regular_file_to_string_nofollow_optional;
use crate::enrich::write_file_atomic_nofollow;

const MAX_STAGE_JSONL_BYTES: u64 = 64 * 1024 * 1024;

/// Parse a JSONL checkpoint/hold log strictly (fail-closed on malformed JSONL per Rule #13).
pub(super) fn load_checkpoint_map(
    path: &Path,
) -> Result<BTreeMap<String, GardenerCheckpoint>, String> {
    let Some(raw) = read_regular_file_to_string_nofollow_optional(
        path,
        MAX_STAGE_JSONL_BYTES,
        "gardener stage log",
    )?
    else {
        return Ok(BTreeMap::new());
    };
    let mut map = BTreeMap::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cp = GardenerCheckpoint::from_json(trimmed).map_err(|err| {
            format!(
                "malformed checkpoint line {} in '{}': {err}",
                idx + 1,
                path.display()
            )
        })?;
        map.insert(cp.path.clone(), cp);
    }
    Ok(map)
}

/// Whether `--resume` may skip re-processing this note based on its latest checkpoint.
pub(super) fn can_skip_on_resume(
    existing: Option<&GardenerCheckpoint>,
    live_hash: &str,
    retry_held: bool,
) -> bool {
    let Some(cp) = existing else {
        return false;
    };
    if cp.note_hash != live_hash {
        return false;
    }
    match cp.state {
        GardenerState::ReadyForApply { .. }
        | GardenerState::Skipped
        | GardenerState::HardBlocked => true,
        GardenerState::Hold { .. } => !retry_held,
        _ => false,
    }
}

/// Merge newly processed checkpoints and holds into existing stage logs without clobbering
/// untouched paths from prior `--limit` runs.
pub(super) fn merge_and_write_stage_logs(
    stage_root: &Path,
    new_checkpoints: &[GardenerCheckpoint],
    new_holds: &[GardenerCheckpoint],
) -> Result<(usize, usize), String> {
    let cp_path = stage_root.join("checkpoint.jsonl");
    let hold_path = stage_root.join("hold.jsonl");

    let mut checkpoints = load_checkpoint_map(&cp_path)?;
    let mut holds = load_checkpoint_map(&hold_path)?;

    for cp in new_checkpoints {
        if !matches!(cp.state, GardenerState::Hold { .. }) {
            holds.remove(&cp.path);
        }
        checkpoints.insert(cp.path.clone(), cp.clone());
    }
    for cp in new_holds {
        holds.insert(cp.path.clone(), cp.clone());
        checkpoints.insert(cp.path.clone(), cp.clone());
    }

    let cp_out = serialize_checkpoint_map(&checkpoints)?;
    let hold_out = serialize_checkpoint_map(&holds)?;
    write_file_atomic_nofollow(&cp_path, cp_out.as_bytes())?;
    write_file_atomic_nofollow(&hold_path, hold_out.as_bytes())?;
    Ok((checkpoints.len(), holds.len()))
}

fn serialize_checkpoint_map(map: &BTreeMap<String, GardenerCheckpoint>) -> Result<String, String> {
    let mut out = String::new();
    for cp in map.values() {
        let line = cp
            .to_json()
            .map_err(|err| format!("serialize checkpoint '{}': {err}", cp.path))?;
        out.push_str(&line);
        out.push('\n');
    }
    Ok(out)
}
