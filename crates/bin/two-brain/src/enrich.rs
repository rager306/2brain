//! Offline CLI driver for `2brain enrich` (Backlog P1-6, strictly outside serving path).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use clap::Subcommand;
use serde_json::json;
use tb_app::enrich::{
    DEFAULT_EXCLUDE_PREFIXES, ENRICH_CACHE_SCHEMA_VERSION, EnrichmentCache, EnrichmentOptions,
    EnrichmentRecord, PlanStatus, build_enrichment_apply_plan_with_options,
    build_simulated_enriched_index_with_options, heuristic_enrich, normalize_exclude_prefix,
    plan_enrichment_with_options,
};
use tb_cognition::{ExperimentPolicy, PairedTaskOutcome, evaluate_paired_experiment};

use crate::eval_common::{EvalSuite, evaluate_search_hits};

#[derive(Debug, Subcommand)]
pub enum EnrichCommand {
    /// Scan workspace notes and compare body SHA-256 against the deterministic `(note_hash, model, prompt_version)` cache.
    Plan {
        /// Path to the workspace directory.
        workspace: PathBuf,
        /// Cache JSONL file path (created if absent when writing).
        #[arg(long = "cache")]
        cache: PathBuf,
        /// Model identifier included in the cache key.
        #[arg(long = "model", default_value = "heuristic-v1")]
        model: String,
        /// Prompt version included in the cache key.
        #[arg(long = "prompt-version", default_value = "v1")]
        prompt_version: String,
        /// Optional single repository filter.
        #[arg(long = "repo")]
        repo: Option<String>,
        /// Exclude note paths matching this segment prefix (repeatable; defaults to `templates/` unless `--include-templates`).
        #[arg(long = "exclude-prefix", value_name = "PREFIX")]
        exclude_prefix: Vec<String>,
        /// Include `templates/` notes (disables default `templates/` exclusion).
        #[arg(long = "include-templates")]
        include_templates: bool,
        /// Treat notes with non-empty `keywords` as enriched without requiring `search_questions`.
        #[arg(long = "keywords-only")]
        keywords_only: bool,
        /// Skip notes that already declare required enrichment fields.
        #[arg(long = "only-missing")]
        only_missing: bool,
        /// Optional output JSONL path containing only uncached `pending` work items.
        #[arg(long = "out")]
        out: Option<PathBuf>,
        /// Emit machine-readable JSON summary.
        #[arg(long = "json")]
        json: bool,
    },
    /// Populate the deterministic cache offline using the pure-Rust heuristic extractor (zero network/API cost).
    Heuristic {
        /// Path to the workspace directory.
        workspace: PathBuf,
        /// Cache JSONL file path to read and update.
        #[arg(long = "cache")]
        cache: PathBuf,
        /// Model identifier recorded in the cache key.
        #[arg(long = "model", default_value = "heuristic-v1")]
        model: String,
        /// Prompt version recorded in the cache key.
        #[arg(long = "prompt-version", default_value = "v1")]
        prompt_version: String,
        /// Optional single repository filter.
        #[arg(long = "repo")]
        repo: Option<String>,
        /// Exclude note paths matching this segment prefix (repeatable; defaults to `templates/` unless `--include-templates`).
        #[arg(long = "exclude-prefix", value_name = "PREFIX")]
        exclude_prefix: Vec<String>,
        /// Include `templates/` notes (disables default `templates/` exclusion).
        #[arg(long = "include-templates")]
        include_templates: bool,
        /// Generate only `keywords` (leave `search_questions` empty).
        #[arg(long = "keywords-only")]
        keywords_only: bool,
        /// Skip notes that already declare required enrichment fields.
        #[arg(long = "only-missing")]
        only_missing: bool,
        /// Emit machine-readable JSON summary.
        #[arg(long = "json")]
        json: bool,
    },
    /// Apply cached `(keywords, search_questions)` into note frontmatter with CAS safety and body-hash verification.
    Apply {
        /// Path to the workspace directory.
        workspace: PathBuf,
        /// Cache JSONL file path.
        #[arg(long = "cache")]
        cache: PathBuf,
        /// Model identifier included in the cache key.
        #[arg(long = "model", default_value = "heuristic-v1")]
        model: String,
        /// Prompt version included in the cache key.
        #[arg(long = "prompt-version", default_value = "v1")]
        prompt_version: String,
        /// Optional single repository filter.
        #[arg(long = "repo")]
        repo: Option<String>,
        /// Exclude note paths matching this segment prefix (repeatable; defaults to `templates/` unless `--include-templates`).
        #[arg(long = "exclude-prefix", value_name = "PREFIX")]
        exclude_prefix: Vec<String>,
        /// Include `templates/` notes (disables default `templates/` exclusion).
        #[arg(long = "include-templates")]
        include_templates: bool,
        /// Apply only `keywords` (never write or overwrite `search_questions`).
        #[arg(long = "keywords-only")]
        keywords_only: bool,
        /// Overwrite existing `keywords`/`search_questions` frontmatter fields.
        #[arg(long = "overwrite")]
        overwrite: bool,
        /// Preview planned writes without mutating disk.
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// Emit machine-readable JSON summary.
        #[arg(long = "json")]
        json: bool,
    },
    /// Run an isolated paired G5 evaluation (`evaluate_paired_experiment`) comparing baseline vs cached enrichment without mutating disk.
    Evaluate {
        /// Path to the workspace directory.
        workspace: PathBuf,
        /// Cache JSONL file path.
        #[arg(long = "cache")]
        cache: PathBuf,
        /// Model identifier included in the cache key.
        #[arg(long = "model", default_value = "heuristic-v1")]
        model: String,
        /// Prompt version included in the cache key.
        #[arg(long = "prompt-version", default_value = "v1")]
        prompt_version: String,
        /// Optional single repository filter.
        #[arg(long = "repo")]
        repo: Option<String>,
        /// Exclude note paths matching this segment prefix (repeatable; defaults to `templates/` unless `--include-templates`).
        #[arg(long = "exclude-prefix", value_name = "PREFIX")]
        exclude_prefix: Vec<String>,
        /// Include `templates/` notes (disables default `templates/` exclusion).
        #[arg(long = "include-templates")]
        include_templates: bool,
        /// Simulate applying only `keywords` (preserve existing `search_questions`).
        #[arg(long = "keywords-only")]
        keywords_only: bool,
        /// Path to a paired query suite JSON (`{experiment_id, rollback_ref, min_tasks, min_families, min_utility_gain, max_token_overhead_ratio, tasks: [...]}`).
        #[arg(long = "suite", visible_alias = "tasks")]
        suite: PathBuf,
        /// Top-k cutoff for retrieval evaluation (default: 5).
        #[arg(long = "top-k", visible_alias = "k", default_value_t = 5)]
        top_k: usize,
        /// Simulate overwriting existing `keywords`/`search_questions` frontmatter fields.
        #[arg(long = "overwrite")]
        overwrite: bool,
        /// Optional explicit BM25 `min_should_match` applied symmetrically to both baseline and candidate.
        #[arg(long = "min-should-match")]
        min_should_match: Option<usize>,
        /// Emit machine-readable JSON report (compatible with `2brain experiment evaluate-arm`).
        #[arg(long = "json")]
        json: bool,
    },
}

