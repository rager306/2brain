//! Workflow, durable journal, and G5 experiment CLI handlers (`outcomes`, `task`,
//! `procedure`, `experiment` including `context-eval`, `replay-ranker`, and `hybrid-eval`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use tb_app::{
    App, MAX_STORED_RUN_RECEIPTS, ProcedureSpec, RunReceiptHistory, RunReceiptStorePort,
    TaskStorePort,
};
use tb_contracts::{
    TASK_PACKET_SCHEMA_VERSION, TaskBudget, TaskObligation, TaskPacket, TaskStatus,
};
use tb_journal::{FileOutcomeStore, FileTaskStore, RunReceiptStore};

#[cfg(feature = "hybrid-rerank")]
use crate::cmd_daemon::load_hybrid_model_file;
use crate::cmd_daemon::{
    MAX_CLI_JSON_BYTES, read_regular_file_to_string_nofollow, validate_hybrid_eval_args,
};
#[cfg(not(feature = "hybrid-rerank"))]
use crate::cmd_daemon::{MAX_HYBRID_MODEL_FILE_BYTES, validate_hybrid_model_file_with_cap};
use crate::{ExperimentCommand, OutcomesCommand, ProcedureCommand, TaskCommand, ipc_cli};

fn run_outcomes_status(workspace: &std::path::Path, json: bool) {
    let root = tb_journal::outcome_registry_root(workspace);
    let reg = tb_journal::open_registry(&root);
    let enabled = reg.is_enabled();
    let (records, bytes, quota) = if enabled {
        let usage = reg.usage().unwrap_or_else(|err| {
            eprintln!("error reading outcome usage: {err}");
            std::process::exit(1);
        });
        let q = reg.effective_quota().unwrap_or_else(|err| {
            eprintln!("error reading outcome quota: {err}");
            std::process::exit(1);
        });
        (usage.0, usage.1, q)
    } else {
        (0, 0, tb_journal::Quota::default())
    };
    let record_quota_pct = tb_journal::quota_pct(
        u64::try_from(records).unwrap_or(u64::MAX),
        u64::try_from(quota.max_records).unwrap_or(u64::MAX),
    );
    let byte_quota_pct = tb_journal::quota_pct(bytes, quota.max_bytes);
    if json {
        let payload = serde_json::json!({
            "root": root.display().to_string(),
            "enabled": enabled,
            "live_records": records,
            "total_bytes": bytes,
            "max_records": quota.max_records,
            "max_bytes": quota.max_bytes,
            "record_quota_pct": record_quota_pct,
            "byte_quota_pct": byte_quota_pct,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).expect("json serialization")
        );
    } else {
        println!(
            "outcomes status ({}): enabled={enabled} live_records={records}/{} ({record_quota_pct:.2}%) total_bytes={bytes}/{} ({byte_quota_pct:.2}%)",
            root.display(),
            quota.max_records,
            quota.max_bytes,
        );
    }
}

pub(crate) fn run_outcomes_command(command: OutcomesCommand) {
    match command {
        OutcomesCommand::Enable { workspace } => {
            let root = tb_journal::outcome_registry_root(&workspace);
            if let Err(err) = tb_journal::enable(&root) {
                eprintln!("error enabling outcome registry: {err}");
                std::process::exit(1);
            }
            println!("enabled outcome registry at {}", root.display());
        }
        OutcomesCommand::Quota {
            max_records,
            max_bytes,
            workspace,
        } => {
            let root = tb_journal::outcome_registry_root(&workspace);
            if let Err(err) = tb_journal::configure_quota(&root, max_records, max_bytes) {
                eprintln!("error configuring outcome quota: {err}");
                std::process::exit(1);
            }
            println!(
                "configured outcome quota at {} (max_records={max_records}, max_bytes={max_bytes})",
                root.display()
            );
        }
        OutcomesCommand::Status { workspace, json } => run_outcomes_status(&workspace, json),
        OutcomesCommand::Recover { workspace } => {
            match tb_journal::recover_outcome_registry(&workspace) {
                Ok(rec) => println!(
                    "recovered outcome registry: rejected={} unresolved={} corrupt={}",
                    rec.rejected, rec.unresolved, rec.corrupt
                ),
                Err(err) => {
                    eprintln!("error recovering outcome registry: {err}");
                    std::process::exit(1);
                }
            }
        }
        OutcomesCommand::Compact {
            workspace,
            max_age_secs,
        } => {
            let root = tb_journal::outcome_registry_root(&workspace);
            let reg = tb_journal::open_registry(&root);
            if !reg.is_enabled() {
                println!("outcome registry is not enabled at {}", root.display());
                return;
            }
            match reg.compact(Duration::from_secs(max_age_secs)) {
                Ok(n) => println!("compacted {n} terminal journal(s) at {}", root.display()),
                Err(err) => {
                    eprintln!("error compacting outcome registry: {err}");
                    std::process::exit(1);
                }
            }
        }
        OutcomesCommand::Prune {
            workspace,
            max_bytes,
        } => {
            let root = tb_journal::outcome_registry_root(&workspace);
            let reg = tb_journal::open_registry(&root);
            if !reg.is_enabled() {
                println!("outcome registry is not enabled at {}", root.display());
                return;
            }
            match reg.prune_tombstones_to(max_bytes) {
                Ok((removed, freed)) => println!(
                    "pruned {removed} tombstone(s), freed {freed} byte(s) at {}",
                    root.display()
                ),
                Err(err) => {
                    eprintln!("error pruning outcome tombstones: {err}");
                    std::process::exit(1);
                }
            }
        }
    }
}

