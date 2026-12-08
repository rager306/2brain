//! Safe `2brain.procedure/v1` planning, overlay validation, `RunReceipt` execution,
//! and stage-dir `finding.open` draft emission for `2brain garden hygiene` (Wave 44).

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tb_app::overlay::{OverlaySpec, evaluate_overlay};
use tb_app::{
    App, ProcedureSpec, ProcedureStep, VaultSnapshot, WorkspaceStore, build_hygiene_procedure_plan,
};
use tb_cognition::ActualizationQueueReport;
use tb_contracts::Locator;
use tb_syntax::parse_document;

use crate::enrich::write_file_atomic_nofollow;

pub(super) struct HygieneSideEffectsInput<'a> {
    pub(super) workspace: &'a Path,
    pub(super) repo: Option<&'a str>,
    pub(super) emit_procedure: Option<&'a Path>,
    pub(super) emit_findings: bool,
    pub(super) apply: bool,
    pub(super) dry_run: bool,
}

#[derive(Default)]
pub(super) struct HygieneSideEffectsOutcome {
    pub(super) procedure_plan: Option<Value>,
    pub(super) procedure_path: Option<String>,
    pub(super) apply_receipt: Option<Value>,
    pub(super) findings_written: Option<Vec<String>>,
}

pub(super) fn execute_hygiene_side_effects<W: WorkspaceStore + 'static>(
    app: &App<W>,
    snap: &VaultSnapshot,
    queue: &ActualizationQueueReport,
    input: &HygieneSideEffectsInput<'_>,
) -> Result<HygieneSideEffectsOutcome, String> {
    let mut out = HygieneSideEffectsOutcome::default();
    if input.emit_procedure.is_some() || input.apply {
        apply_or_emit_hygiene_procedure(app, snap, queue, (input, &mut out))?;
    }
    if input.emit_findings {
        let canonical_ws = fs::canonicalize(input.workspace).map_err(|e| {
            format!(
                "canonicalize workspace '{}': {e}",
                input.workspace.display()
            )
        })?;
        out.findings_written = Some(emit_quarantined_findings(&canonical_ws, queue)?);
    }
    Ok(out)
}

fn apply_or_emit_hygiene_procedure<W: WorkspaceStore + 'static>(
    app: &App<W>,
    snap: &VaultSnapshot,
    queue: &ActualizationQueueReport,
    (input, out): (&HygieneSideEffectsInput<'_>, &mut HygieneSideEffectsOutcome),
) -> Result<(), String> {
    let target_repo = resolve_hygiene_repo(snap, input.repo)?;
    let plan = build_hygiene_procedure_plan(snap, queue, &target_repo);
    let plan_val = plan
        .procedure
        .as_ref()
        .map(|spec| serde_json::to_value(spec).expect("json serialization"));
    out.procedure_plan = Some(plan_val.unwrap_or(Value::Null));

    if let Some(ref spec) = plan.procedure {
        maybe_write_procedure(input.emit_procedure, spec, out)?;
        let should_apply = input.apply && !input.dry_run;
        if should_apply {
            validate_overlay_clean(snap, &spec.steps, &target_repo)?;
            let receipt = app
                .run_procedure_scoped(spec, &["mutations"], Some(&target_repo))
                .map_err(|e| format!("applying hygiene procedure: {e}"))?;
            out.apply_receipt = Some(serde_json::to_value(receipt).expect("json serialization"));
        }
    }
    Ok(())
}

fn maybe_write_procedure(
    emit_path: Option<&Path>,
    spec: &ProcedureSpec,
    out: &mut HygieneSideEffectsOutcome,
) -> Result<(), String> {
    let Some(out_path) = emit_path else {
        return Ok(());
    };
    let bytes = serde_json::to_vec_pretty(spec).expect("json serialization");
    write_file_atomic_nofollow(out_path, &bytes)?;
    out.procedure_path = Some(out_path.display().to_string());
    Ok(())
}

fn resolve_hygiene_repo(snap: &VaultSnapshot, explicit: Option<&str>) -> Result<String, String> {
    if let Some(r) = explicit {
        let Some(meta) = snap.members.get(r) else {
            return Err(format!("unknown --repo '{r}' in workspace"));
        };
        if meta.role.eq_ignore_ascii_case("dependency") {
            return Err(format!(
                "refusing to garden read-only dependency repo '{r}'"
            ));
        }
        return Ok(r.to_owned());
    }
    tb_app::ingest::resolve_default_writable_repo(snap).map_err(|e| e.to_string())
}

