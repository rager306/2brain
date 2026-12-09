//! Offline CLI driver for `2brain enrich` (Backlog P1-6, strictly outside serving path).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use clap::Subcommand;
use serde_json::json;
use tb_app::enrich::{
    DEFAULT_EXCLUDE_PREFIXES, ENRICH_CACHE_SCHEMA_VERSION, EnrichmentApplyPlan, EnrichmentCache,
    EnrichmentOptions, EnrichmentRecord, PlanStatus, build_enrichment_apply_plan_with_options,
    build_simulated_enriched_index_with_options, heuristic_enrich, normalize_exclude_prefix,
    plan_enrichment_with_options,
};
use tb_cognition::{
    ExperimentEvaluation, ExperimentPolicy, PairedTaskOutcome, evaluate_paired_experiment,
};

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
    /// Populate the deterministic cache using an external or loopback LLM (`tb-llm`) with pre-egress DLP gating (`--features gardener`).
    #[cfg(feature = "gardener")]
    Llm {
        /// Path to the workspace directory.
        workspace: PathBuf,
        /// Cache JSONL file path to read and update.
        #[arg(long = "cache")]
        cache: PathBuf,
        /// Optional `2brain.gardener-policy/v1` YAML policy file for DLP rules and provider defaults.
        #[arg(long = "policy")]
        policy: Option<PathBuf>,
        /// LLM provider (`openai`, `anthropic`, or `loopback`).
        #[arg(long = "provider", default_value = "openai")]
        provider: String,
        /// Optional endpoint URL override (cloud requires `https://`; loopback allows `http://127.0.0.1|[::1]|localhost`).
        #[arg(long = "endpoint")]
        endpoint: Option<String>,
        /// Optional file containing the API key (read via `O_NOFOLLOW`; falls back to `OPENAI_API_KEY` / `ANTHROPIC_API_KEY`).
        #[arg(long = "api-key-file")]
        api_key_file: Option<PathBuf>,
        /// Model identifier recorded in the cache key and sent to the provider.
        #[arg(long = "model", default_value = "gpt-5-mini")]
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
        /// Generate and apply only `keywords` (leave `search_questions` empty/untouched).
        #[arg(long = "keywords-only")]
        keywords_only: bool,
        /// Skip notes that already declare required enrichment fields.
        #[arg(long = "only-missing")]
        only_missing: bool,
        /// Maximum concurrent in-flight LLM requests (`>= 1`).
        #[arg(long = "concurrency", default_value_t = 4)]
        concurrency: usize,
        /// Optional maximum number of pending notes to send to the provider.
        #[arg(long = "limit")]
        limit: Option<usize>,
        /// Optional paired G5 evaluation suite JSON; required to pass `PromoteCandidate` before `--apply`.
        #[arg(long = "suite", visible_alias = "tasks")]
        suite: Option<PathBuf>,
        /// Top-k cutoff for paired G5 suite evaluation (`>= 1`, default: 5).
        #[arg(long = "top-k", visible_alias = "k", default_value_t = 5)]
        top_k: usize,
        /// Overwrite existing `keywords`/`search_questions` frontmatter fields when applying.
        #[arg(long = "overwrite")]
        overwrite: bool,
        /// Apply cached enrichments atomically to workspace notes (refused if `--suite` fails G5).
        #[arg(long = "apply")]
        apply: bool,
        /// Preview planned writes without mutating disk.
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// Emit machine-readable JSON summary (`2brain.enrich-llm/v1`).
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

pub(crate) fn resolve_exclude_prefixes_or_exit(
    extra: &[String],
    include_templates: bool,
) -> Vec<String> {
    match effective_exclude_prefixes(extra, include_templates) {
        Ok(prefixes) => prefixes,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    }
}

pub(crate) fn load_cache(path: &Path) -> Result<EnrichmentCache, String> {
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

fn strip_trailing_dir_slashes(path: &Path) -> std::path::PathBuf {
    let bytes = path.as_os_str().as_encoded_bytes();
    let mut end = bytes.len();
    while end > 1 && bytes[end - 1] == b'/' {
        end -= 1;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        std::path::PathBuf::from(std::ffi::OsStr::from_bytes(&bytes[..end]))
    }
    #[cfg(not(unix))]
    {
        path.to_path_buf()
    }
}

fn open_or_create_dir_nofollow(dir: &Path) -> Result<std::os::fd::OwnedFd, String> {
    use rustix::fs::{Mode, OFlags, openat};
    use std::os::fd::AsFd;

    let cleaned = strip_trailing_dir_slashes(dir);
    #[cfg(target_os = "macos")]
    let walk_path = remap_macos_private_prefix(&cleaned);
    #[cfg(not(target_os = "macos"))]
    let walk_path = cleaned;

    let (is_abs, components) = parse_walk_components(&walk_path, dir)?;
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let anchor = if is_abs { "/" } else { "." };
    let mut cur_fd = openat(rustix::fs::CWD, anchor, dir_flags, Mode::empty())
        .map_err(|e| format!("cannot open anchor '{anchor}': {e}"))?;

    for comp in components {
        cur_fd = step_dir_component(cur_fd.as_fd(), comp, dir, dir_flags)?;
    }
    Ok(cur_fd)
}

#[cfg(target_os = "macos")]
fn remap_macos_private_prefix(cleaned: &Path) -> PathBuf {
    for (src, dst) in [
        ("/tmp", "/private/tmp"),
        ("/var", "/private/var"),
        ("/etc", "/private/etc"),
    ] {
        if let Ok(rest) = cleaned.strip_prefix(src) {
            return Path::new(dst).join(rest);
        }
    }
    cleaned.to_path_buf()
}

fn parse_walk_components<'a>(
    walk_path: &'a Path,
    full_dir: &Path,
) -> Result<(bool, Vec<std::path::Component<'a>>), String> {
    use std::path::Component;

    let mut is_abs = false;
    let mut components = Vec::new();
    for comp in walk_path.components() {
        match comp {
            Component::RootDir => is_abs = true,
            Component::CurDir => {}
            Component::ParentDir | Component::Normal(_) => components.push(comp),
            Component::Prefix(_) => {
                return Err(format!(
                    "unsupported path prefix in '{}'",
                    full_dir.display()
                ));
            }
        }
    }
    Ok((is_abs, components))
}

fn step_dir_component(
    cur_fd: std::os::fd::BorrowedFd<'_>,
    comp: std::path::Component<'_>,
    full_dir: &Path,
    dir_flags: rustix::fs::OFlags,
) -> Result<std::os::fd::OwnedFd, String> {
    use rustix::fs::{AtFlags, FileType, Mode, fstat, mkdirat, openat, statat};
    use rustix::io::Errno;
    use std::path::Component;

    match comp {
        Component::ParentDir => openat(cur_fd, "..", dir_flags, Mode::empty())
            .map_err(|e| format!("cannot open '..' in '{}': {e}", full_dir.display())),
        Component::Normal(seg) => {
            let seg_label = seg.to_string_lossy();
            let next = match openat(cur_fd, seg, dir_flags, Mode::empty()) {
                Ok(fd) => fd,
                Err(Errno::NOENT) => {
                    if let Ok(st) = statat(cur_fd, seg, AtFlags::SYMLINK_NOFOLLOW)
                        && FileType::from_raw_mode(st.st_mode) == FileType::Symlink
                    {
                        return Err(format!(
                            "refusing dangling symlink '{seg_label}' in '{}'",
                            full_dir.display()
                        ));
                    }
                    match mkdirat(cur_fd, seg, Mode::from_raw_mode(0o755)) {
                        Ok(()) | Err(Errno::EXIST) => {}
                        Err(e) => {
                            return Err(format!(
                                "cannot create dir component '{seg_label}' in '{}': {e}",
                                full_dir.display()
                            ));
                        }
                    }
                    openat(cur_fd, seg, dir_flags, Mode::empty()).map_err(|e| {
                        format!(
                            "cannot open directory '{}' without following symlinks: {e}",
                            full_dir.display()
                        )
                    })?
                }
                Err(Errno::LOOP | Errno::NOTDIR) => {
                    return Err(format!(
                        "cannot open directory '{}' without following symlinks (component '{seg_label}')",
                        full_dir.display()
                    ));
                }
                Err(e) => {
                    return Err(format!(
                        "cannot open directory '{}' component '{seg_label}': {e}",
                        full_dir.display()
                    ));
                }
            };
            let st = fstat(&next).map_err(|e| format!("fstat '{seg_label}': {e}"))?;
            if FileType::from_raw_mode(st.st_mode) != FileType::Directory {
                return Err(format!(
                    "'{}' component '{seg_label}' exists and is not a directory",
                    full_dir.display()
                ));
            }
            Ok(next)
        }
        Component::RootDir | Component::CurDir | Component::Prefix(_) => {
            openat(cur_fd, ".", dir_flags, Mode::empty())
                .map_err(|e| format!("cannot dup dir '{}': {e}", full_dir.display()))
        }
    }
}

pub(crate) fn write_file_atomic_nofollow(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, fsync, openat, renameat, statat, unlinkat};
    use rustix::io::Errno;
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    let (parent, file_name) = split_parent_and_name(path)?;
    let dir_fd = open_or_create_dir_nofollow(parent)?;

    match statat(&dir_fd, file_name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::Symlink => {
            return Err(format!("refusing symlink target '{}'", path.display()));
        }
        Ok(st) if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile => {
            return Err(format!(
                "target '{}' exists and is not a regular file",
                path.display()
            ));
        }
        Ok(_) | Err(Errno::NOENT) => {}
        Err(e) => return Err(format!("statat '{}': {e}", path.display())),
    }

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

#[cfg(any(feature = "gardener", feature = "research"))]
pub(crate) fn append_bytes_nofollow(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use fs4::fs_std::FileExt;
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, fstat, fsync, openat, statat};
    use std::io::{Read, Seek, SeekFrom, Write};

    let (parent, file_name) = split_parent_and_name(path)?;
    let dir_fd = open_or_create_dir_nofollow(parent)?;
    let fd = openat(
        &dir_fd,
        file_name,
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::from_raw_mode(0o600),
    )
    .map_err(|e| format!("cannot open '{}' for append: {e}", path.display()))?;

    let mut file = fs::File::from(fd);
    let pre_st = fstat(&file).map_err(|e| format!("fstat '{}': {e}", path.display()))?;
    if FileType::from_raw_mode(pre_st.st_mode) != FileType::RegularFile {
        return Err(format!(
            "target '{}' exists and is not a regular file",
            path.display()
        ));
    }
    file.lock_exclusive()
        .map_err(|e| format!("lock '{}': {e}", path.display()))?;
    let fd_st = fstat(&file).map_err(|e| format!("fstat '{}': {e}", path.display()))?;
    let path_st = statat(&dir_fd, file_name, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|e| format!("statat '{}': {e}", path.display()))?;
    let inode_ok = FileType::from_raw_mode(path_st.st_mode) == FileType::RegularFile
        && fd_st.st_dev == path_st.st_dev
        && fd_st.st_ino == path_st.st_ino;
    if !inode_ok {
        return Err(format!(
            "target '{}' inode changed while acquiring lock",
            path.display()
        ));
    }
    if fd_st.st_size > 0 {
        file.seek(SeekFrom::End(-1))
            .map_err(|e| format!("seek '{}': {e}", path.display()))?;
        let mut tail = [0u8; 1];
        file.read_exact(&mut tail)
            .map_err(|e| format!("read tail '{}': {e}", path.display()))?;
        if tail[0] != b'\n' {
            return Err(format!(
                "refusing append to '{}': existing JSONL lacks trailing newline",
                path.display()
            ));
        }
    }
    file.seek(SeekFrom::End(0))
        .map_err(|e| format!("seek EOF '{}': {e}", path.display()))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("cannot append '{}': {e}", path.display()))?;
    fsync(&dir_fd).map_err(|e| format!("cannot fsync parent dir '{}': {e}", parent.display()))?;
    Ok(())
}