pub(crate) fn run_task_command(command: TaskCommand) {
    match command {
        TaskCommand::Create {
            workspace,
            id,
            title,
            scope_repos,
            obligations,
            max_actions,
            max_tokens,
            by,
            json,
        } => {
            let store = FileTaskStore::for_workspace(&workspace);
            let mut parsed_obs = Vec::with_capacity(obligations.len());
            for raw in &obligations {
                let Some((k, v)) = raw.split_once('=') else {
                    eprintln!("error: invalid --obligation '{raw}' (expected key=value)");
                    std::process::exit(2);
                };
                parsed_obs.push(TaskObligation {
                    key: k.trim().to_owned(),
                    value: v.trim().to_owned(),
                    critical: true,
                });
            }
            let pkt = TaskPacket {
                schema_version: TASK_PACKET_SCHEMA_VERSION.to_owned(),
                task_id: id,
                revision: 0,
                title,
                status: TaskStatus::Open,
                criterion_revision: "2brain.criterion/v1".to_owned(),
                scope_repos,
                obligations: parsed_obs,
                budget: TaskBudget {
                    max_actions,
                    spent_actions: 0,
                    max_tokens,
                    spent_tokens: 0,
                },
                completed_steps: Vec::new(),
                unchecked_steps: Vec::new(),
                rejected_routes: Vec::new(),
                pending_operations: Vec::new(),
                evidence_digests: std::collections::BTreeMap::new(),
                updated_by: by,
                updated_unix: 0,
            };
            match store.create_task(pkt) {
                Ok(saved) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&saved).expect("json serialization")
                        );
                    } else {
                        println!(
                            "created task '{}' rev={} status={:?} obligations={}",
                            saved.task_id,
                            saved.revision,
                            saved.status,
                            saved.obligations.len()
                        );
                    }
                }
                Err(err) => {
                    eprintln!("error creating task: {err}");
                    std::process::exit(1);
                }
            }
        }
        TaskCommand::Show {
            workspace,
            id,
            json,
        } => {
            let store = FileTaskStore::for_workspace(&workspace);
            match store.load_task(&id) {
                Ok(pkt) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&pkt).expect("json serialization")
                        );
                    } else {
                        println!(
                            "task '{}' rev={} status={:?} by={} spent={}/{} actions, {}/{} tokens",
                            pkt.task_id,
                            pkt.revision,
                            pkt.status,
                            pkt.updated_by,
                            pkt.budget.spent_actions,
                            pkt.budget.max_actions,
                            pkt.budget.spent_tokens,
                            pkt.budget.max_tokens
                        );
                    }
                }
                Err(err) => {
                    eprintln!("error loading task '{id}': {err}");
                    std::process::exit(1);
                }
            }
        }
        TaskCommand::List { workspace, json } => {
            let store = FileTaskStore::for_workspace(&workspace);
            match store.list_tasks() {
                Ok(tasks) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&tasks).expect("json serialization")
                        );
                    } else if tasks.is_empty() {
                        println!("no task packets in {}", workspace.display());
                    } else {
                        for pkt in tasks {
                            println!(
                                "{}  rev={}  status={:?}  by={}  title={}",
                                pkt.task_id, pkt.revision, pkt.status, pkt.updated_by, pkt.title
                            );
                        }
                    }
                }
                Err(err) => {
                    eprintln!("error listing tasks: {err}");
                    std::process::exit(1);
                }
            }
        }
        TaskCommand::Checkpoint {
            workspace,
            expected_revision,
            packet_file,
            allow_drop_critical,
            json,
        } => {
            let raw = match read_regular_file_to_string_nofollow(
                &packet_file,
                MAX_CLI_JSON_BYTES,
                "task packet",
            ) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("error: {err}");
                    std::process::exit(2);
                }
            };
            let pkt: TaskPacket = match serde_json::from_str(&raw) {
                Ok(p) => p,
                Err(err) => {
                    eprintln!("error parsing task packet JSON: {err}");
                    std::process::exit(2);
                }
            };
            let task_id = pkt.task_id.clone();
            let store = FileTaskStore::for_workspace(&workspace);
            match store.checkpoint_task(&task_id, expected_revision, pkt, allow_drop_critical, None)
            {
                Ok(saved) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&saved).expect("json serialization")
                        );
                    } else {
                        println!(
                            "checkpointed task '{}' rev={} status={:?}",
                            saved.task_id, saved.revision, saved.status
                        );
                    }
                }
                Err(err) => {
                    eprintln!("error checkpointing task '{task_id}': {err}");
                    std::process::exit(1);
                }
            }
        }
        TaskCommand::NextStep {
            workspace,
            id,
            candidates_file,
            source_generation,
            policy_digest,
            cancelled,
            json,
        } => {
            let store = FileTaskStore::for_workspace(&workspace);
            let pkt = match store.load_task(&id) {
                Ok(p) => p,
                Err(err) => {
                    eprintln!("error loading task '{id}': {err}");
                    std::process::exit(1);
                }
            };
            const MAX_CANDIDATES_BYTES: u64 = 4 * 1024 * 1024;
            let raw_cands = match read_regular_file_to_string_nofollow(
                &candidates_file,
                MAX_CANDIDATES_BYTES,
                "candidates file",
            ) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("error: {err}");
                    std::process::exit(2);
                }
            };
            let candidates: Vec<tb_cognition::CandidateRoute> =
                match serde_json::from_str(&raw_cands) {
                    Ok(c) => c,
                    Err(err) => {
                        eprintln!("error parsing candidates JSON: {err}");
                        std::process::exit(2);
                    }
                };
            let (_, snap) = match std::fs::canonicalize(&workspace)
                .map_err(|e| e.to_string())
                .and_then(|canonical| {
                    tb_fs_git::load_snapshot(&canonical).map_err(|e| e.to_string())
                }) {
                Ok(pair) => pair,
                Err(err) => {
                    eprintln!("error loading workspace snapshot: {err}");
                    std::process::exit(1);
                }
            };
            let payload = match tb_app::evaluate_task_next_step(
                &snap,
                &pkt,
                &candidates,
                tb_app::TaskNextStepOptions {
                    source_generation,
                    policy_digest: &policy_digest,
                    cancelled,
                },
            ) {
                Ok(p) => p,
                Err(err) => {
                    eprintln!("error: {err}");
                    std::process::exit(2);
                }
            };
            let resolved_gen = payload["source_generation"].as_u64().unwrap_or(0);
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).expect("json serialization")
                );
            } else {
                println!(
                    "task '{}' gen={:#x} decision={}",
                    pkt.task_id,
                    resolved_gen,
                    payload["decision"].as_str().unwrap_or("unknown")
                );
            }
        }
    }
}

pub(crate) fn run_procedure_command(command: ProcedureCommand) {
    match command {
        ProcedureCommand::Run {
            workspace,
            spec: spec_path,
            dry_run,
            grants,
            json,
        } => {
            let raw = match read_regular_file_to_string_nofollow(
                &spec_path,
                MAX_CLI_JSON_BYTES,
                "procedure spec",
            ) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("error: {err}");
                    std::process::exit(2);
                }
            };
            let mut spec: ProcedureSpec = match serde_json::from_str(&raw) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("error parsing procedure spec JSON: {err}");
                    std::process::exit(2);
                }
            };
            if dry_run {
                spec.dry_run = true;
            }
            let canonical = match std::fs::canonicalize(&workspace) {
                Ok(c) => c,
                Err(err) => {
                    eprintln!("error resolving workspace '{}': {err}", workspace.display());
                    std::process::exit(1);
                }
            };
            if let Err(err) = tb_journal::recover_outcome_registry(&canonical) {
                eprintln!("error recovering outcome registry: {err}");
                std::process::exit(1);
            }
            let (store, snapshot) = match tb_fs_git::load_snapshot(&canonical) {
                Ok(pair) => pair,
                Err(err) => {
                    eprintln!("error loading workspace '{}': {err}", canonical.display());
                    std::process::exit(1);
                }
            };
            let outcomes = Arc::new(FileOutcomeStore::for_workspace(&canonical));
            let run_receipt_store: Arc<dyn RunReceiptStorePort> =
                Arc::new(RunReceiptStore::for_workspace(&canonical));
            let app = App::with_outcomes(store, snapshot, outcomes)
                .with_run_receipt_store(run_receipt_store);
            let grant_refs: Vec<&str> = grants.iter().map(String::as_str).collect();
            match app.run_procedure(&spec, &grant_refs) {
                Ok(receipt) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&receipt).expect("json serialization")
                        );
                    } else {
                        println!(
                            "procedure '{}' dry_run={} operation={} postconditions={} verified_success={} persisted={} receipt={}",
                            receipt.procedure_id,
                            receipt.dry_run,
                            receipt.operation_outcome,
                            receipt.postcondition_outcome,
                            receipt.verified_success,
                            receipt.persisted,
                            &receipt.receipt_sha256[..16]
                        );
                    }
                    if !receipt.dry_run && !receipt.verified_success {
                        std::process::exit(1);
                    }
                }
                Err(err) => {
                    eprintln!("procedure error: {err}");
                    std::process::exit(1);
                }
            }
        }
        ProcedureCommand::History {
            workspace,
            limit,
            in_process,
            json,
        } => {
            if limit == 0 || limit > MAX_STORED_RUN_RECEIPTS {
                eprintln!(
                    "error: invalid --limit ({limit}): expected 1..={MAX_STORED_RUN_RECEIPTS}"
                );
                std::process::exit(2);
            }
            let mut ipc_args = serde_json::Map::new();
            ipc_args.insert("limit".to_owned(), serde_json::json!(limit));
            let history: RunReceiptHistory = match ipc_cli::call_read_over_ipc(
                &workspace,
                in_process,
                "procedure_history",
                &ipc_args,
            ) {
                ipc_cli::IpcReadOutcome::ClientError(err) => {
                    eprintln!("error: {err}");
                    std::process::exit(2);
                }
                ipc_cli::IpcReadOutcome::Ok(val) => {
                    let Some(inner) = val.get("procedure_history") else {
                        eprintln!("error: malformed IPC response for procedure_history");
                        std::process::exit(1);
                    };
                    match serde_json::from_value(inner.clone()) {
                        Ok(h) => h,
                        Err(err) => {
                            eprintln!("error decoding procedure_history IPC payload: {err}");
                            std::process::exit(1);
                        }
                    }
                }
                ipc_cli::IpcReadOutcome::Fallback => {
                    let canonical = match std::fs::canonicalize(&workspace) {
                        Ok(c) => c,
                        Err(err) => {
                            eprintln!("error resolving workspace '{}': {err}", workspace.display());
                            std::process::exit(1);
                        }
                    };
                    let store = RunReceiptStore::for_workspace(&canonical);
                    match store.list_receipts(limit) {
                        Ok(h) => h,
                        Err(err @ tb_app::AppError::InvalidArguments(_)) => {
                            eprintln!("error: {err}");
                            std::process::exit(2);
                        }
                        Err(err) => {
                            eprintln!("procedure history error: {err}");
                            std::process::exit(1);
                        }
                    }
                }
            };
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&history).expect("json serialization")
                );
            } else if history.receipts.is_empty() {
                println!("no persisted run receipts (total=0)");
            } else {
                println!(
                    "run receipts: showing {} of {} (truncated={})",
                    history.receipts.len(),
                    history.total,
                    history.truncated
                );
                for r in &history.receipts {
                    println!(
                        "  {} {} op={} post={} verified={} sha={}",
                        r.recorded_unix_ms.unwrap_or(0),
                        r.procedure_id,
                        r.operation_outcome,
                        r.postcondition_outcome,
                        r.verified_success,
                        &r.receipt_sha256[..16.min(r.receipt_sha256.len())]
                    );
                }
            }
        }
    }
}