fn effective_exclude_prefixes(
    extra: &[String],
    include_templates: bool,
) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    if !include_templates {
        for &def in DEFAULT_EXCLUDE_PREFIXES {
            if let Some(norm) = normalize_exclude_prefix(def)
                && seen.insert(norm.clone())
            {
                out.push(norm);
            }
        }
    }
    for raw in extra {
        let Some(norm) = normalize_exclude_prefix(raw) else {
            return Err(format!(
                "invalid --exclude-prefix '{raw}': must contain at least one path segment"
            ));
        };
        if seen.insert(norm.clone()) {
            out.push(norm);
        }
    }
    Ok(out)
}

fn resolve_exclude_prefixes_or_exit(extra: &[String], include_templates: bool) -> Vec<String> {
    match effective_exclude_prefixes(extra, include_templates) {
        Ok(prefixes) => prefixes,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    }
}

fn load_cache(path: &Path) -> Result<EnrichmentCache, String> {
    match crate::read_regular_file_to_string_nofollow_optional(
        path,
        crate::MAX_ENRICH_CACHE_BYTES,
        "enrichment cache",
    )? {
        None => Ok(EnrichmentCache::new()),
        Some(raw) => EnrichmentCache::from_jsonl(&raw),
    }
}

fn split_parent_and_name(path: &Path) -> Result<(&Path, &str), String> {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty() && *n != "." && *n != "..")
        .ok_or_else(|| format!("invalid file path '{}'", path.display()))?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    Ok((parent, file_name))
}