pub(crate) fn save_cache_atomic(path: &Path, cache: &EnrichmentCache) -> Result<(), String> {
    write_file_atomic_nofollow(path, cache.to_jsonl().as_bytes())
}

pub(crate) fn validate_repo_or_exit(snap: &tb_app::VaultSnapshot, repo: Option<&str>) {
    if let Some(r) = repo
        && !snap.members.contains_key(r)
    {
        eprintln!("error: unknown --repo '{r}' in workspace");
        std::process::exit(2);
    }
}

pub(crate) struct ApplyPlanParams<'a> {
    pub(crate) store: &'a tb_fs_git::FsWorkspaceStore,
    pub(crate) snap: &'a tb_app::VaultSnapshot,
    pub(crate) cache: &'a EnrichmentCache,
    pub(crate) model: &'a str,
    pub(crate) prompt_version: &'a str,
    pub(crate) overwrite: bool,
    pub(crate) options: EnrichmentOptions<'a>,
    pub(crate) dry_run: bool,
}

pub(crate) fn execute_apply_plan(
    params: ApplyPlanParams<'_>,
) -> (EnrichmentApplyPlan, usize, Vec<String>) {
    let plan = build_enrichment_apply_plan_with_options(
        params.snap,
        params.cache,
        params.model,
        params.prompt_version,
        params.overwrite,
        params.options,
    );
    let mut written = 0usize;
    let mut write_errors = plan.errors.clone();
    if !params.dry_run && write_errors.is_empty() {
        for (target_repo, ops) in &plan.ops_by_repo {
            if ops.is_empty() {
                continue;
            }
            let msg = format!(
                "2brain: enrich {} note(s) ({}/{})",
                ops.len(),
                params.model,
                params.prompt_version
            );
            match params.store.commit_ingest_batch(target_repo, ops, &msg) {
                Ok(receipts) => written += receipts.len(),
                Err(err) => write_errors.push(format!("{target_repo}: {err}")),
            }
        }
    }
    (plan, written, write_errors)
}