pub(crate) fn run_experiment_command(command: ExperimentCommand) {
    match command {
        ExperimentCommand::EvaluateLesson {
            input,
            baseline_grants,
            allowed_scopes,
            json,
        } => {
            #[derive(serde::Deserialize)]
            struct LessonEvalInput {
                lesson: tb_cognition::LessonCandidate,
                observations: Vec<tb_cognition::EpisodeObservation>,
                #[serde(default)]
                policy: tb_cognition::PromotionPolicy,
            }
            let raw = match read_regular_file_to_string_nofollow(
                &input,
                MAX_CLI_JSON_BYTES,
                "lesson evaluation input",
            ) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("error: {err}");
                    std::process::exit(2);
                }
            };
            let mut parsed: LessonEvalInput = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("error parsing lesson evaluation JSON: {err}");
                    std::process::exit(2);
                }
            };
            if !baseline_grants.is_empty() {
                parsed.policy.baseline_grants = baseline_grants;
            }
            if !allowed_scopes.is_empty() {
                parsed.policy.allowed_scopes = allowed_scopes;
            }
            let report = tb_cognition::evaluate_experience_promotion(
                &parsed.lesson,
                &parsed.observations,
                &parsed.policy,
            );
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).expect("json serialization")
                );
            } else {
                println!(
                    "experience '{}' verdict={:?} holdout_tasks={} families={} excluded_training={}",
                    report.lesson_id,
                    report.verdict,
                    report.paired_holdout_tasks,
                    report.holdout_families.len(),
                    report.excluded_training_observations
                );
            }
        }
        ExperimentCommand::EvaluateArm { input, json } => {
            #[derive(serde::Deserialize)]
            struct ArmEvalInput {
                policy: tb_cognition::ExperimentPolicy,
                outcomes: Vec<tb_cognition::PairedTaskOutcome>,
                #[serde(default)]
                null_z_score: Option<f64>,
            }
            let raw = match read_regular_file_to_string_nofollow(
                &input,
                MAX_CLI_JSON_BYTES,
                "experiment evaluation input",
            ) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("error: {err}");
                    std::process::exit(2);
                }
            };
            let parsed: ArmEvalInput = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("error parsing experiment evaluation JSON: {err}");
                    std::process::exit(2);
                }
            };
            let report = tb_cognition::evaluate_paired_experiment(
                &parsed.policy,
                &parsed.outcomes,
                parsed.null_z_score,
            );
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).expect("json serialization")
                );
            } else {
                println!(
                    "experiment '{}' arm='{}' verdict={:?} tasks={} families={}",
                    report.experiment_id,
                    report.arm_name,
                    report.verdict,
                    report.task_count,
                    report.families.len()
                );
            }
        }
        ExperimentCommand::Ppr {
            workspace,
            seeds,
            damping,
            max_iter,
            no_origin_dedup,
            limit,
            json,
        } => {
            let (_, snap) = match tb_fs_git::load_snapshot(&workspace) {
                Ok(pair) => pair,
                Err(err) => {
                    eprintln!("error loading workspace '{}': {err}", workspace.display());
                    std::process::exit(1);
                }
            };
            let default_repo = snap
                .members
                .keys()
                .next()
                .cloned()
                .unwrap_or_else(|| "vault".to_owned());
            let mut seed_locs = Vec::with_capacity(seeds.len());
            for raw in &seeds {
                let (repo, path) = match raw.split_once("::") {
                    Some((r, p)) => (r, p),
                    None => (default_repo.as_str(), raw.as_str()),
                };
                match tb_contracts::Locator::new(repo, path) {
                    Ok(loc) => seed_locs.push(loc),
                    Err(err) => {
                        eprintln!("invalid seed locator '{raw}': {err}");
                        std::process::exit(2);
                    }
                }
            }
            let mut origins = std::collections::BTreeMap::new();
            for (loc, file) in &snap.files {
                let origin_id = if let Some(fm) = file.doc.frontmatter.as_ref()
                    && let Some(origin_val) = fm.get("origin").or_else(|| fm.get("source"))
                    && let tb_syntax::FrontmatterValue::String(s) = origin_val
                    && !s.trim().is_empty()
                {
                    format!("meta:{}", s.trim().to_ascii_lowercase())
                } else {
                    // Content-identity fallback: identical copies without explicit origin metadata
                    // collapse onto one normalized content SHA-256 origin so they cannot amplify rank.
                    let norm_body: String =
                        file.body().split_whitespace().collect::<Vec<_>>().join(" ");
                    let digest =
                        tb_contracts::RevisionDigest::of_bytes(norm_body.as_bytes()).to_hex();
                    format!("content_sha256:{digest}")
                };
                origins.insert(loc.clone(), origin_id);
            }
            let cfg = tb_cognition::PprConfig {
                damping,
                tolerance: 1e-6,
                max_iterations: max_iter,
                deduplicate_origins: !no_origin_dedup,
                top_k: limit.clamp(1, 200),
            };
            let report =
                tb_cognition::run_bounded_ppr_solver(&snap.graph, &seed_locs, &origins, &cfg);
            if matches!(
                report.stop_reason,
                tb_cognition::SolverStopReason::UnresolvedSeeds { .. }
                    | tb_cognition::SolverStopReason::InvalidConfig { .. }
            ) {
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&report).expect("json serialization")
                    );
                } else {
                    eprintln!("ppr error: {:?}", report.stop_reason);
                }
                std::process::exit(2);
            }
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).expect("json serialization")
                );
            } else {
                println!(
                    "ppr (diagnostic_only={}) stop={:?} iters={} unique_origins={} top={}",
                    report.diagnostic_only,
                    report.stop_reason,
                    report.iterations_run,
                    report.unique_seed_origins,
                    report.ranked.len()
                );
                for row in &report.ranked {
                    println!(
                        "  {:.6}  {}/{}  [origin={}]",
                        row.score, row.locator.repo, row.locator.path, row.origin_id
                    );
                }
            }
        }
        ExperimentCommand::HybridEval {
            workspace,
            suite,
            model_vectors,
            alpha,
            auto_alpha,
            repo,
            pool,
            top_k,
            min_should_match,
            no_negation_guard,
            max_ram_mib,
            semantic_recall,
            recall_top_k,
            recall_min_cos,
            rrf_k,
            json,
        } => run_hybrid_eval(
            &workspace,
            &suite,
            model_vectors.as_deref(),
            alpha,
            auto_alpha,
            repo.as_deref(),
            pool,
            top_k,
            min_should_match,
            !no_negation_guard,
            max_ram_mib,
            semantic_recall,
            recall_top_k,
            recall_min_cos,
            rrf_k,
            json,
        ),
        ExperimentCommand::ContextEval {
            workspace,
            suite,
            max_notes,
            max_chars_per_note,
            max_tokens,
            baseline_strategy,
            candidate_strategy,
            skip_null_z,
            json,
        } => run_context_eval(
            &workspace,
            &suite,
            max_notes,
            max_chars_per_note,
            max_tokens,
            &baseline_strategy,
            &candidate_strategy,
            skip_null_z,
            json,
        ),
        ExperimentCommand::ReplayRanker {
            workspace,
            tasks,
            candidate_weights,
            candidate_freshness,
            candidate_synonyms,
            candidate_synonym_weight,
            candidate_stemming,
            repo,
            as_of,
            k,
            min_should_match,
            ratio12_threshold,
            json,
        } => run_replay_ranker(ReplayRankerArgs {
            workspace: &workspace,
            tasks_path: &tasks,
            candidate_weights_path: candidate_weights.as_deref(),
            candidate_freshness_path: candidate_freshness.as_deref(),
            candidate_synonyms_path: candidate_synonyms.as_deref(),
            candidate_synonym_weight,
            candidate_stemming,
            repo: repo.as_deref(),
            as_of: as_of.as_deref(),
            k,
            min_should_match,
            ratio12_threshold,
            as_json: json,
        }),
        ExperimentCommand::EvalSleep(args) => crate::cmd_experiment_sleep::run_eval_sleep(args),
        ExperimentCommand::Bandit(args) => crate::cmd_experiment_sleep::run_bandit(args),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "dispatches flat clap CLI arguments for 2brain experiment context-eval"
)]
fn run_context_eval(
    workspace: &std::path::Path,
    suite: &std::path::Path,
    max_notes: usize,
    max_chars_per_note: usize,
    max_tokens: Option<usize>,
    baseline_strategy_raw: &str,
    candidate_strategy_raw: &str,
    skip_null_z: bool,
    as_json: bool,
) {
    use crate::eval_common::{EvalSuite, matches_locator_spec};

    if max_notes == 0 {
        eprintln!("error: --max-notes must be >= 1");
        std::process::exit(2);
    }

    let base_strat = match tb_app::ContextStrategy::parse(baseline_strategy_raw) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("error parsing --baseline-strategy: {err}");
            std::process::exit(2);
        }
    };
    let cand_strat = match tb_app::ContextStrategy::parse(candidate_strategy_raw) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("error parsing --candidate-strategy: {err}");
            std::process::exit(2);
        }
    };

    let suite_raw =
        match read_regular_file_to_string_nofollow(suite, MAX_CLI_JSON_BYTES, "context suite") {
            Ok(s) => s,
            Err(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
        };
    let parsed_suite: EvalSuite = match serde_json::from_str(&suite_raw) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("error parsing context suite JSON: {err}");
            std::process::exit(2);
        }
    };

    let (store, snap) = match tb_fs_git::load_snapshot(workspace) {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("error loading workspace '{}': {err}", workspace.display());
            std::process::exit(1);
        }
    };

    let null_z_score = if skip_null_z {
        None
    } else {
        let topo = tb_cognition::analyze_topology(&snap.graph, 5, 5);
        Some(topo.communities.modularity_z_score)
    };

    let app = tb_app::App::new(store, snap);
    let mut outcomes = Vec::with_capacity(parsed_suite.tasks.len());
    let mut base_total_ms = 0.0f64;
    let mut cand_total_ms = 0.0f64;
    let mut bridges_total = 0usize;

    let eval_ctx_payload = |task: &crate::eval_common::EvalTask, payload: &serde_json::Value| {
        let frags = payload["context"]["fragments"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut best_rr = 0.0f64;
        let mut replay_items: Vec<tb_cognition::ReplayRankedItem> = Vec::with_capacity(frags.len());
        for (rank, f) in frags.iter().enumerate() {
            let repo = f["repo"].as_str().unwrap_or("");
            let path = f["path"].as_str().unwrap_or("");
            if let Ok(loc) = tb_contracts::Locator::new(repo, path) {
                if best_rr == 0.0
                    && task
                        .expected_paths
                        .iter()
                        .any(|p| matches_locator_spec(p, &loc))
                {
                    best_rr = 1.0 / ((rank + 1) as f64);
                }
                replay_items.push(tb_cognition::ReplayRankedItem {
                    locator: loc,
                    score: 1.0 / ((rank + 1) as f64),
                });
            }
        }
        let ndcg = tb_cognition::ndcg_at_k(&replay_items, &task.expected_paths, max_notes.max(1));
        let fulfilled = best_rr > 0.0;
        let critical = frags.first().is_some_and(|top| {
            let repo = top["repo"].as_str().unwrap_or("");
            let path = top["path"].as_str().unwrap_or("");
            tb_contracts::Locator::new(repo, path).is_ok_and(|loc| {
                task.forbidden_top1_paths
                    .iter()
                    .any(|f| matches_locator_spec(f, &loc))
            })
        });
        // Rule #20/#23: honest wire token accounting over returned fragments (0 when empty so
        // zero-baseline overhead checks fail closed rather than fabricating 1 token).
        let tokens = if frags.is_empty() {
            0
        } else {
            let wire_bytes = serde_json::to_string(&payload["context"]["fragments"])
                .map_or(0, |s| s.len())
                .saturating_add(task.query.len());
            wire_bytes.div_ceil(4) as u64
        };
        (fulfilled, critical, best_rr, ndcg, tokens)
    };

    for task in &parsed_suite.tasks {
        let t0 = Instant::now();
        // Rule #20: match `max_tokens` symmetrically across baseline and candidate arms.
        let base_val = match app.context_with_options(tb_app::ContextOptions {
            query: &task.query,
            repo: None,
            max_notes,
            max_chars_per_note,
            max_tokens,
            if_none_match: None,
            strategy: base_strat,
            criterion: None,
            as_of: None,
        }) {
            Ok(v) => v,
            Err(err) => {
                eprintln!("baseline context error on '{}': {err}", task.task_id);
                std::process::exit(1);
            }
        };
        base_total_ms += t0.elapsed().as_secs_f64() * 1000.0;

        let t1 = Instant::now();
        let cand_val = match app.context_with_options(tb_app::ContextOptions {
            query: &task.query,
            repo: None,
            max_notes,
            max_chars_per_note,
            max_tokens,
            if_none_match: None,
            strategy: cand_strat,
            criterion: None,
            as_of: None,
        }) {
            Ok(v) => v,
            Err(err) => {
                eprintln!("candidate context error on '{}': {err}", task.task_id);
                std::process::exit(1);
            }
        };
        cand_total_ms += t1.elapsed().as_secs_f64() * 1000.0;
        bridges_total += usize::try_from(
            cand_val["context"]["ppr"]["bridges_added"]
                .as_u64()
                .unwrap_or(0),
        )
        .unwrap_or(usize::MAX);

        let (b_ok, b_crit, b_rr, b_ndcg, b_tok) = eval_ctx_payload(task, &base_val);
        let (c_ok, c_crit, c_rr, c_ndcg, c_tok) = eval_ctx_payload(task, &cand_val);
        outcomes.push(tb_cognition::PairedTaskOutcome {
            task_id: task.task_id.clone(),
            family: task.family.clone(),
            budget_cap_tokens: task.budget_cap_tokens,
            baseline_fulfilled: b_ok,
            candidate_fulfilled: c_ok,
            baseline_critical_violation: b_crit,
            candidate_critical_violation: c_crit,
            baseline_rank_score: b_rr,
            candidate_rank_score: c_rr,
            baseline_ndcg: Some(b_ndcg),
            candidate_ndcg: Some(c_ndcg),
            baseline_tokens: b_tok,
            candidate_tokens: c_tok,
        });
    }

    let policy = tb_cognition::ExperimentPolicy {
        experiment_id: parsed_suite.experiment_id,
        arm_name: format!(
            "tb_context_{}_vs_{}(max_notes={max_notes},max_tokens={:?})",
            cand_strat.as_str(),
            base_strat.as_str(),
            max_tokens
        ),
        rollback_ref: parsed_suite.rollback_ref,
        min_tasks: parsed_suite.min_tasks,
        min_families: parsed_suite.min_families,
        min_utility_gain: parsed_suite.min_utility_gain,
        max_token_overhead_ratio: parsed_suite.max_token_overhead_ratio,
        // Always require null-graph Z >= 2.0 for graph-based context evaluation so `--skip-null-z`
        // reports `Inconclusive` and non-finite Z reports `RetainBaseline` (Rule #20).
        min_null_z_score: Some(2.0),
        reject_rank_regression: parsed_suite.reject_rank_regression,
        require_positive_lift: parsed_suite.require_positive_lift,
    };
    let evaluation = tb_cognition::evaluate_paired_experiment(&policy, &outcomes, null_z_score);

    if as_json {
        let payload = serde_json::json!({
            "feature": "tb_context_v2",
            "max_notes": max_notes,
            "max_chars_per_note": max_chars_per_note,
            "max_tokens": max_tokens,
            "bridges_added_total": bridges_total,
            "baseline_mean_ms": base_total_ms / (parsed_suite.tasks.len().max(1) as f64),
            "candidate_mean_ms": cand_total_ms / (parsed_suite.tasks.len().max(1) as f64),
            "null_z_score": null_z_score,
            "policy": policy,
            "outcomes": outcomes,
            "evaluation": evaluation,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).expect("json serialization")
        );
    } else {
        println!(
            "context-eval arm='{}' verdict={:?} tasks={} bridges={} base_rate={:?} cand_rate={:?} base_mrr={:?} cand_mrr={:?} base_ndcg={:?} cand_ndcg={:?} overhead={:?} null_z={:?}",
            evaluation.arm_name,
            evaluation.verdict,
            evaluation.task_count,
            bridges_total,
            evaluation.baseline_fulfillment_rate,
            evaluation.candidate_fulfillment_rate,
            evaluation.baseline_mean_rank,
            evaluation.candidate_mean_rank,
            evaluation.baseline_mean_ndcg,
            evaluation.candidate_mean_ndcg,
            evaluation.token_overhead_ratio,
            evaluation.null_z_score,
        );
        for note in &evaluation.notes {
            println!("  note: {note}");
        }
    }
}