fn write_file_atomic_nofollow(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use rustix::fs::{AtFlags, Mode, OFlags, fsync, openat, renameat, unlinkat};
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    let (parent, file_name) = split_parent_and_name(path)?;
    if parent != Path::new(".") {
        fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create parent dir '{}': {e}", parent.display()))?;
    }
    let dir_fd = openat(
        rustix::fs::CWD,
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| {
        format!(
            "cannot open directory '{}' without following symlinks: {e}",
            parent.display()
        )
    })?;

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_name = format!(".{file_name}.{}.{nanos}.tmp", std::process::id());
    let fd = openat(
        &dir_fd,
        &tmp_name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )
    .map_err(|e| format!("cannot create atomic temp file '{}': {e}", path.display()))?;

    let mut file = fs::File::from(fd);
    let write_res = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = write_res {
        let _ = unlinkat(&dir_fd, &tmp_name, AtFlags::empty());
        return Err(format!(
            "cannot write temp file '{}': {err}",
            path.display()
        ));
    }
    if let Err(err) = renameat(&dir_fd, &tmp_name, &dir_fd, file_name) {
        let _ = unlinkat(&dir_fd, &tmp_name, AtFlags::empty());
        return Err(format!(
            "cannot atomically replace '{}': {err}",
            path.display()
        ));
    }
    fsync(&dir_fd).map_err(|e| format!("cannot fsync parent dir '{}': {e}", parent.display()))?;
    Ok(())
}

fn save_cache_atomic(path: &Path, cache: &EnrichmentCache) -> Result<(), String> {
    write_file_atomic_nofollow(path, cache.to_jsonl().as_bytes())
}

fn validate_repo_or_exit(snap: &tb_app::VaultSnapshot, repo: Option<&str>) {
    if let Some(r) = repo
        && !snap.members.contains_key(r)
    {
        eprintln!("error: unknown --repo '{r}' in workspace");
        std::process::exit(2);
    }
}