pub(crate) struct EvalSuiteParams<'a> {
    pub(crate) snap: &'a tb_app::VaultSnapshot,
    pub(crate) cache: &'a EnrichmentCache,
    pub(crate) model: &'a str,
    pub(crate) prompt_version: &'a str,
    pub(crate) overwrite: bool,
    pub(crate) options: EnrichmentOptions<'a>,
    pub(crate) parsed_suite: &'a EvalSuite,
    pub(crate) top_k: usize,
    pub(crate) min_should_match: Option<usize>,
}

pub(crate) fn evaluate_enrich_suite(
    params: EvalSuiteParams<'_>,
) -> (
    usize,
    usize,
    ExperimentPolicy,
    Vec<PairedTaskOutcome>,
    ExperimentEvaluation,
) {
    let sim = build_simulated_enriched_index_with_options(
        params.snap,
        params.cache,
        params.model,
        params.prompt_version,
        params.overwrite,
        params.options,
    );
    let k = params.top_k;
    let mut outcomes = Vec::with_capacity(params.parsed_suite.tasks.len());
    for task in &params.parsed_suite.tasks {
        let base_hits = params.snap.search.query(
            &task.query,
            false,
            params.min_should_match,
            params.options.repo_filter,
            k,
        );
        let cand_hits = sim.index.query(
            &task.query,
            false,
            params.min_should_match,
            params.options.repo_filter,
            k,
        );
        let (b_ok, b_crit, b_rr, b_tok) = evaluate_search_hits(params.snap, task, &base_hits);
        let (c_ok, c_crit, c_rr, c_tok) = evaluate_search_hits(params.snap, task, &cand_hits);
        let b_replay = ranked_items(&base_hits);
        let c_replay = ranked_items(&cand_hits);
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
            baseline_ndcg: Some(tb_cognition::ndcg_at_k(&b_replay, &task.expected_paths, k)),
            candidate_ndcg: Some(tb_cognition::ndcg_at_k(&c_replay, &task.expected_paths, k)),
            baseline_tokens: b_tok,
            candidate_tokens: c_tok,
        });
    }

    let policy = ExperimentPolicy {
        experiment_id: params.parsed_suite.experiment_id.clone(),
        arm_name: format!("enrich:{}:{}", params.model, params.prompt_version),
        rollback_ref: params.parsed_suite.rollback_ref.clone(),
        min_tasks: params.parsed_suite.min_tasks,
        min_families: params.parsed_suite.min_families,
        min_utility_gain: params.parsed_suite.min_utility_gain,
        max_token_overhead_ratio: params.parsed_suite.max_token_overhead_ratio,
        min_null_z_score: None,
        reject_rank_regression: params.parsed_suite.reject_rank_regression,
        require_positive_lift: params.parsed_suite.require_positive_lift,
    };
    let evaluation = evaluate_paired_experiment(&policy, &outcomes, None);
    (
        sim.enriched_notes,
        sim.skipped_excluded,
        policy,
        outcomes,
        evaluation,
    )
}