struct ReplayRankerArgs<'a> {
    workspace: &'a std::path::Path,
    tasks_path: &'a std::path::Path,
    candidate_weights_path: Option<&'a std::path::Path>,
    candidate_freshness_path: Option<&'a std::path::Path>,
    candidate_synonyms_path: Option<&'a std::path::Path>,
    candidate_synonym_weight: Option<f64>,
    candidate_stemming: Option<bool>,
    repo: Option<&'a str>,
    as_of: Option<&'a str>,
    k: usize,
    min_should_match: Option<usize>,
    ratio12_threshold: f64,
    as_json: bool,
}

fn parse_candidate_synonyms_yaml_or_json(
    raw: &str,
) -> Result<(Vec<Vec<String>>, Option<f64>), String> {
    use saphyr::{LoadableYamlNode, Scalar, Yaml};

    let docs = Yaml::load_from_str(raw)
        .map_err(|err| format!("failed to parse --candidate-synonyms YAML/JSON: {err}"))?;
    let first = docs
        .into_iter()
        .next()
        .ok_or_else(|| "empty --candidate-synonyms file".to_owned())?;

    let parse_f64 = |val: &Yaml<'_>| -> Result<f64, String> {
        let num = match val {
            Yaml::Value(Scalar::FloatingPoint(f)) => f.into_inner(),
            Yaml::Value(Scalar::Integer(i)) => *i as f64,
            Yaml::Value(Scalar::String(s)) => s
                .trim()
                .parse::<f64>()
                .map_err(|_| format!("invalid synonym_weight '{s}'"))?,
            _ => return Err("synonym_weight must be a finite number in (0.0, 1.0]".to_owned()),
        };
        if !num.is_finite() || num <= 0.0 || num > 1.0 {
            return Err(format!(
                "invalid synonym_weight '{num}' (must be finite in (0.0, 1.0])"
            ));
        }
        Ok(num)
    };

    let parse_groups = |val: &Yaml<'_>| -> Result<Vec<Vec<String>>, String> {
        let Yaml::Sequence(groups_seq) = val else {
            return Err("synonyms must be a list of string lists".to_owned());
        };
        let mut out = Vec::with_capacity(groups_seq.len());
        for (g_idx, g_val) in groups_seq.iter().enumerate() {
            let Yaml::Sequence(terms_seq) = g_val else {
                return Err(format!("synonym group #{g_idx} must be a list of strings"));
            };
            let mut terms = Vec::with_capacity(terms_seq.len());
            for t_val in terms_seq {
                let Yaml::Value(Scalar::String(s)) = t_val else {
                    return Err(format!(
                        "synonym group #{g_idx} contains a non-string entry"
                    ));
                };
                terms.push(s.to_string());
            }
            out.push(terms);
        }
        Ok(out)
    };

    match &first {
        Yaml::Sequence(_) => Ok((parse_groups(&first)?, None)),
        Yaml::Mapping(root) => {
            // Support either `{synonyms: [...], synonym_weight?: ...}` OR `{search: {synonyms: [...], synonym_weight?: ...}}`.
            let target_map = if let Some((_, search_node)) = root
                .iter()
                .find(|(k, _)| matches!(k, Yaml::Value(Scalar::String(s)) if s == "search"))
            {
                let Yaml::Mapping(sm) = search_node else {
                    return Err("search section in --candidate-synonyms must be a mapping".to_owned());
                };
                sm
            } else {
                root
            };

            let mut groups: Option<Vec<Vec<String>>> = None;
            let mut weight: Option<f64> = None;
            for (k, v) in target_map {
                let Yaml::Value(Scalar::String(key)) = k else {
                    return Err("non-string key in --candidate-synonyms mapping".to_owned());
                };
                match key.as_ref() {
                    "synonyms" => groups = Some(parse_groups(v)?),
                    "synonym_weight" => weight = Some(parse_f64(v)?),
                    "weights" | "freshness" | "stemming" => {
                        // Allow passing a full `search:` YAML snippet while ignoring non-synonym sections.
                    }
                    other => {
                        return Err(format!(
                            "unknown key '{other}' in --candidate-synonyms file (expected 'synonyms' or 'synonym_weight')"
                        ));
                    }
                }
            }
            let groups = groups
                .ok_or_else(|| "--candidate-synonyms mapping missing 'synonyms' list".to_owned())?;
            Ok((groups, weight))
        }
        _ => Err(
            "--candidate-synonyms must be a YAML/JSON list of synonym groups or mapping containing 'synonyms'"
                .to_owned(),
        ),
    }
}