pub fn run_enrich_command(command: EnrichCommand) {
    match command {
        EnrichCommand::Plan {
            workspace,
            cache,
            model,
            prompt_version,
            repo,
            exclude_prefix,
            include_templates,
            keywords_only,
            only_missing,
            out,
            json: as_json,
        } => {
            let exclude_prefixes =
                resolve_exclude_prefixes_or_exit(&exclude_prefix, include_templates);
            let (_, snap) = load_workspace_or_exit(&workspace);
            validate_repo_or_exit(&snap, repo.as_deref());
            let loaded_cache = load_cache(&cache).unwrap_or_else(|e| {
                eprintln!("error: {e}");
                std::process::exit(1);
            });
            let report = plan_enrichment_with_options(
                &snap,
                &loaded_cache,
                &model,
                &prompt_version,
                only_missing,
                EnrichmentOptions {
                    repo_filter: repo.as_deref(),
                    exclude_prefixes: &exclude_prefixes,
                    keywords_only,
                },
            );
            if let Some(out_path) = out {
                let mut buf = String::new();
                for item in report
                    .items
                    .iter()
                    .filter(|i| i.status == PlanStatus::Pending)
                {
                    buf.push_str(&serde_json::to_string(item).expect("json"));
                    buf.push('\n');
                }
                if let Err(err) = write_file_atomic_nofollow(&out_path, buf.as_bytes()) {
                    eprintln!("error writing '{}': {err}", out_path.display());
                    std::process::exit(1);
                }
            }
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).expect("json serialization")
                );
            } else {
                println!(
                    "2brain enrich plan model={} prompt={} total={} cached={} pending={} already_enriched={} skipped_excluded={}",
                    report.model,
                    report.prompt_version,
                    report.total_notes,
                    report.cached_hits,
                    report.pending_misses,
                    report.already_enriched,
                    report.skipped_excluded
                );
            }
        }
        EnrichCommand::Heuristic {
            workspace,
            cache,
            model,
            prompt_version,
            repo,
            exclude_prefix,
            include_templates,
            keywords_only,
            only_missing,
            json: as_json,
        } => {
            let exclude_prefixes =
                resolve_exclude_prefixes_or_exit(&exclude_prefix, include_templates);
            let (_, snap) = load_workspace_or_exit(&workspace);
            validate_repo_or_exit(&snap, repo.as_deref());
            let mut loaded_cache = load_cache(&cache).unwrap_or_else(|e| {
                eprintln!("error: {e}");
                std::process::exit(1);
            });
            let plan = plan_enrichment_with_options(
                &snap,
                &loaded_cache,
                &model,
                &prompt_version,
                only_missing,
                EnrichmentOptions {
                    repo_filter: repo.as_deref(),
                    exclude_prefixes: &exclude_prefixes,
                    keywords_only,
                },
            );
            let mut generated = 0usize;
            for item in &plan.items {
                if item.status != PlanStatus::Pending {
                    continue;
                }
                let Ok(loc) = tb_contracts::Locator::new(&item.repo, &item.path) else {
                    continue;
                };
                let Some(file) = snap.files.get(&loc) else {
                    continue;
                };
                let (keywords, raw_questions) =
                    heuristic_enrich(&item.title, item.description.as_deref(), file.body());
                let search_questions = if keywords_only {
                    Vec::new()
                } else {
                    raw_questions
                };
                let mut rec = EnrichmentRecord {
                    schema_version: ENRICH_CACHE_SCHEMA_VERSION.to_owned(),
                    repo: item.repo.clone(),
                    path: item.path.clone(),
                    note_hash: item.note_hash.clone(),
                    model: model.clone(),
                    prompt_version: prompt_version.clone(),
                    keywords,
                    search_questions,
                };
                match rec.sanitize() {
                    Ok(()) => {
                        loaded_cache.insert(rec);
                        generated += 1;
                    }
                    Err(err) => {
                        eprintln!(
                            "warning: skipping invalid heuristic record for '{}/{}': {err}",
                            item.repo, item.path
                        );
                    }
                }
            }
            if let Err(err) = save_cache_atomic(&cache, &loaded_cache) {
                eprintln!("error: {err}");
                std::process::exit(1);
            }
            if as_json {
                let payload = json!({
                    "cache": cache.display().to_string(),
                    "model": model,
                    "prompt_version": prompt_version,
                    "generated": generated,
                    "cache_hits": plan.cached_hits,
                    "skipped_excluded": plan.skipped_excluded,
                    "total_cache_entries": loaded_cache.len(),
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).expect("json serialization")
                );
            } else {
                println!(
                    "2brain enrich heuristic model={} prompt={} generated={} cached={} skipped_excluded={} total_entries={}",
                    model,
                    prompt_version,
                    generated,
                    plan.cached_hits,
                    plan.skipped_excluded,
                    loaded_cache.len()
                );
            }
        }
        EnrichCommand::Apply {
            workspace,
            cache,
            model,
            prompt_version,
            repo,
            exclude_prefix,
            include_templates,
            keywords_only,
            overwrite,
            dry_run,
            json: as_json,
        } => {
            let exclude_prefixes =
                resolve_exclude_prefixes_or_exit(&exclude_prefix, include_templates);
            let canonical = fs::canonicalize(&workspace).unwrap_or_else(|e| {
                eprintln!("error resolving workspace '{}': {e}", workspace.display());
                std::process::exit(1);
            });
            let (store, snap) = load_workspace_or_exit(&canonical);
            validate_repo_or_exit(&snap, repo.as_deref());
            let loaded_cache = load_cache(&cache).unwrap_or_else(|e| {
                eprintln!("error: {e}");
                std::process::exit(1);
            });
            let plan = build_enrichment_apply_plan_with_options(
                &snap,
                &loaded_cache,
                &model,
                &prompt_version,
                overwrite,
                EnrichmentOptions {
                    repo_filter: repo.as_deref(),
                    exclude_prefixes: &exclude_prefixes,
                    keywords_only,
                },
            );
            let mut written = 0usize;
            let mut write_errors = plan.errors.clone();
            if !dry_run && write_errors.is_empty() {
                for (target_repo, ops) in &plan.ops_by_repo {
                    if ops.is_empty() {
                        continue;
                    }
                    let msg = format!(
                        "2brain: enrich {} note(s) ({model}/{prompt_version})",
                        ops.len()
                    );
                    match store.commit_ingest_batch(target_repo, ops, &msg) {
                        Ok(receipts) => written += receipts.len(),
                        Err(err) => write_errors.push(format!("{target_repo}: {err}")),
                    }
                }
            }
            let ok = write_errors.is_empty();
            if as_json {
                let payload = json!({
                    "ok": ok,
                    "dry_run": dry_run,
                    "model": model,
                    "prompt_version": prompt_version,
                    "planned_writes": plan.planned_writes,
                    "written": written,
                    "skipped_unchanged": plan.skipped_unchanged,
                    "skipped_already_enriched": plan.skipped_already_enriched,
                    "skipped_missing_cache": plan.skipped_missing_cache,
                    "skipped_excluded": plan.skipped_excluded,
                    "errors": write_errors,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).expect("json serialization")
                );
            } else {
                println!(
                    "2brain enrich apply ({}) model={} prompt={} planned={} written={} skipped_missing_cache={} skipped_excluded={} errors={}",
                    if dry_run { "dry-run" } else { "commit" },
                    model,
                    prompt_version,
                    plan.planned_writes,
                    written,
                    plan.skipped_missing_cache,
                    plan.skipped_excluded,
                    write_errors.len()
                );
                for err in &write_errors {
                    eprintln!("  [error] {err}");
                }
            }
            if !ok {
                std::process::exit(1);
            }
        }
        EnrichCommand::Evaluate {
            workspace,
            cache,
            model,
            prompt_version,
            repo,
            exclude_prefix,
            include_templates,
            keywords_only,
            suite,
            top_k,
            overwrite,
            min_should_match,
            json: as_json,
        } => {
            if top_k == 0 {
                eprintln!("error: --top-k must be >= 1");
                std::process::exit(2);
            }
            let exclude_prefixes =
                resolve_exclude_prefixes_or_exit(&exclude_prefix, include_templates);
            let suite_raw = crate::read_regular_file_to_string_nofollow(
                &suite,
                crate::MAX_CLI_JSON_BYTES,
                "enrichment suite",
            )
            .unwrap_or_else(|e| {
                eprintln!("error: {e}");
                std::process::exit(2);
            });
            let parsed_suite: EvalSuite = serde_json::from_str(&suite_raw).unwrap_or_else(|e| {
                eprintln!("error parsing suite JSON: {e}");
                std::process::exit(2);
            });
            let (_, snap) = load_workspace_or_exit(&workspace);
            validate_repo_or_exit(&snap, repo.as_deref());
            let loaded_cache = load_cache(&cache).unwrap_or_else(|e| {
                eprintln!("error: {e}");
                std::process::exit(1);
            });
            let sim = build_simulated_enriched_index_with_options(
                &snap,
                &loaded_cache,
                &model,
                &prompt_version,
                overwrite,
                EnrichmentOptions {
                    repo_filter: repo.as_deref(),
                    exclude_prefixes: &exclude_prefixes,
                    keywords_only,
                },
            );
            let k = top_k;
            let mut outcomes = Vec::with_capacity(parsed_suite.tasks.len());
            for task in &parsed_suite.tasks {
                let base_hits =
                    snap.search
                        .query(&task.query, false, min_should_match, repo.as_deref(), k);
                let cand_hits =
                    sim.index
                        .query(&task.query, false, min_should_match, repo.as_deref(), k);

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
                outcomes.push(PairedTaskOutcome {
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

            let policy = ExperimentPolicy {
                experiment_id: parsed_suite.experiment_id,
                arm_name: format!("enrich:{model}:{prompt_version}"),
                rollback_ref: parsed_suite.rollback_ref,
                min_tasks: parsed_suite.min_tasks,
                min_families: parsed_suite.min_families,
                min_utility_gain: parsed_suite.min_utility_gain,
                max_token_overhead_ratio: parsed_suite.max_token_overhead_ratio,
                min_null_z_score: None,
                reject_rank_regression: parsed_suite.reject_rank_regression,
                require_positive_lift: parsed_suite.require_positive_lift,
            };
            let evaluation = evaluate_paired_experiment(&policy, &outcomes, None);

            if as_json {
                let payload = json!({
                    "enriched_notes_in_simulation": sim.enriched_notes,
                    "skipped_excluded": sim.skipped_excluded,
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
                    "2brain enrich evaluate arm='{}' enriched_notes={} skipped_excluded={} verdict={:?} tasks={} base_rate={:?} cand_rate={:?} gain={:?} base_mrr={:?} cand_mrr={:?}",
                    evaluation.arm_name,
                    sim.enriched_notes,
                    sim.skipped_excluded,
                    evaluation.verdict,
                    evaluation.task_count,
                    evaluation.baseline_fulfillment_rate,
                    evaluation.candidate_fulfillment_rate,
                    evaluation.utility_gain,
                    evaluation.baseline_mean_rank,
                    evaluation.candidate_mean_rank
                );
                for note in &evaluation.notes {
                    println!("  note: {note}");
                }
            }
        }
    }
}

fn load_workspace_or_exit(
    workspace: &Path,
) -> (tb_fs_git::FsWorkspaceStore, tb_app::VaultSnapshot) {
    match tb_fs_git::load_snapshot(workspace) {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("error loading workspace '{}': {err}", workspace.display());
            std::process::exit(1);
        }
    }
}