fn ranked_items(hits: &[tb_search::SearchHit]) -> Vec<tb_cognition::ReplayRankedItem> {
    hits.iter()
        .map(|h| tb_cognition::ReplayRankedItem {
            locator: h.locator.clone(),
            score: h.score,
        })
        .collect()
}

pub(crate) fn load_suite_or_exit(suite: &Path) -> EvalSuite {
    let suite_raw = crate::read_regular_file_to_string_nofollow(
        suite,
        crate::MAX_CLI_JSON_BYTES,
        "enrichment suite",
    )
    .unwrap_or_else(|e| {
        eprintln!("error: {e}");
        std::process::exit(2);
    });
    serde_json::from_str(&suite_raw).unwrap_or_else(|e| {
        eprintln!("error parsing suite JSON: {e}");
        std::process::exit(2);
    })
}

struct PlanCmdArgs {
    workspace: PathBuf,
    cache: PathBuf,
    model: String,
    prompt_version: String,
    repo: Option<String>,
    exclude_prefix: Vec<String>,
    include_templates: bool,
    keywords_only: bool,
    only_missing: bool,
    out: Option<PathBuf>,
    as_json: bool,
}

struct HeuristicCmdArgs {
    workspace: PathBuf,
    cache: PathBuf,
    model: String,
    prompt_version: String,
    repo: Option<String>,
    exclude_prefix: Vec<String>,
    include_templates: bool,
    keywords_only: bool,
    only_missing: bool,
    as_json: bool,
}