fn run_replay_ranker(args: ReplayRankerArgs<'_>) {
    use crate::eval_common::{EvalSuite, evaluate_search_hits};

    let ReplayRankerArgs {
        workspace,
        tasks_path,
        candidate_weights_path,
        candidate_freshness_path,
        candidate_synonyms_path,
        candidate_synonym_weight,
        candidate_stemming,
        repo,
        as_of,
        k,
        min_should_match,
        ratio12_threshold,
        as_json,
    } = args;

    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct PartialSearchWeights {
        body: Option<f64>,
        description: Option<f64>,
        keywords: Option<f64>,
        search_questions: Option<f64>,
        title: Option<f64>,
    }

    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct PartialFreshnessPolicy {
        transient_half_life_days: Option<f64>,
        min_transient_time_factor: Option<f64>,
    }

    if k == 0 {
        eprintln!("error: --k must be >= 1");
        std::process::exit(2);
    }
    if !ratio12_threshold.is_finite() || ratio12_threshold <= 1.0 {
        eprintln!("error: --ratio12-threshold must be finite and > 1.0");
        std::process::exit(2);
    }
    if let Some(w) = candidate_synonym_weight
        && (!w.is_finite() || w <= 0.0 || w > 1.0)
    {
        eprintln!("error: --candidate-synonym-weight must be finite in (0.0, 1.0]");
        std::process::exit(2);
    }
    let ref_days = match as_of {
        Some(raw) => match tb_search::parse_iso_date_exact(raw) {
            Some(d) => Some(d),
            None => {
                eprintln!("error: invalid --as-of date '{raw}' (expected YYYY-MM-DD)");
                std::process::exit(2);
            }
        },
        None => None,
    };

    let suite_raw =
        match read_regular_file_to_string_nofollow(tasks_path, MAX_CLI_JSON_BYTES, "tasks suite") {
            Ok(s) => s,
            Err(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
        };
    let parsed_suite: EvalSuite = match serde_json::from_str(&suite_raw) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("error parsing tasks suite JSON: {err}");
            std::process::exit(2);
        }
    };

    let weights_patch: Option<PartialSearchWeights> = candidate_weights_path.map(|path| {
        let raw = match read_regular_file_to_string_nofollow(
            path,
            MAX_CLI_JSON_BYTES,
            "candidate weights",
        ) {
            Ok(s) => s,
            Err(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
        };
        let patch: PartialSearchWeights = match serde_json::from_str(&raw) {
            Ok(p) => p,
            Err(err) => {
                eprintln!("error parsing --candidate-weights JSON: {err}");
                std::process::exit(2);
            }
        };
        for (name, val) in [
            ("body", patch.body),
            ("description", patch.description),
            ("keywords", patch.keywords),
            ("search_questions", patch.search_questions),
            ("title", patch.title),
        ] {
            if let Some(w) = val
                && (!w.is_finite() || w < 0.0)
            {
                eprintln!("error: candidate weight '{name}' must be finite and >= 0.0");
                std::process::exit(2);
            }
        }
        patch
    });

    let freshness_patch: Option<PartialFreshnessPolicy> = candidate_freshness_path.map(|path| {
        let raw = match read_regular_file_to_string_nofollow(
            path,
            MAX_CLI_JSON_BYTES,
            "candidate freshness",
        ) {
            Ok(s) => s,
            Err(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
        };
        let patch: PartialFreshnessPolicy = match serde_json::from_str(&raw) {
            Ok(p) => p,
            Err(err) => {
                eprintln!("error parsing --candidate-freshness JSON: {err}");
                std::process::exit(2);
            }
        };
        if let Some(hl) = patch.transient_half_life_days
            && (!hl.is_finite() || hl <= 0.0)
        {
            eprintln!("error: transient_half_life_days must be finite and > 0.0");
            std::process::exit(2);
        }
        if let Some(floor) = patch.min_transient_time_factor
            && (!floor.is_finite() || !(0.01..=1.0).contains(&floor))
        {
            eprintln!("error: min_transient_time_factor must be finite in [0.01, 1.0]");
            std::process::exit(2);
        }
        patch
    });

    // Load and strictly validate `--candidate-synonyms` BEFORE loading workspace (fail-closed exit 2).
    let synonyms_patch: Option<(Vec<Vec<String>>, Option<f64>)> =
        candidate_synonyms_path.map(|path| {
            let raw = match read_regular_file_to_string_nofollow(
                path,
                MAX_CLI_JSON_BYTES,
                "candidate synonyms",
            ) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("error: {err}");
                    std::process::exit(2);
                }
            };
            let (groups, file_weight) = match parse_candidate_synonyms_yaml_or_json(&raw) {
                Ok(pair) => pair,
                Err(err) => {
                    eprintln!("error: {err}");
                    std::process::exit(2);
                }
            };
            let check_weight = candidate_synonym_weight
                .or(file_weight)
                .unwrap_or(tb_search::DEFAULT_SYNONYM_WEIGHT);
            if let Err(err) = tb_search::SynonymTable::from_groups(groups.clone(), check_weight) {
                eprintln!("error validating --candidate-synonyms: {err}");
                std::process::exit(2);
            }
            (groups, file_weight)
        });

    let (_, snap) = match tb_fs_git::load_snapshot(workspace) {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("error loading workspace '{}': {err}", workspace.display());
            std::process::exit(1);
        }
    };
    if let Some(r) = repo
        && !snap.members.contains_key(r)
    {
        eprintln!("error: unknown --repo '{r}' in workspace");
        std::process::exit(2);
    }

    let base_search_cfg = snap.search.config();
    let base_weights = base_search_cfg.weights;
    let base_freshness = base_search_cfg.freshness;
    let base_stemming = base_search_cfg.stemming;
    let base_synonym_weight = base_search_cfg.synonym_weight;
    let base_synonyms_raw = base_search_cfg.synonyms.raw_groups().to_vec();

    let mut cand_weights = base_weights;
    if let Some(patch) = weights_patch {
        if let Some(v) = patch.body {
            cand_weights.body = v;
        }
        if let Some(v) = patch.description {
            cand_weights.description = v;
        }
        if let Some(v) = patch.keywords {
            cand_weights.keywords = v;
        }
        if let Some(v) = patch.search_questions {
            cand_weights.search_questions = v;
        }
        if let Some(v) = patch.title {
            cand_weights.title = v;
        }
    }

    let mut cand_freshness = base_freshness;
    if let Some(patch) = freshness_patch {
        if let Some(hl) = patch.transient_half_life_days {
            cand_freshness.transient_half_life_days = hl;
        }
        if let Some(floor) = patch.min_transient_time_factor {
            cand_freshness.min_transient_time_factor = floor;
        }
    }

    let cand_stemming = candidate_stemming.unwrap_or(base_stemming);
    let (cand_synonyms_raw, cand_synonym_weight) = match synonyms_patch {
        Some((groups, file_weight)) => (
            groups,
            candidate_synonym_weight
                .or(file_weight)
                .unwrap_or(base_synonym_weight),
        ),
        None => (
            base_synonyms_raw.clone(),
            candidate_synonym_weight.unwrap_or(base_synonym_weight),
        ),
    };
    let cand_synonym_table =
        match tb_search::SynonymTable::from_groups(cand_synonyms_raw, cand_synonym_weight) {
            Ok(tbl) => tbl,
            Err(err) => {
                eprintln!("error building candidate synonym table: {err}");
                std::process::exit(2);
            }
        };
    let cand_synonyms_normalized = cand_synonym_table.raw_groups().to_vec();

    let effective_ref_days = ref_days.or_else(|| snap.search.default_reference_days());
    let enrich_buf: Vec<(&tb_contracts::Locator, &tb_app::IndexedFile, String, String)> = snap
        .files
        .iter()
        .map(|(loc, file)| {
            let (kw, sq) = tb_app::search_doc::extract_enrichment_fields(file);
            (loc, file.as_ref(), kw, sq)
        })
        .collect();
    let cand_search_cfg = tb_search::SearchConfig {
        weights: cand_weights,
        freshness: cand_freshness,
        stemming: cand_stemming,
        synonym_weight: cand_synonym_weight,
        synonyms: cand_synonym_table,
    };
    let cand_index = tb_search::SearchIndex::build_rich_with_config(
        enrich_buf
            .iter()
            .map(|(loc, file, kw, sq)| tb_search::SearchDocInput {
                locator: (*loc).clone(),
                body: file.body(),
                description: file.description.as_deref().unwrap_or(""),
                keywords: kw.as_str(),
                search_questions: sq.as_str(),
                freshness: tb_app::search_doc::extract_freshness_meta(file),
            }),
        effective_ref_days,
        cand_search_cfg,
    );

    let fetch_limit = k.max(2);
    let mut replay_tasks = Vec::with_capacity(parsed_suite.tasks.len());
    for task in &parsed_suite.tasks {
        let base_hits = snap.search.query_with_options(
            &task.query,
            false,
            min_should_match,
            repo,
            effective_ref_days,
            true,
            fetch_limit,
        );
        let cand_hits = cand_index.query_with_options(
            &task.query,
            false,
            min_should_match,
            repo,
            effective_ref_days,
            true,
            fetch_limit,
        );
        // Token accounting stays strictly bounded to top-k while passing fetch_limit (>= 2)
        // hits so Ratio12 remains accurate even when `--k 1`.
        let base_top_k = &base_hits[..base_hits.len().min(k)];
        let cand_top_k = &cand_hits[..cand_hits.len().min(k)];
        let (_, _, _, b_tok) = evaluate_search_hits(&snap, task, base_top_k);
        let (_, _, _, c_tok) = evaluate_search_hits(&snap, task, cand_top_k);

        replay_tasks.push(tb_cognition::ReplayTaskInput {
            task_id: task.task_id.clone(),
            family: task.family.clone(),
            query: task.query.clone(),
            expected_paths: task.expected_paths.clone(),
            forbidden_top1_paths: task.forbidden_top1_paths.clone(),
            budget_cap_tokens: task.budget_cap_tokens,
            baseline_hits: base_hits
                .into_iter()
                .map(|h| tb_cognition::ReplayRankedItem {
                    locator: h.locator,
                    score: h.score,
                })
                .collect(),
            candidate_hits: cand_hits
                .into_iter()
                .map(|h| tb_cognition::ReplayRankedItem {
                    locator: h.locator,
                    score: h.score,
                })
                .collect(),
            baseline_tokens: b_tok,
            candidate_tokens: c_tok,
        });
    }

    let cfg = tb_cognition::RankerReplayConfig {
        k,
        ratio12_low_confidence_threshold: ratio12_threshold,
        policy: tb_cognition::ExperimentPolicy {
            experiment_id: parsed_suite.experiment_id,
            arm_name: "replay-ranker".to_owned(),
            rollback_ref: parsed_suite.rollback_ref,
            min_tasks: parsed_suite.min_tasks,
            min_families: parsed_suite.min_families,
            min_utility_gain: parsed_suite.min_utility_gain,
            max_token_overhead_ratio: parsed_suite.max_token_overhead_ratio,
            min_null_z_score: None,
            reject_rank_regression: parsed_suite.reject_rank_regression,
            require_positive_lift: parsed_suite.require_positive_lift,
        },
        baseline_config: tb_cognition::RankerConfigSnapshot {
            weights: base_weights,
            freshness: base_freshness,
            stemming: base_stemming,
            synonym_weight: base_synonym_weight,
            synonyms: base_synonyms_raw,
        },
        candidate_config: tb_cognition::RankerConfigSnapshot {
            weights: cand_weights,
            freshness: cand_freshness,
            stemming: cand_stemming,
            synonym_weight: cand_synonym_weight,
            synonyms: cand_synonyms_normalized,
        },
    };
    let report = tb_cognition::evaluate_ranker_replay(&cfg, &replay_tasks);

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).expect("json serialization")
        );
    } else {
        println!(
            "replay-ranker verdict={:?} action={:?} advisory_only={} auto_applied={} tasks={} k={}",
            report.g5_evaluation.verdict,
            report.recommendation.action,
            report.advisory_only,
            report.auto_applied,
            report.summary.task_count,
            report.summary.k,
        );
        println!(
            "  kendall_tau_b  mean={:.4} min={:.4}",
            report.summary.mean_kendall_tau_b, report.summary.min_kendall_tau_b
        );
        println!(
            "  ndcg@{:<2}        base={:.4} cand={:.4} delta={:+.4}",
            report.summary.k,
            report.summary.baseline_mean_ndcg,
            report.summary.candidate_mean_ndcg,
            report.summary.ndcg_delta
        );
        println!(
            "  mrr@{:<2}         base={:.4} cand={:.4} delta={:+.4}",
            report.summary.k,
            report.summary.baseline_mean_mrr,
            report.summary.candidate_mean_mrr,
            report.summary.mrr_delta
        );
        println!(
            "  low_conf(<{:.2}) base={:.1}% cand={:.1}% (mean_ratio12 base={:?} cand={:?})",
            report.summary.ratio12_threshold,
            report.summary.baseline_low_confidence_rate * 100.0,
            report.summary.candidate_low_confidence_rate * 100.0,
            report.summary.baseline_mean_ratio12,
            report.summary.candidate_mean_ratio12,
        );
        for line in &report.recommendation.rationale {
            println!("  rationale: {line}");
        }
        for note in &report.g5_evaluation.notes {
            println!("  g5_note: {note}");
        }
        if report.recommendation.action == tb_cognition::AdvisoryAction::RecommendManualUpdate {
            println!("\n{}", report.recommendation.proposed_yaml_snippet);
        }
    }
}