fn validate_overlay_clean(
    snap: &VaultSnapshot,
    steps: &[ProcedureStep],
    target_repo: &str,
) -> Result<(), String> {
    let mut overlay = OverlaySpec::default();
    for step in steps {
        if let ProcedureStep::WriteFile {
            repo,
            path,
            content,
            ..
        } = step
        {
            let loc = Locator::new(repo, path).map_err(|e| format!("invalid step locator: {e}"))?;
            let parsed = parse_document(content.as_bytes())
                .map_err(|e| format!("refusing unsafe hygiene YAML for {repo}::{path}: {e}"))?;
            overlay.replaced.insert(loc, parsed);
        }
    }
    let report = evaluate_overlay(snap, &overlay, Some(target_repo), 25);
    if report.newly_broken_links_total > 0 || report.net_schema_errors_delta > 0 {
        return Err(format!(
            "refusing hygiene --apply: overlay predicted {} newly broken link(s) and net schema error delta {}",
            report.newly_broken_links_total, report.net_schema_errors_delta
        ));
    }
    Ok(())
}

fn emit_quarantined_findings(
    canonical_ws: &Path,
    queue: &ActualizationQueueReport,
) -> Result<Vec<String>, String> {
    let findings_dir = canonical_ws
        .join(".2brain")
        .join("gardener-stage")
        .join("findings");
    let mut paths = Vec::new();
    for item in &queue.items {
        if item.safe_for_auto_apply {
            continue;
        }
        let key = format!("{}::{}", item.locator.repo, item.locator.path);
        let slug = sanitize_slug(&key);
        let hash8 = short_hex8(&key);
        let out_path: PathBuf = findings_dir.join(format!("hygiene-{slug}-{hash8}.md"));
        let reasons_json = serde_json::to_string(&item.reasons).unwrap_or_else(|_| "[]".into());
        let action_str = serde_json::to_value(item.recommended_action)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "review".to_owned());
        let tldr_q =
            serde_json::to_string(&format!("Actualization requires {action_str} for {key}"))
                .unwrap_or_else(|_| "\"Actualization review\"".into());
        let desc_q = serde_json::to_string(&format!(
            "Quarantined actualization item with priority {} and evidence fingerprint {}",
            item.priority, item.evidence_fingerprint
        ))
        .unwrap_or_else(|_| "\"Quarantined actualization item\"".into());
        let loc_q = serde_json::to_string(&key).unwrap_or_else(|_| "\"note\"".into());
        let fp_q =
            serde_json::to_string(&item.evidence_fingerprint).unwrap_or_else(|_| "\"\"".into());
        let doc = format!(
            "---\ntype: finding.open\ntldr: {tldr_q}\ndescription: {desc_q}\nlocator: {loc_q}\naction: {action_str}\nevidence_fingerprint: {fp_q}\npriority: {}\ndurable_kind: {}\n---\nQuarantined actualization finding emitted by `2brain garden hygiene --emit-findings`.\n\n- Target: `{}` (`{}`)\n- Action: `{action_str}`\n- Fingerprint: `{}`\n- Reasons JSON: `{reasons_json}`\n",
            item.priority,
            item.durable_kind,
            item.locator.path,
            item.locator.repo,
            item.evidence_fingerprint,
        );
        write_file_atomic_nofollow(&out_path, doc.as_bytes())?;
        paths.push(out_path.display().to_string());
    }
    Ok(paths)
}

pub(super) fn short_hex8(raw: &str) -> String {
    let digest = Sha256::digest(raw.as_bytes());
    format!(
        "{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    )
}

pub(super) fn sanitize_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(64));
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 64 {
            break;
        }
    }
    let trimmed = out.trim_end_matches('-');
    if trimmed.is_empty() {
        "item".to_owned()
    } else {
        trimmed.to_owned()
    }
}

pub(super) fn insert_hygiene_optional_fields(
    payload: &mut Value,
    outcome: HygieneSideEffectsOutcome,
) {
    let Some(obj) = payload.as_object_mut() else {
        return;
    };
    if let Some(plan) = outcome.procedure_plan {
        obj.insert("procedure_plan".into(), plan);
    }
    if let Some(path) = outcome.procedure_path {
        obj.insert("procedure_path".into(), json!(path));
    }
    if let Some(receipt) = outcome.apply_receipt {
        obj.insert("apply_receipt".into(), receipt);
    }
    if let Some(findings) = outcome.findings_written {
        obj.insert("findings_written".into(), json!(findings));
    }
}