struct ApplyCmdArgs {
    workspace: PathBuf,
    cache: PathBuf,
    model: String,
    prompt_version: String,
    repo: Option<String>,
    exclude_prefix: Vec<String>,
    include_templates: bool,
    keywords_only: bool,
    overwrite: bool,
    dry_run: bool,
    as_json: bool,
}

struct EvaluateCmdArgs {
    workspace: PathBuf,
    cache: PathBuf,
    model: String,
    prompt_version: String,
    repo: Option<String>,
    exclude_prefix: Vec<String>,
    include_templates: bool,
    keywords_only: bool,
    suite: PathBuf,
    top_k: usize,
    overwrite: bool,
    min_should_match: Option<usize>,
    as_json: bool,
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
        } => cmd_plan(PlanCmdArgs {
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
            as_json,
        }),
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
        } => cmd_heuristic(HeuristicCmdArgs {
            workspace,
            cache,
            model,
            prompt_version,
            repo,
            exclude_prefix,
            include_templates,
            keywords_only,
            only_missing,
            as_json,
        }),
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
        } => cmd_apply(ApplyCmdArgs {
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
            as_json,
        }),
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
        } => cmd_evaluate(EvaluateCmdArgs {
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
            as_json,
        }),
        #[cfg(feature = "gardener")]
        EnrichCommand::Llm {
            workspace,
            cache,
            policy,
            provider,
            endpoint,
            api_key_file,
            model,
            prompt_version,
            repo,
            exclude_prefix,
            include_templates,
            keywords_only,
            only_missing,
            concurrency,
            limit,
            suite,
            top_k,
            overwrite,
            apply,
            dry_run,
            json: as_json,
        } => {
            crate::enrich_llm::run_enrich_llm(crate::enrich_llm::EnrichLlmArgs {
                workspace,
                cache,
                policy,
                provider,
                endpoint,
                api_key_file,
                model,
                prompt_version,
                repo,
                exclude_prefix,
                include_templates,
                keywords_only,
                only_missing,
                concurrency,
                limit,
                suite,
                top_k,
                overwrite,
                apply,
                dry_run,
                as_json,
            });
        }
    }
}