#[cfg(not(feature = "hybrid-rerank"))]
#[expect(
    clippy::too_many_arguments,
    reason = "matches feature-gated run_hybrid_eval clap dispatch signature"
)]
fn run_hybrid_eval(
    _workspace: &std::path::Path,
    _suite: &std::path::Path,
    model_vectors: Option<&std::path::Path>,
    alpha: Option<f64>,
    auto_alpha: bool,
    _repo: Option<&str>,
    pool: usize,
    top_k: usize,
    _min_should_match: Option<usize>,
    _negation_guard: bool,
    max_ram_mib: usize,
    semantic_recall: bool,
    recall_top_k: Option<usize>,
    recall_min_cos: Option<f64>,
    rrf_k: Option<f64>,
    _json: bool,
) {
    if top_k == 0 {
        eprintln!("error: --top-k must be >= 1");
        std::process::exit(2);
    }
    let (_alpha, max_ram_bytes, _recall) = match validate_hybrid_eval_args(
        alpha,
        auto_alpha,
        pool,
        max_ram_mib,
        semantic_recall,
        recall_top_k,
        recall_min_cos,
        rrf_k,
    ) {
        Ok(v) => v,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    };
    if let Some(path) = model_vectors
        && let Err(err) =
            validate_hybrid_model_file_with_cap(path, MAX_HYBRID_MODEL_FILE_BYTES, max_ram_bytes)
    {
        eprintln!("error: {err}");
        std::process::exit(2);
    }
    eprintln!(
        "error: '2brain experiment hybrid-eval' requires building with `--features hybrid-rerank` (U14 optional experiment arm is disabled in default serving builds)"
    );
    std::process::exit(2);
}

#[cfg(feature = "hybrid-rerank")]
#[expect(
    clippy::too_many_arguments,
    reason = "dispatches flat clap CLI arguments for 2brain experiment hybrid-eval"
)]
fn run_hybrid_eval(
    workspace: &std::path::Path,
    suite: &std::path::Path,
    model_vectors: Option<&std::path::Path>,
    alpha: Option<f64>,
    auto_alpha: bool,
    repo: Option<&str>,
    pool: usize,
    top_k: usize,
    min_should_match: Option<usize>,
    negation_guard: bool,
    max_ram_mib: usize,
    semantic_recall: bool,
    recall_top_k: Option<usize>,
    recall_min_cos: Option<f64>,
    rrf_k: Option<f64>,
    as_json: bool,
) {
    use crate::eval_common::{EvalSuite, evaluate_search_hits};
    use tb_search::hybrid::{
        HybridDocVectors, HybridRerankConfig, SemanticRecallConfig, StaticEmbeddingModel,
        fuse_lexical_and_semantic_rrf, rerank_hits,
    };

    if top_k == 0 {
        eprintln!("error: --top-k must be >= 1");
        std::process::exit(2);
    }

    let (alpha, max_ram_bytes, recall) = match validate_hybrid_eval_args(
        alpha,
        auto_alpha,
        pool,
        max_ram_mib,
        semantic_recall,
        recall_top_k,
        recall_min_cos,
        rrf_k,
    ) {
        Ok(v) => v,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    };

    // Validate explicit model vectors file BEFORE loading workspace snapshot (Rule #33).
    let preloaded_model = match model_vectors {
        Some(vec_path) => match load_hybrid_model_file(vec_path, max_ram_bytes) {
            Ok(m) => Some(m),
            Err(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
        },
        None => None,
    };

    let suite_raw =
        match read_regular_file_to_string_nofollow(suite, MAX_CLI_JSON_BYTES, "hybrid suite") {
            Ok(s) => s,
            Err(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
        };
    let parsed_suite: EvalSuite = match serde_json::from_str(&suite_raw) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("error parsing hybrid suite JSON: {err}");
            std::process::exit(2);
        }
    };

    let (_, snap) = match tb_fs_git::load_snapshot(workspace) {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("error loading workspace '{}': {err}", workspace.display());
            std::process::exit(1);
        }
    };

    let model = match preloaded_model {
        Some(m) => m,
        None => {
            let cluster_refs: Vec<Vec<&str>> = parsed_suite
                .synonym_clusters
                .iter()
                .map(|c| c.iter().map(String::as_str).collect())
                .collect();
            let slice_refs: Vec<&[&str]> = cluster_refs.iter().map(Vec::as_slice).collect();
            StaticEmbeddingModel::deterministic_subword(128, &slice_refs)
        }
    };

    let index_start = Instant::now();
    // Embed rich note text (stem/title + description + keywords/aliases + search_questions + body)
    // via shared `tb_app::search_doc::render_hybrid_doc_text`, respecting `--repo`.
    let rich_docs: Vec<(tb_contracts::Locator, String)> = snap
        .files
        .iter()
        .filter(|(loc, _)| repo.is_none_or(|r| loc.repo == r))
        .map(|(loc, f)| (loc.clone(), tb_app::search_doc::render_hybrid_doc_text(f)))
        .collect();
    let doc_vecs = match HybridDocVectors::build(
        &model,
        rich_docs
            .iter()
            .map(|(loc, text)| (loc.clone(), text.as_str())),
        max_ram_bytes,
    ) {
        Ok(dv) => dv,
        Err(err) => {
            eprintln!("hybrid RAM budget exceeded: {err}");
            std::process::exit(1);
        }
    };
    let vector_build_ms = index_start.elapsed().as_secs_f64() * 1000.0;
    let total_ram_bytes = model.estimated_ram_bytes() + doc_vecs.estimated_ram_bytes();

    let cfg = HybridRerankConfig {
        alpha,
        candidate_pool: pool,
        negation_guard,
        auto_alpha,
        max_ram_bytes,
        idle_ttl_secs: tb_search::hybrid::DEFAULT_HYBRID_IDLE_TTL_SECS,
        semantic_recall: SemanticRecallConfig {
            enabled: recall.enabled,
            top_k: recall.top_k,
            min_cosine: recall.min_cosine,
            rrf_k: recall.rrf_k,
        },
    };
    let k = top_k.max(1);
    let ref_days = snap.search.default_reference_days();

    let mut outcomes = Vec::with_capacity(parsed_suite.tasks.len());
    let mut base_total_us = 0.0f64;
    let mut cand_total_us = 0.0f64;
    let mut semantic_only_recalls = 0usize;

    for task in &parsed_suite.tasks {
        let t0 = Instant::now();
        let base_hits = snap
            .search
            .query(&task.query, false, min_should_match, repo, k);
        base_total_us += t0.elapsed().as_secs_f64() * 1_000_000.0;

        let t1 = Instant::now();
        // Rule #33 / Debt #1 parity with `App::search_with_options`: bypass both rerank and
        // first-stage semantic recall for `QueryClass::Locator` exact-path queries.
        let is_locator = tb_search::classify_query(&task.query) == tb_search::QueryClass::Locator;
        let cand_hits = if is_locator {
            base_hits.clone()
        } else {
            // Use the exact same `min_should_match` and `repo` as baseline so `alpha=0.0` is an
            // exact identity and paired G5 evaluation is unconfounded.
            let pool_hits = snap.search.query(
                &task.query,
                false,
                min_should_match,
                repo,
                cfg.candidate_pool.max(k),
            );
            if cfg.semantic_recall.enabled {
                let fused = fuse_lexical_and_semantic_rrf(
                    &task.query,
                    &pool_hits,
                    &model,
                    &doc_vecs,
                    &cfg,
                    repo,
                    |loc| snap.search.freshness_multiplier_for(loc, ref_days, true),
                    k,
                );
                semantic_only_recalls += fused.iter().filter(|h| h.matched_terms == 0).count();
                fused
            } else {
                rerank_hits(&task.query, &pool_hits, &model, &doc_vecs, &cfg, k)
            }
        };
        cand_total_us += t1.elapsed().as_secs_f64() * 1_000_000.0;

        let (b_ok, b_crit, b_rr, b_tok) = evaluate_search_hits(&snap, task, &base_hits);
        let (c_ok, c_crit, c_rr, c_tok) = evaluate_search_hits(&snap, task, &cand_hits);
        let b_replay: Vec<tb_cognition::ReplayRankedItem> = base_hits
            .iter()
            .map(|h| tb_cognition::ReplayRankedItem {
                locator: h.locator.clone(),
                score: h.score,
            })
            .collect();
        let c_replay: Vec<tb_cognition::ReplayRankedItem> = cand_hits
            .iter()
            .map(|h| tb_cognition::ReplayRankedItem {
                locator: h.locator.clone(),
                score: h.score,
            })
            .collect();
        let b_ndcg = tb_cognition::ndcg_at_k(&b_replay, &task.expected_paths, k);
        let c_ndcg = tb_cognition::ndcg_at_k(&c_replay, &task.expected_paths, k);
        outcomes.push(tb_cognition::PairedTaskOutcome {
            task_id: task.task_id.clone(),
            family: task.family.clone(),
            budget_cap_tokens: task.budget_cap_tokens,
            baseline_fulfilled: b_ok,
            candidate_fulfilled: c_ok,
            baseline_critical_violation: b_crit,
            candidate_critical_violation: c_crit,
            baseline_rank_score: b_rr,
            candidate_rank_score: c_rr,
            baseline_ndcg: Some(b_ndcg),
            candidate_ndcg: Some(c_ndcg),
            baseline_tokens: b_tok,
            candidate_tokens: c_tok,
        });
    }

    let alpha_tag = if auto_alpha {
        "auto_alpha=true".to_owned()
    } else {
        format!("alpha={alpha:.2}")
    };
    let arm_name = if cfg.semantic_recall.enabled {
        format!(
            "hybrid-recall(dim={},{alpha_tag},top_k={},min_cos={:.2},rrf_k={:.1},neg_guard={negation_guard})",
            model.dim(),
            cfg.semantic_recall.top_k,
            cfg.semantic_recall.min_cosine,
            cfg.semantic_recall.rrf_k,
        )
    } else {
        format!(
            "hybrid-rerank(dim={},{alpha_tag},neg_guard={negation_guard})",
            model.dim()
        )
    };
    let policy = tb_cognition::ExperimentPolicy {
        experiment_id: parsed_suite.experiment_id,
        arm_name,
        rollback_ref: parsed_suite.rollback_ref,
        min_tasks: parsed_suite.min_tasks,
        min_families: parsed_suite.min_families,
        min_utility_gain: parsed_suite.min_utility_gain,
        max_token_overhead_ratio: parsed_suite.max_token_overhead_ratio,
        min_null_z_score: None,
        reject_rank_regression: parsed_suite.reject_rank_regression,
        require_positive_lift: parsed_suite.require_positive_lift,
    };
    let evaluation = tb_cognition::evaluate_paired_experiment(&policy, &outcomes, None);

    if as_json {
        let payload = serde_json::json!({
            "feature": "hybrid-rerank",
            "dim": model.dim(),
            "auto_alpha": auto_alpha,
            "semantic_recall": cfg.semantic_recall.enabled,
            "recall_top_k": cfg.semantic_recall.top_k,
            "recall_min_cos": cfg.semantic_recall.min_cosine,
            "rrf_k": cfg.semantic_recall.rrf_k,
            "semantic_only_recalls": semantic_only_recalls,
            "vocab_len": model.vocab_len(),
            "docs_indexed": doc_vecs.len(),
            "vector_build_ms": vector_build_ms,
            "estimated_ram_bytes": total_ram_bytes,
            "max_ram_bytes": max_ram_bytes,
            "baseline_mean_query_us": base_total_us / (parsed_suite.tasks.len().max(1) as f64),
            "candidate_mean_query_us": cand_total_us / (parsed_suite.tasks.len().max(1) as f64),
            "policy": policy,
            "outcomes": outcomes,
            "evaluation": evaluation,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).expect("json serialization")
        );
    } else {
        println!(
            "hybrid-eval arm='{}' verdict={:?} tasks={} semantic_only_recalls={} ram_kb={:.1} build_ms={:.2} base_rate={:?} cand_rate={:?} base_mrr={:?} cand_mrr={:?} base_ndcg={:?} cand_ndcg={:?}",
            evaluation.arm_name,
            evaluation.verdict,
            evaluation.task_count,
            semantic_only_recalls,
            (total_ram_bytes as f64) / 1024.0,
            vector_build_ms,
            evaluation.baseline_fulfillment_rate,
            evaluation.candidate_fulfillment_rate,
            evaluation.baseline_mean_rank,
            evaluation.candidate_mean_rank,
            evaluation.baseline_mean_ndcg,
            evaluation.candidate_mean_ndcg,
        );
        for note in &evaluation.notes {
            println!("  note: {note}");
        }
    }
}