fn cmd_plan(args: PlanCmdArgs) {
    let exclude_prefixes =
        resolve_exclude_prefixes_or_exit(&args.exclude_prefix, args.include_templates);
    let (_, snap) = load_workspace_or_exit(&args.workspace);
    validate_repo_or_exit(&snap, args.repo.as_deref());
    let loaded_cache = load_cache(&args.cache).unwrap_or_else(|e| {
        eprintln!("error: {e}");
        std::process::exit(1);
    });
    let report = plan_enrichment_with_options(
        &snap,
        &loaded_cache,
        &args.model,
        &args.prompt_version,
        args.only_missing,
        EnrichmentOptions {
            repo_filter: args.repo.as_deref(),
            exclude_prefixes: &exclude_prefixes,
            keywords_only: args.keywords_only,
        },
    );
    if let Some(out_path) = args.out {
        write_pending_plan_items(&out_path, &report.items);
    }
    if args.as_json {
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

fn write_pending_plan_items(out_path: &Path, items: &[tb_app::enrich::EnrichmentWorkItem]) {
    let mut buf = String::new();
    for item in items.iter().filter(|i| i.status == PlanStatus::Pending) {
        buf.push_str(&serde_json::to_string(item).expect("json"));
        buf.push('\n');
    }
    if let Err(err) = write_file_atomic_nofollow(out_path, buf.as_bytes()) {
        eprintln!("error writing '{}': {err}", out_path.display());
        std::process::exit(1);
    }
}

fn cmd_heuristic(args: HeuristicCmdArgs) {
    let exclude_prefixes =
        resolve_exclude_prefixes_or_exit(&args.exclude_prefix, args.include_templates);
    let (_, snap) = load_workspace_or_exit(&args.workspace);
    validate_repo_or_exit(&snap, args.repo.as_deref());
    let mut loaded_cache = load_cache(&args.cache).unwrap_or_else(|e| {
        eprintln!("error: {e}");
        std::process::exit(1);
    });
    let plan = plan_enrichment_with_options(
        &snap,
        &loaded_cache,
        &args.model,
        &args.prompt_version,
        args.only_missing,
        EnrichmentOptions {
            repo_filter: args.repo.as_deref(),
            exclude_prefixes: &exclude_prefixes,
            keywords_only: args.keywords_only,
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
        let search_questions = if args.keywords_only {
            Vec::new()
        } else {
            raw_questions
        };
        let mut rec = EnrichmentRecord {
            schema_version: ENRICH_CACHE_SCHEMA_VERSION.to_owned(),
            repo: item.repo.clone(),
            path: item.path.clone(),
            note_hash: item.note_hash.clone(),
            model: args.model.clone(),
            prompt_version: args.prompt_version.clone(),
            keywords,
            search_questions,
        };
        match rec.sanitize() {
            Ok(()) => {
                loaded_cache.insert(rec);
                generated += 1;
            }
            Err(err) => eprintln!(
                "warning: skipping invalid heuristic record for '{}/{}': {err}",
                item.repo, item.path
            ),
        }
    }
    if let Err(err) = save_cache_atomic(&args.cache, &loaded_cache) {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
    print_heuristic_summary(&args, &plan, generated, loaded_cache.len());
}

fn print_heuristic_summary(
    args: &HeuristicCmdArgs,
    plan: &tb_app::enrich::EnrichmentPlanReport,
    generated: usize,
    total_cache_entries: usize,
) {
    if args.as_json {
        let payload = json!({
            "cache": args.cache.display().to_string(),
            "model": args.model,
            "prompt_version": args.prompt_version,
            "generated": generated,
            "cache_hits": plan.cached_hits,
            "skipped_excluded": plan.skipped_excluded,
            "total_cache_entries": total_cache_entries,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).expect("json serialization")
        );
        return;
    }
    println!(
        "2brain enrich heuristic model={} prompt={} generated={} cached={} skipped_excluded={} total_entries={}",
        args.model,
        args.prompt_version,
        generated,
        plan.cached_hits,
        plan.skipped_excluded,
        total_cache_entries
    );
}

fn cmd_apply(args: ApplyCmdArgs) {
    let exclude_prefixes =
        resolve_exclude_prefixes_or_exit(&args.exclude_prefix, args.include_templates);
    let canonical = fs::canonicalize(&args.workspace).unwrap_or_else(|e| {
        eprintln!(
            "error resolving workspace '{}': {e}",
            args.workspace.display()
        );
        std::process::exit(1);
    });
    let (store, snap) = load_workspace_or_exit(&canonical);
    validate_repo_or_exit(&snap, args.repo.as_deref());
    let loaded_cache = load_cache(&args.cache).unwrap_or_else(|e| {
        eprintln!("error: {e}");
        std::process::exit(1);
    });
    let (plan, written, write_errors) = execute_apply_plan(ApplyPlanParams {
        store: &store,
        snap: &snap,
        cache: &loaded_cache,
        model: &args.model,
        prompt_version: &args.prompt_version,
        overwrite: args.overwrite,
        options: EnrichmentOptions {
            repo_filter: args.repo.as_deref(),
            exclude_prefixes: &exclude_prefixes,
            keywords_only: args.keywords_only,
        },
        dry_run: args.dry_run,
    });
    let ok = write_errors.is_empty();
    print_apply_summary(&args, &plan, written, &write_errors);
    if !ok {
        std::process::exit(1);
    }
}

fn print_apply_summary(
    args: &ApplyCmdArgs,
    plan: &EnrichmentApplyPlan,
    written: usize,
    write_errors: &[String],
) {
    if args.as_json {
        let payload = json!({
            "ok": write_errors.is_empty(),
            "dry_run": args.dry_run,
            "model": args.model,
            "prompt_version": args.prompt_version,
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
        return;
    }
    println!(
        "2brain enrich apply ({}) model={} prompt={} planned={} written={} skipped_missing_cache={} skipped_excluded={} errors={}",
        if args.dry_run { "dry-run" } else { "commit" },
        args.model,
        args.prompt_version,
        plan.planned_writes,
        written,
        plan.skipped_missing_cache,
        plan.skipped_excluded,
        write_errors.len()
    );
    for err in write_errors {
        eprintln!("  [error] {err}");
    }
}

fn cmd_evaluate(args: EvaluateCmdArgs) {
    if args.top_k == 0 {
        eprintln!("error: --top-k must be >= 1");
        std::process::exit(2);
    }
    let exclude_prefixes =
        resolve_exclude_prefixes_or_exit(&args.exclude_prefix, args.include_templates);
    let parsed_suite = load_suite_or_exit(&args.suite);
    let (_, snap) = load_workspace_or_exit(&args.workspace);
    validate_repo_or_exit(&snap, args.repo.as_deref());
    let loaded_cache = load_cache(&args.cache).unwrap_or_else(|e| {
        eprintln!("error: {e}");
        std::process::exit(1);
    });
    let (enriched_notes, skipped_excluded, policy, outcomes, evaluation) =
        evaluate_enrich_suite(EvalSuiteParams {
            snap: &snap,
            cache: &loaded_cache,
            model: &args.model,
            prompt_version: &args.prompt_version,
            overwrite: args.overwrite,
            options: EnrichmentOptions {
                repo_filter: args.repo.as_deref(),
                exclude_prefixes: &exclude_prefixes,
                keywords_only: args.keywords_only,
            },
            parsed_suite: &parsed_suite,
            top_k: args.top_k,
            min_should_match: args.min_should_match,
        });

    if args.as_json {
        let payload = json!({
            "enriched_notes_in_simulation": enriched_notes,
            "skipped_excluded": skipped_excluded,
            "policy": policy,
            "outcomes": outcomes,
            "evaluation": evaluation,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).expect("json serialization")
        );
        return;
    }
    println!(
        "2brain enrich evaluate arm='{}' enriched_notes={} skipped_excluded={} verdict={:?} tasks={} base_rate={:?} cand_rate={:?} gain={:?} base_mrr={:?} cand_mrr={:?}",
        evaluation.arm_name,
        enriched_notes,
        skipped_excluded,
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

pub(crate) fn load_workspace_or_exit(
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
