//! Onboarding workspace scaffolding (`2brain init <workspace>`).
//!
//! Creates an immediately-valid minimal 2brain workspace using zero-TOCTOU
//! component-by-component directory-descriptor confinement
//! (`rustix::fs::{openat, mkdirat, statat, renameat, renameat_with, ...}`).
//!
//! Security & integrity invariants:
//! - Validates `--name` strictly (`[a-z0-9][a-z0-9_-]*`, max 64 chars) and rejects empty paths
//!   with exit code `2`.
//! - Walks every path component from `/` or `.` with `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`
//!   (stripping trailing slashes), refusing symlinks in BOTH intermediate components and the
//!   final target directory, created subdirectories, or scaffold files (`SymlinkEscape`), even
//!   when `--force` is supplied.
//! - Fails closed (exit code `2`) if `workspace.yaml`, `.2brain/`, or any scaffold target file
//!   already exists unless `--force` is passed (never silently overwrites an existing vault).
//! - Even with `--force`, never touches `.git/` or `.2brain/engine/`.
//! - Clears inherited `GIT_*` override env vars (`GIT_DIR`, `GIT_WORK_TREE`, etc.) and
//!   preflights `git` availability before writing scaffold files so `fchdir`-pinned `git init`
//!   cannot be redirected outside the workspace and missing `git` never strands partial files.

use std::fs::File;
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use rustix::fs::{
    AtFlags, CWD, FileType, Mode, OFlags, RenameFlags, fstat, fsync, mkdirat, openat, renameat,
    renameat_with, statat, unlinkat,
};
use rustix::io::Errno;
use serde::Serialize;

pub const INIT_SCHEMA_VERSION: &str = "2brain.init/v1";
const MAX_SLUG_LEN: usize = 64;
const DIR_OPEN_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const GIT_OVERRIDE_ENV_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
];
static INIT_TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug)]
pub struct InitCliArgs {
    pub workspace: PathBuf,
    pub name: Option<String>,
    pub no_git: bool,
    pub force: bool,
    pub in_repo: bool,
    pub json: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct InitSummary {
    pub schema_version: String,
    pub workspace: String,
    pub member_slug: String,
    pub created_files: Vec<String>,
    pub git_initialized: bool,
    pub overwritten: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub in_repo: bool,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum InitError {
    InvalidArgument(String),
    AlreadyExists(String),
    SymlinkEscape(String),
    Io(String),
}

impl InitError {
    #[must_use]
    pub const fn exit_code(&self) -> i32 {
        match self {
            Self::InvalidArgument(_) | Self::AlreadyExists(_) => 2,
            Self::SymlinkEscape(_) | Self::Io(_) => 1,
        }
    }
}

impl std::fmt::Display for InitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidArgument(msg)
            | Self::AlreadyExists(msg)
            | Self::SymlinkEscape(msg)
            | Self::Io(msg) => f.write_str(msg),
        }
    }
}

/// Validate a member repository slug strictly: `[a-z0-9][a-z0-9_-]*`, max 64 chars.
#[must_use]
pub fn is_valid_member_slug(slug: &str) -> bool {
    let bytes = slug.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_SLUG_LEN {
        return false;
    }
    if !matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9') {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'))
}

/// Derive a valid member slug from a directory basename, falling back to `"vault"`.
#[must_use]
pub fn derive_member_slug(path: &Path) -> String {
    let raw = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let mut sanitized = String::with_capacity(raw.len().min(MAX_SLUG_LEN));
    let mut prev_dash = false;
    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() || lower == '_' {
            sanitized.push(lower);
            prev_dash = false;
        } else if !prev_dash && !sanitized.is_empty() {
            sanitized.push('-');
            prev_dash = true;
        }
    }
    let trimmed = sanitized
        .trim_start_matches(|c: char| !c.is_ascii_lowercase() && !c.is_ascii_digit())
        .trim_end_matches(['-', '_']);
    let truncated: String = trimmed.chars().take(MAX_SLUG_LEN).collect();
    let final_slug = truncated.trim_end_matches(['-', '_']);
    if is_valid_member_slug(final_slug) {
        final_slug.to_owned()
    } else {
        "vault".to_owned()
    }
}

/// Strip trailing slashes from a path (preserving `"/"`) so `O_NOFOLLOW` on Linux cannot
/// follow a trailing-slash symlink.
fn strip_trailing_slashes(path: &Path) -> PathBuf {
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() <= 1 {
        return path.to_path_buf();
    }
    let mut end = bytes.len();
    while end > 1 && bytes[end - 1] == b'/' {
        end -= 1;
    }
    PathBuf::from(std::ffi::OsStr::from_bytes(&bytes[..end]))
}

/// Classify `openat(..., O_DIRECTORY | O_NOFOLLOW)` failure, explicitly mapping both `ELOOP`
/// and symlink-backed `ENOTDIR` to `InitError::SymlinkEscape`.
fn map_dir_open_err(
    parent_fd: BorrowedFd<'_>,
    comp: &Path,
    label: &str,
    errno: Errno,
) -> InitError {
    if errno == Errno::LOOP {
        return InitError::SymlinkEscape(format!("refusing symlink directory '{label}'"));
    }
    if errno == Errno::NOTDIR {
        if let Ok(st) = statat(parent_fd, comp, AtFlags::SYMLINK_NOFOLLOW)
            && FileType::from_raw_mode(st.st_mode) == FileType::Symlink
        {
            return InitError::SymlinkEscape(format!("refusing symlink directory '{label}'"));
        }
        return InitError::Io(format!("'{label}' exists and is not a directory"));
    }
    InitError::Io(format!("cannot open directory '{label}': {errno}"))
}

/// Open or create the target workspace directory strictly component-by-component from `/` or `.`
/// with `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`, refusing symlinks in ANY intermediate
/// component as well as the final target directory.
fn open_or_create_workspace_root(target: &Path) -> Result<OwnedFd, InitError> {
    let cleaned = strip_trailing_slashes(target);

    // On macOS, OS-level `/tmp`, `/var`, and `/etc` are system symlinks into `/private/*`.
    // Rewrite only those standard root prefixes on macOS before strict component-by-component
    // `O_NOFOLLOW` traversal so user symlinks anywhere below them are still refused.
    #[cfg(target_os = "macos")]
    let walk_path = {
        if let Ok(rest) = cleaned.strip_prefix("/tmp") {
            Path::new("/private/tmp").join(rest)
        } else if let Ok(rest) = cleaned.strip_prefix("/var") {
            Path::new("/private/var").join(rest)
        } else if let Ok(rest) = cleaned.strip_prefix("/etc") {
            Path::new("/private/etc").join(rest)
        } else {
            cleaned.clone()
        }
    };
    #[cfg(not(target_os = "macos"))]
    let walk_path = cleaned.clone();

    let mut is_abs = false;
    let mut components: Vec<Component<'_>> = Vec::new();
    for comp in walk_path.components() {
        match comp {
            Component::RootDir => is_abs = true,
            Component::CurDir => {}
            Component::ParentDir | Component::Normal(_) => components.push(comp),
            Component::Prefix(_) => {
                return Err(InitError::InvalidArgument(format!(
                    "unsupported path prefix in '{}'",
                    target.display()
                )));
            }
        }
    }

    let anchor = if is_abs { "/" } else { "." };
    let mut cur_fd = openat(CWD, anchor, DIR_OPEN_FLAGS, Mode::empty())
        .map_err(|e| InitError::Io(format!("open anchor '{anchor}' (O_NOFOLLOW): {e}")))?;

    for comp in components {
        match comp {
            Component::ParentDir => {
                cur_fd = openat(&cur_fd, "..", DIR_OPEN_FLAGS, Mode::empty())
                    .map_err(|e| InitError::Io(format!("open parent directory '..': {e}")))?;
            }
            Component::Normal(seg) => {
                let seg_path = Path::new(seg);
                let seg_label = seg.to_string_lossy();
                match openat(&cur_fd, seg_path, DIR_OPEN_FLAGS, Mode::empty()) {
                    Ok(next) => {
                        let st = fstat(&next).map_err(|e| {
                            InitError::Io(format!("fstat directory '{seg_label}': {e}"))
                        })?;
                        if FileType::from_raw_mode(st.st_mode) != FileType::Directory {
                            return Err(InitError::Io(format!(
                                "'{seg_label}' exists and is not a directory"
                            )));
                        }
                        cur_fd = next;
                    }
                    Err(Errno::NOENT) => {
                        // Refuse dangling symlinks before attempting `mkdirat`.
                        if let Ok(st) = statat(&cur_fd, seg_path, AtFlags::SYMLINK_NOFOLLOW)
                            && FileType::from_raw_mode(st.st_mode) == FileType::Symlink
                        {
                            return Err(InitError::SymlinkEscape(format!(
                                "refusing dangling symlink component '{seg_label}'"
                            )));
                        }
                        match mkdirat(&cur_fd, seg_path, Mode::from_raw_mode(0o755)) {
                            Ok(()) | Err(Errno::EXIST) => {}
                            Err(e) => {
                                return Err(InitError::Io(format!(
                                    "mkdirat '{seg_label}' failed: {e}"
                                )));
                            }
                        }
                        let next = openat(&cur_fd, seg_path, DIR_OPEN_FLAGS, Mode::empty())
                            .map_err(|e| {
                                map_dir_open_err(cur_fd.as_fd(), seg_path, &seg_label, e)
                            })?;
                        let st = fstat(&next).map_err(|e| {
                            InitError::Io(format!("fstat directory '{seg_label}': {e}"))
                        })?;
                        if FileType::from_raw_mode(st.st_mode) != FileType::Directory {
                            return Err(InitError::Io(format!(
                                "'{seg_label}' exists and is not a directory"
                            )));
                        }
                        cur_fd = next;
                    }
                    Err(e) => {
                        return Err(map_dir_open_err(cur_fd.as_fd(), seg_path, &seg_label, e));
                    }
                }
            }
            _ => {}
        }
    }

    let st = fstat(&cur_fd)
        .map_err(|e| InitError::Io(format!("fstat workspace '{}': {e}", cleaned.display())))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::Directory {
        return Err(InitError::Io(format!(
            "target path '{}' is not a directory",
            cleaned.display()
        )));
    }
    Ok(cur_fd)
}

fn mkdir_and_open_subdir_nofollow(
    parent_fd: BorrowedFd<'_>,
    name: &str,
) -> Result<OwnedFd, InitError> {
    match mkdirat(parent_fd, name, Mode::from_raw_mode(0o755)) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(e) => {
            return Err(InitError::Io(format!("mkdirat '{name}' failed: {e}")));
        }
    }
    let fd = openat(parent_fd, name, DIR_OPEN_FLAGS, Mode::empty())
        .map_err(|e| map_dir_open_err(parent_fd, Path::new(name), name, e))?;
    let st = fstat(&fd).map_err(|e| InitError::Io(format!("fstat dir '{name}': {e}")))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::Directory {
        return Err(InitError::Io(format!("'{name}' is not a directory")));
    }
    Ok(fd)
}

fn check_leaf_nofollow(
    parent_fd: BorrowedFd<'_>,
    rel_display: &str,
    name: &str,
    force: bool,
) -> Result<bool, InitError> {
    match statat(parent_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => {
            let ftype = FileType::from_raw_mode(st.st_mode);
            if ftype == FileType::Symlink {
                return Err(InitError::SymlinkEscape(format!(
                    "refusing symlink file '{rel_display}'"
                )));
            }
            if ftype != FileType::RegularFile {
                return Err(InitError::Io(format!(
                    "'{rel_display}' exists and is not a regular file"
                )));
            }
            if !force {
                return Err(InitError::AlreadyExists(format!(
                    "refusing to overwrite existing file '{rel_display}'; pass --force to overwrite scaffold files"
                )));
            }
            Ok(true)
        }
        Err(Errno::NOENT) => Ok(false),
        Err(e) => Err(InitError::Io(format!("statat '{rel_display}': {e}"))),
    }
}

fn atomic_write_file_nofollow(
    parent_fd: BorrowedFd<'_>,
    rel_display: &str,
    name: &str,
    content: &[u8],
    force: bool,
) -> Result<bool, InitError> {
    let existed = check_leaf_nofollow(parent_fd, rel_display, name, force)?;
    let seq = INIT_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".{name}.tmp.{}.{seq}", std::process::id());

    let fd = openat(
        parent_fd,
        tmp_name.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o644),
    )
    .map_err(|e| InitError::Io(format!("create temp file for '{rel_display}': {e}")))?;

    let write_res = (|| -> Result<(), InitError> {
        let mut file = File::from(fd);
        file.write_all(content)
            .map_err(|e| InitError::Io(format!("write temp file for '{rel_display}': {e}")))?;
        file.sync_all()
            .map_err(|e| InitError::Io(format!("sync temp file for '{rel_display}': {e}")))?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = unlinkat(parent_fd, tmp_name.as_str(), AtFlags::empty());
        return Err(err);
    }

    // Re-verify target leaf immediately before publishing to guard against symlink swap.
    if let Err(err) = check_leaf_nofollow(parent_fd, rel_display, name, force) {
        let _ = unlinkat(parent_fd, tmp_name.as_str(), AtFlags::empty());
        return Err(err);
    }

    let publish_res = if force {
        renameat(parent_fd, tmp_name.as_str(), parent_fd, name)
            .map_err(|e| InitError::Io(format!("rename temp file into '{rel_display}': {e}")))
    } else {
        renameat_with(
            parent_fd,
            tmp_name.as_str(),
            parent_fd,
            name,
            RenameFlags::NOREPLACE,
        )
        .map_err(|e| {
            if e == Errno::EXIST {
                InitError::AlreadyExists(format!(
                    "refusing to overwrite existing file '{rel_display}'; pass --force to overwrite scaffold files"
                ))
            } else {
                InitError::Io(format!("rename temp file into '{rel_display}': {e}"))
            }
        })
    };

    if let Err(err) = publish_res {
        let _ = unlinkat(parent_fd, tmp_name.as_str(), AtFlags::empty());
        return Err(err);
    }

    let _ = fsync(parent_fd);
    Ok(existed)
}

fn render_workspace_yaml(slug: &str) -> String {
    format!(
        concat!(
            "version: 1\n",
            "members:\n",
            "  - name: \"{slug}\"\n",
            "    path: \".\"\n",
            "    role: \"primary\"\n",
            "search:\n",
            "  weights:\n",
            "    body: 1.0\n",
            "    description: 3.0\n",
            "    keywords: 2.2\n",
            "    search_questions: 1.4\n",
            "    title: 0.0\n",
            "  stemming: true\n",
            "  synonym_weight: 0.45\n",
        ),
        slug = slug
    )
}

const IGNORE_CONTENT: &str = ".git/\n.2brain/engine/\n*.tmp\n";

const NOTE_TYPE_YAML: &str = "\
fields:
  description: String
  tags?: String[]
  keywords?: String[]
  search_questions?: String[]
";

const DECISION_TYPE_YAML: &str = "\
extends: note
fields:
  status: \"[proposed, accepted, superseded]\"
";

fn render_index_md(slug: &str) -> String {
    format!(
        concat!(
            "---\n",
            "type: note\n",
            "description: \"Entry index for the {slug} knowledge graph linking the welcome guide and architecture decision.\"\n",
            "tags:\n",
            "  - index\n",
            "  - onboarding\n",
            "---\n",
            "\n",
            "# {slug} Knowledge Graph Index\n",
            "\n",
            "This index serves as the entry point for the `{slug}` typed Markdown vault.\n",
            "\n",
            "## Core Notes\n",
            "\n",
            "- [[welcome]] — quick orientation to schemas, wiki-links, and 2brain verification commands.\n",
            "- [[architecture-decision-example]] — sample typed architecture decision record using `type/decision.type.yaml`.\n",
        ),
        slug = slug
    )
}

const WELCOME_MD: &str = "\
---
type: note
description: Welcome guide explaining typed Markdown frontmatter, wiki-links, and 2brain doctor checks.
tags:
  - onboarding
  - guide
---

# Welcome to 2brain

Every note in this workspace is plain Markdown with validated YAML frontmatter (`type/*.type.yaml`) and bidirectional `[[wiki-links]]`.

## Next Steps

- Return to the vault entry map in [[index]].
- Review the starter decision record in [[architecture-decision-example]].
- Run `2brain doctor . --strict` and `2brain health .` after adding or editing notes.
";

const DECISION_EXAMPLE_MD: &str = "\
---
type: decision
status: accepted
description: Architecture decision adopting typed Markdown schemas and strict doctor checks for this vault.
tags:
  - architecture
  - decision
---

# Architecture Decision: Typed Markdown Schemas

## Context

Plain Markdown notes stay portable in Git, while `*.type.yaml` schemas keep frontmatter consistent and searchable.

## Decision

Store all knowledge notes in this workspace with explicit `type` and concise `description` fields, verified via `2brain doctor --strict`.

## Related

- Vault entry point: [[index]]
- Onboarding guide: [[welcome]]
";

fn git_clean_cmd() -> Command {
    let mut cmd = Command::new("git");
    for var in GIT_OVERRIDE_ENV_VARS {
        cmd.env_remove(var);
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "");
    cmd
}

fn preflight_git_available() -> Result<(), InitError> {
    let output = git_clean_cmd().arg("--version").output().map_err(|e| {
        InitError::Io(format!(
            "`git` is unavailable ({e}); install git or pass `--no-git`"
        ))
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(InitError::Io(format!(
            "`git --version` failed (status={:?}): {}; pass `--no-git` to skip git initialization",
            output.status.code(),
            stderr.trim()
        )));
    }
    Ok(())
}

fn run_git_init_in_dirfd(root_fd: &OwnedFd) -> Result<(), InitError> {
    let mut cmd = git_clean_cmd();
    cmd.args(["init", "-q"]);
    let raw_fd = root_fd.as_raw_fd();
    let pre_exec_cb = move || {
        // SAFETY: `raw_fd` is an open directory descriptor owned by `root_fd` across
        // `Command::output` and remains valid in the forked child prior to `execve`.
        let borrowed = unsafe { BorrowedFd::borrow_raw(raw_fd) };
        rustix::process::fchdir(borrowed).map_err(std::io::Error::from)
    };
    // SAFETY: `pre_exec_cb` executes only async-signal-safe `fchdir` before `execve`.
    unsafe {
        cmd.pre_exec(pre_exec_cb);
    }
    let output = cmd
        .output()
        .map_err(|e| InitError::Io(format!("failed to spawn `git init`: {e}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(InitError::Io(format!(
            "`git init` failed (status={:?}): {}",
            output.status.code(),
            stderr.trim()
        )));
    }
    Ok(())
}

const IN_REPO_GITIGNORE_CONTENT: &str = "engine/\ngardener-stage/\nresearch-stage/\n";

const IN_REPO_NOTE_TYPE_YAML: &str = "\
fields:
  description: String
  tags?: String[]
  keywords?: String[]
  search_questions?: String[]
  status?: \"[active, current, accepted, proposed, draft, review, aging, stale, deprecated, superseded, archived, rejected]\"
  freshness?: \"[fresh, aging, stale, durable, evergreen, permanent, transient, ephemeral, daily]\"
  family?: String
  module?: String
  path_globs?: String[]
";

const IN_REPO_FACT_TYPE_YAML: &str = "\
extends: note
fields:
  provenance?: String
  observed_at?: String
  valid_from?: String
  valid_to?: String
  code_refs?: code_ref*[]
";

const IN_REPO_DECISION_TYPE_YAML: &str = "\
extends: note
fields:
  status: \"[proposed, accepted, superseded, deprecated, archived, rejected]\"
  supersedes?: String[]
  conflicts_with?: String[]
";

const IN_REPO_PLAYBOOK_TYPE_YAML: &str = "\
extends: note
fields:
  applies_when?: String[]
";

fn render_in_repo_manifest_yaml(slug: &str) -> String {
    format!(
        concat!(
            "type: 2brain.repo\n",
            "name: \"{slug}\"\n",
            "memory_root: \".2brain/memory\"\n",
            "code_root: \".\"\n",
            "audit_only_paths:\n",
            "  - \"AGENTS.md\"\n",
            "  - \"CODING_STANDARDS.md\"\n",
            "  - \"REVIEW.md\"\n",
            "  - \"CLAUDE.md\"\n",
        ),
        slug = slug
    )
}

fn render_in_repo_memory_md(slug: &str) -> String {
    format!(
        concat!(
            "---\n",
            "type: note\n",
            "status: active\n",
            "freshness: durable\n",
            "description: \"Progressive-disclosure memory index for repository {slug} linking code-anchored facts, decisions, and playbooks.\"\n",
            "tags:\n",
            "  - memory-index\n",
            "  - onboarding\n",
            "---\n",
            "\n",
            "# {slug} Repository Memory\n",
            "\n",
            "Git-tracked repository memory scoped to `.2brain/memory/` (`spec/04`).\n",
            "\n",
            "## Index\n",
            "\n",
            "- [[facts/repository-memory-layout]] — topology, FPA serving rules, and strict doctor verification.\n",
        ),
        slug = slug
    )
}

const IN_REPO_LAYOUT_FACT_MD: &str = "\
---
type: fact
status: active
freshness: durable
family: repository-memory-layout
description: Repository memory lives under .2brain/memory with runtime engine state gitignored under .2brain/engine.
tags:
  - memory-layout
  - onboarding
---

# Repository Memory Layout

This repository stores versioned agent memory under `.2brain/memory/` while `.2brain/engine/` stays gitignored.

## Related

- Entry index: [[MEMORY]]
";

fn check_optional_dir_nofollow(parent_fd: BorrowedFd<'_>, name: &str) -> Result<bool, InitError> {
    match statat(parent_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => {
            let ftype = FileType::from_raw_mode(st.st_mode);
            if ftype == FileType::Symlink {
                return Err(InitError::SymlinkEscape(format!(
                    "refusing symlink directory '{name}'"
                )));
            }
            if ftype != FileType::Directory {
                return Err(InitError::Io(format!(
                    "'{name}' exists and is not a directory"
                )));
            }
            Ok(true)
        }
        Err(Errno::NOENT) => Ok(false),
        Err(e) => Err(InitError::Io(format!("statat '{name}': {e}"))),
    }
}

fn preflight_in_repo_memory_leaves(mem_fd: BorrowedFd<'_>, force: bool) -> Result<(), InitError> {
    let _ = check_leaf_nofollow(mem_fd, ".2brain/memory/MEMORY.md", "MEMORY.md", force)?;
    for sub in ["type", "facts", "decisions", "playbooks", "inbox"] {
        let _ = check_optional_dir_nofollow(mem_fd, sub)?;
    }
    if check_optional_dir_nofollow(mem_fd, "facts")? {
        let facts_fd = openat(mem_fd, "facts", DIR_OPEN_FLAGS, Mode::empty())
            .map_err(|e| map_dir_open_err(mem_fd, Path::new("facts"), "facts", e))?;
        let _ = check_leaf_nofollow(
            facts_fd.as_fd(),
            ".2brain/memory/facts/repository-memory-layout.md",
            "repository-memory-layout.md",
            force,
        )?;
    }
    if check_optional_dir_nofollow(mem_fd, "type")? {
        let type_fd = openat(mem_fd, "type", DIR_OPEN_FLAGS, Mode::empty())
            .map_err(|e| map_dir_open_err(mem_fd, Path::new("type"), "type", e))?;
        for &(rel, fname, _) in IN_REPO_TYPE_SPECS {
            let _ = check_leaf_nofollow(type_fd.as_fd(), rel, fname, force)?;
        }
    }
    Ok(())
}

fn preflight_in_repo_sentinels(
    root_fd: BorrowedFd<'_>,
    workspace: &Path,
    force: bool,
) -> Result<(), InitError> {
    if !check_optional_dir_nofollow(root_fd, ".2brain")? {
        return Ok(());
    }
    let dot2brain_fd = openat(root_fd, ".2brain", DIR_OPEN_FLAGS, Mode::empty())
        .map_err(|e| map_dir_open_err(root_fd, Path::new(".2brain"), ".2brain", e))?;
    let mut already_init = check_leaf_nofollow(
        dot2brain_fd.as_fd(),
        ".2brain/repo.yaml",
        "repo.yaml",
        force,
    )?;
    let _ = check_leaf_nofollow(
        dot2brain_fd.as_fd(),
        ".2brain/.gitignore",
        ".gitignore",
        force,
    )?;
    let _ = check_leaf_nofollow(dot2brain_fd.as_fd(), ".2brain/ignore", "ignore", force)?;
    if check_optional_dir_nofollow(dot2brain_fd.as_fd(), "memory")? {
        already_init = true;
        let mem_fd =
            openat(&dot2brain_fd, "memory", DIR_OPEN_FLAGS, Mode::empty()).map_err(|e| {
                map_dir_open_err(dot2brain_fd.as_fd(), Path::new("memory"), "memory", e)
            })?;
        preflight_in_repo_memory_leaves(mem_fd.as_fd(), force)?;
    }
    if already_init && !force {
        return Err(InitError::AlreadyExists(format!(
            "repository '{}' already has `.2brain/repo.yaml` or `.2brain/memory/`; pass --force to overwrite scaffold files",
            workspace.display()
        )));
    }
    Ok(())
}

struct InRepoScaffoldDirs {
    dot2brain: OwnedFd,
    memory: OwnedFd,
    types: OwnedFd,
    facts: OwnedFd,
}

fn open_in_repo_scaffold_dirs(root_fd: BorrowedFd<'_>) -> Result<InRepoScaffoldDirs, InitError> {
    let dot2brain = mkdir_and_open_subdir_nofollow(root_fd, ".2brain")?;
    let memory = mkdir_and_open_subdir_nofollow(dot2brain.as_fd(), "memory")?;
    let types = mkdir_and_open_subdir_nofollow(memory.as_fd(), "type")?;
    let facts = mkdir_and_open_subdir_nofollow(memory.as_fd(), "facts")?;
    for extra in ["decisions", "playbooks", "inbox"] {
        let _ = mkdir_and_open_subdir_nofollow(memory.as_fd(), extra)?;
    }
    Ok(InRepoScaffoldDirs {
        dot2brain,
        memory,
        types,
        facts,
    })
}

const IN_REPO_TYPE_SPECS: &[(&str, &str, &[u8])] = &[
    (
        ".2brain/memory/type/decision.type.yaml",
        "decision.type.yaml",
        IN_REPO_DECISION_TYPE_YAML.as_bytes(),
    ),
    (
        ".2brain/memory/type/fact.type.yaml",
        "fact.type.yaml",
        IN_REPO_FACT_TYPE_YAML.as_bytes(),
    ),
    (
        ".2brain/memory/type/note.type.yaml",
        "note.type.yaml",
        IN_REPO_NOTE_TYPE_YAML.as_bytes(),
    ),
    (
        ".2brain/memory/type/playbook.type.yaml",
        "playbook.type.yaml",
        IN_REPO_PLAYBOOK_TYPE_YAML.as_bytes(),
    ),
];

fn write_in_repo_scaffold(
    root_fd: BorrowedFd<'_>,
    member_slug: &str,
    force: bool,
) -> Result<(Vec<String>, bool), InitError> {
    let repo_yaml = render_in_repo_manifest_yaml(member_slug);
    let memory_md = render_in_repo_memory_md(member_slug);
    let d = open_in_repo_scaffold_dirs(root_fd)?;
    let (b, m, f, t) = (
        d.dot2brain.as_fd(),
        d.memory.as_fd(),
        d.facts.as_fd(),
        d.types.as_fd(),
    );
    let mut specs: Vec<(&str, BorrowedFd<'_>, &str, &[u8])> = vec![
        (
            ".2brain/.gitignore",
            b,
            ".gitignore",
            IN_REPO_GITIGNORE_CONTENT.as_bytes(),
        ),
        (".2brain/ignore", b, "ignore", IGNORE_CONTENT.as_bytes()),
        (
            ".2brain/memory/MEMORY.md",
            m,
            "MEMORY.md",
            memory_md.as_bytes(),
        ),
        (
            ".2brain/memory/facts/repository-memory-layout.md",
            f,
            "repository-memory-layout.md",
            IN_REPO_LAYOUT_FACT_MD.as_bytes(),
        ),
        (".2brain/repo.yaml", b, "repo.yaml", repo_yaml.as_bytes()),
    ];
    for &(rel, fname, content) in IN_REPO_TYPE_SPECS {
        specs.push((rel, t, fname, content));
    }
    specs.sort_by_key(|&(rel, _, _, _)| rel);
    for &(rel, parent_fd, fname, _) in &specs {
        let _ = check_leaf_nofollow(parent_fd, rel, fname, force)?;
    }
    let mut created_files = Vec::with_capacity(specs.len());
    let mut overwritten = false;
    for &(rel, parent_fd, fname, content) in &specs {
        if atomic_write_file_nofollow(parent_fd, rel, fname, content, force)? {
            overwritten = true;
        }
        created_files.push(rel.to_owned());
    }
    let _ = fsync(root_fd);
    Ok((created_files, overwritten))
}

fn init_in_repo_workspace(
    args: &InitCliArgs,
    root_fd: OwnedFd,
    display_workspace: String,
    member_slug: String,
) -> Result<InitSummary, InitError> {
    preflight_in_repo_sentinels(root_fd.as_fd(), &args.workspace, args.force)?;
    let git_already_exists = match statat(&root_fd, ".git", AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::Symlink => {
            return Err(InitError::SymlinkEscape(
                "refusing symlink '.git'".to_owned(),
            ));
        }
        Ok(_) => true,
        Err(Errno::NOENT) => false,
        Err(e) => return Err(InitError::Io(format!("statat '.git': {e}"))),
    };
    let will_run_git_init = !args.no_git && !git_already_exists;
    if will_run_git_init {
        preflight_git_available()?;
    }

    let (created_files, overwritten) =
        write_in_repo_scaffold(root_fd.as_fd(), &member_slug, args.force)?;
    let git_initialized = if will_run_git_init {
        run_git_init_in_dirfd(&root_fd)?;
        true
    } else {
        false
    };

    Ok(InitSummary {
        schema_version: INIT_SCHEMA_VERSION.to_owned(),
        workspace: display_workspace,
        member_slug,
        created_files,
        git_initialized,
        overwritten,
        in_repo: true,
    })
}

fn resolve_member_slug(args: &InitCliArgs, cleaned: &Path) -> Result<String, InitError> {
    match args.name.as_deref() {
        Some(raw) => {
            if !is_valid_member_slug(raw) {
                return Err(InitError::InvalidArgument(format!(
                    "invalid --name slug '{raw}' (expected [a-z0-9][a-z0-9_-]*, max {MAX_SLUG_LEN} chars)"
                )));
            }
            Ok(raw.to_owned())
        }
        None => {
            let derived = derive_member_slug(cleaned);
            if derived == "vault"
                && (cleaned == Path::new(".") || cleaned == Path::new("./"))
                && let Ok(cwd) = std::env::current_dir()
            {
                Ok(derive_member_slug(&cwd))
            } else {
                Ok(derived)
            }
        }
    }
}

/// Core `2brain init` logic returning a structured [`InitSummary`] or typed [`InitError`].
pub fn init_workspace(args: &InitCliArgs) -> Result<InitSummary, InitError> {
    if args.workspace.as_os_str().is_empty()
        || args.workspace.to_str().is_some_and(|s| s.trim().is_empty())
    {
        return Err(InitError::InvalidArgument(
            "workspace path must not be empty".to_owned(),
        ));
    }

    let cleaned = strip_trailing_slashes(&args.workspace);
    let member_slug = resolve_member_slug(args, &cleaned)?;

    // Walk/create workspace root component-by-component with strict `O_NOFOLLOW`.
    let root_fd = open_or_create_workspace_root(&args.workspace)?;

    // Compute canonical display path BEFORE any file writes so no post-effect re-open is needed.
    let display_workspace = std::fs::canonicalize(&cleaned)
        .unwrap_or_else(|_| cleaned.clone())
        .display()
        .to_string();

    if args.in_repo {
        return init_in_repo_workspace(args, root_fd, display_workspace, member_slug);
    }

    // Check existing vault sentinels (`workspace.yaml` and `.2brain/`) BEFORE writing anything.
    let mut existing_vault_sentinel = false;
    match statat(&root_fd, "workspace.yaml", AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => {
            let ftype = FileType::from_raw_mode(st.st_mode);
            if ftype == FileType::Symlink {
                return Err(InitError::SymlinkEscape(
                    "refusing symlink 'workspace.yaml'".to_owned(),
                ));
            }
            if ftype != FileType::RegularFile {
                return Err(InitError::Io(
                    "'workspace.yaml' exists and is not a regular file".to_owned(),
                ));
            }
            existing_vault_sentinel = true;
        }
        Err(Errno::NOENT) => {}
        Err(e) => return Err(InitError::Io(format!("statat 'workspace.yaml': {e}"))),
    }

    match statat(&root_fd, ".2brain", AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => {
            let ftype = FileType::from_raw_mode(st.st_mode);
            if ftype == FileType::Symlink {
                return Err(InitError::SymlinkEscape(
                    "refusing symlink '.2brain'".to_owned(),
                ));
            }
            if ftype != FileType::Directory {
                return Err(InitError::Io(
                    "'.2brain' exists and is not a directory".to_owned(),
                ));
            }
            existing_vault_sentinel = true;
        }
        Err(Errno::NOENT) => {}
        Err(e) => return Err(InitError::Io(format!("statat '.2brain': {e}"))),
    }

    if existing_vault_sentinel && !args.force {
        return Err(InitError::AlreadyExists(format!(
            "workspace '{}' already initialized (`workspace.yaml` or `.2brain/` exists); pass --force to overwrite scaffold files",
            args.workspace.display()
        )));
    }

    // Preflight all target directories and files (and `.git` if applicable) so a symlink anywhere
    // fails closed BEFORE any partial scaffold write occurs.
    for dir_name in [".2brain", "type", "notes"] {
        match statat(&root_fd, dir_name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => {
                let ftype = FileType::from_raw_mode(st.st_mode);
                if ftype == FileType::Symlink {
                    return Err(InitError::SymlinkEscape(format!(
                        "refusing symlink directory '{dir_name}'"
                    )));
                }
                if ftype != FileType::Directory {
                    return Err(InitError::Io(format!(
                        "'{dir_name}' exists and is not a directory"
                    )));
                }
            }
            Err(Errno::NOENT) => {}
            Err(e) => return Err(InitError::Io(format!("statat '{dir_name}': {e}"))),
        }
    }

    let git_already_exists = match statat(&root_fd, ".git", AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => {
            if FileType::from_raw_mode(st.st_mode) == FileType::Symlink {
                return Err(InitError::SymlinkEscape(
                    "refusing symlink '.git'".to_owned(),
                ));
            }
            true
        }
        Err(Errno::NOENT) => false,
        Err(e) => return Err(InitError::Io(format!("statat '.git': {e}"))),
    };

    let ws_yaml = render_workspace_yaml(&member_slug);
    let index_md = render_index_md(&member_slug);

    let files_spec: [(&str, Option<&str>, &str, &[u8]); 7] = [
        (
            ".2brain/ignore",
            Some(".2brain"),
            "ignore",
            IGNORE_CONTENT.as_bytes(),
        ),
        ("index.md", None, "index.md", index_md.as_bytes()),
        (
            "notes/architecture-decision-example.md",
            Some("notes"),
            "architecture-decision-example.md",
            DECISION_EXAMPLE_MD.as_bytes(),
        ),
        (
            "notes/welcome.md",
            Some("notes"),
            "welcome.md",
            WELCOME_MD.as_bytes(),
        ),
        (
            "type/decision.type.yaml",
            Some("type"),
            "decision.type.yaml",
            DECISION_TYPE_YAML.as_bytes(),
        ),
        (
            "type/note.type.yaml",
            Some("type"),
            "note.type.yaml",
            NOTE_TYPE_YAML.as_bytes(),
        ),
        ("workspace.yaml", None, "workspace.yaml", ws_yaml.as_bytes()),
    ];

    // Preflight existing files inside existing subdirectories before mutating anything.
    for &(rel, subdir_opt, fname, _) in &files_spec {
        match subdir_opt {
            None => {
                let _ = check_leaf_nofollow(root_fd.as_fd(), rel, fname, args.force)?;
            }
            Some(subdir) => match openat(&root_fd, subdir, DIR_OPEN_FLAGS, Mode::empty()) {
                Ok(sub_fd) => {
                    let _ = check_leaf_nofollow(sub_fd.as_fd(), rel, fname, args.force)?;
                }
                Err(Errno::NOENT) => {}
                Err(e) => {
                    return Err(map_dir_open_err(
                        root_fd.as_fd(),
                        Path::new(subdir),
                        subdir,
                        e,
                    ));
                }
            },
        }
    }

    // Preflight `git` BEFORE writing any scaffold files so missing `git` never strands a partial
    // scaffold (`workspace.yaml` / `.2brain/`) that would block retries without `--force`.
    let will_run_git_init = !args.no_git && !git_already_exists;
    if will_run_git_init {
        preflight_git_available()?;
    }

    // Create/open subdirectories strictly via `root_fd` + `O_NOFOLLOW`.
    let dot2brain_fd = mkdir_and_open_subdir_nofollow(root_fd.as_fd(), ".2brain")?;
    let type_fd = mkdir_and_open_subdir_nofollow(root_fd.as_fd(), "type")?;
    let notes_fd = mkdir_and_open_subdir_nofollow(root_fd.as_fd(), "notes")?;

    let mut created_files = Vec::with_capacity(files_spec.len());
    let mut overwritten = false;

    for &(rel, subdir_opt, fname, content) in &files_spec {
        let parent_fd = match subdir_opt {
            None => root_fd.as_fd(),
            Some(".2brain") => dot2brain_fd.as_fd(),
            Some("type") => type_fd.as_fd(),
            Some("notes") => notes_fd.as_fd(),
            Some(other) => {
                return Err(InitError::Io(format!("unexpected scaffold dir '{other}'")));
            }
        };
        let existed = atomic_write_file_nofollow(parent_fd, rel, fname, content, args.force)?;
        if existed {
            overwritten = true;
        }
        created_files.push(rel.to_owned());
    }
    let _ = fsync(&root_fd);

    // Initialize Git repository pinned to `root_fd` with inherited `GIT_*` overrides cleared.
    let git_initialized = if will_run_git_init {
        run_git_init_in_dirfd(&root_fd)?;
        true
    } else {
        false
    };

    Ok(InitSummary {
        schema_version: INIT_SCHEMA_VERSION.to_owned(),
        workspace: display_workspace,
        member_slug,
        created_files,
        git_initialized,
        overwritten,
        in_repo: false,
    })
}

/// CLI entrypoint for `2brain init`, returning the POSIX exit code (`0`, `1`, or `2`).
pub fn run_init(args: &InitCliArgs) -> i32 {
    match init_workspace(args) {
        Ok(summary) => {
            if args.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&summary).expect("json serialization")
                );
            } else {
                println!(
                    "Initialized 2brain workspace '{}' (member: {}, files: {}, git: {})",
                    summary.workspace,
                    summary.member_slug,
                    summary.created_files.len(),
                    if summary.git_initialized {
                        "initialized"
                    } else if args.no_git {
                        "skipped (--no-git)"
                    } else {
                        "existing"
                    }
                );
                println!("Next: 2brain doctor {} --strict", summary.workspace);
            }
            0
        }
        Err(err) => {
            eprintln!("error: {err}");
            err.exit_code()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn slug_validation_and_derivation_enforce_strict_grammar() {
        assert!(is_valid_member_slug("vault"));
        assert!(is_valid_member_slug("my-vault_01"));
        assert!(is_valid_member_slug("2026"));
        assert!(is_valid_member_slug("true"));
        assert!(is_valid_member_slug("a"));
        assert!(is_valid_member_slug(&"a".repeat(64)));

        assert!(!is_valid_member_slug(""));
        assert!(!is_valid_member_slug(&"a".repeat(65)));
        assert!(!is_valid_member_slug("../evil"));
        assert!(!is_valid_member_slug("MyVault"));
        assert!(!is_valid_member_slug("-leading-dash"));
        assert!(!is_valid_member_slug("_leading_underscore"));
        assert!(!is_valid_member_slug("has space"));
        assert!(!is_valid_member_slug("has/slash"));

        assert_eq!(
            derive_member_slug(Path::new("/tmp/My Cool Vault!")),
            "my-cool-vault"
        );
        assert_eq!(derive_member_slug(Path::new("/tmp/foo---bar")), "foo-bar");
        assert_eq!(derive_member_slug(Path::new("/tmp/---")), "vault");
        assert_eq!(
            derive_member_slug(Path::new("/tmp/2026_notes")),
            "2026_notes"
        );
        assert_eq!(derive_member_slug(Path::new("")), "vault");
    }

    #[test]
    fn init_workspace_renders_valid_yaml_indentation_and_quoted_numeric_keyword_slugs() {
        let tmp = tempfile::tempdir().unwrap();
        for slug in ["custom-slug", "2026", "true"] {
            let ws = tmp.path().join(format!("dir-for-{slug}"));
            let summary = init_workspace(&InitCliArgs {
                workspace: ws.clone(),
                name: Some(slug.to_owned()),
                no_git: true,
                force: false,
                in_repo: false,
                json: true,
            })
            .expect("init must succeed");
            assert_eq!(summary.member_slug, slug);

            let ws_yaml = fs::read_to_string(ws.join("workspace.yaml")).unwrap();
            assert!(
                ws_yaml.contains(&format!(
                    "  - name: \"{slug}\"\n    path: \".\"\n    role: \"primary\""
                )),
                "workspace.yaml must preserve nested YAML indentation and quoted slug:\n{ws_yaml}"
            );
            assert!(
                ws_yaml.contains("search:\n  weights:\n    body: 1.0\n"),
                "workspace.yaml must preserve nested search.weights indentation:\n{ws_yaml}"
            );
            let index_md = fs::read_to_string(ws.join("index.md")).unwrap();
            assert!(
                index_md.contains("tags:\n  - index\n  - onboarding\n"),
                "index.md must preserve tags list indentation:\n{index_md}"
            );

            // Live `tb_fs_git::load_snapshot` must load exact `--name` member (NOT directory basename)
            // and parse `workspace.yaml` with 0 diagnostics and active `search:` weights.
            let (_store, snap) = tb_fs_git::load_snapshot(&ws).expect("load_snapshot must succeed");
            assert!(
                snap.diagnostics.is_empty(),
                "expected 0 diagnostics for slug '{slug}', got: {:?}",
                snap.diagnostics
            );
            assert!(
                snap.members.contains_key(slug),
                "expected member '{slug}' in snap.members, got: {:?}",
                snap.members.keys().collect::<Vec<_>>()
            );
            assert_eq!(snap.files.len(), 3);
            for loc in snap.files.keys() {
                assert_eq!(
                    loc.repo, slug,
                    "note locator repo must equal configured slug '{slug}', got '{}'",
                    loc.repo
                );
            }
            assert!((snap.search.weights().description - 3.0).abs() < 1e-9);
            assert!((snap.search.weights().keywords - 2.2).abs() < 1e-9);
        }
    }

    fn test_init_args(
        workspace: PathBuf,
        name: Option<&str>,
        no_git: bool,
        force: bool,
    ) -> InitCliArgs {
        InitCliArgs {
            workspace,
            name: name.map(str::to_owned),
            no_git,
            force,
            in_repo: false,
            json: true,
        }
    }

    #[test]
    fn init_workspace_creates_valid_vault_refuses_overwrite_and_rejects_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("my-vault");

        let summary = init_workspace(&test_init_args(ws.clone(), None, false, false))
            .expect("fresh init must succeed");

        assert_eq!(summary.schema_version, INIT_SCHEMA_VERSION);
        assert_eq!(summary.member_slug, "my-vault");
        assert_eq!(summary.created_files.len(), 7);
        assert!(summary.git_initialized);
        assert!(!summary.overwritten);
        assert!(ws.join(".git").is_dir());

        // Add a sentinel inside `.2brain/engine/` to verify `--force` never touches it.
        fs::create_dir_all(ws.join(".2brain/engine")).unwrap();
        fs::write(ws.join(".2brain/engine/keep.txt"), "do-not-touch").unwrap();

        // Re-running without `--force` fails closed with exit code 2 and leaves files untouched.
        let orig_index = fs::read_to_string(ws.join("index.md")).unwrap();
        fs::write(ws.join("index.md"), format!("{orig_index}\nCustom line.\n")).unwrap();
        let err = init_workspace(&test_init_args(ws.clone(), None, false, false))
            .expect_err("re-init without --force must fail closed");
        assert_eq!(err.exit_code(), 2);
        assert!(
            fs::read_to_string(ws.join("index.md"))
                .unwrap()
                .contains("Custom line."),
            "failed re-init must not modify existing files"
        );

        // Re-running with `--force` succeeds, reports `overwritten: true`, preserves `.git/` & `.2brain/engine/`.
        let forced = init_workspace(&test_init_args(
            ws.clone(),
            Some("custom_slug"),
            false,
            true,
        ))
        .expect("--force init must succeed");
        assert_eq!(forced.member_slug, "custom_slug");
        assert!(!forced.git_initialized);
        assert!(forced.overwritten);
        assert_eq!(
            fs::read_to_string(ws.join(".2brain/engine/keep.txt")).unwrap(),
            "do-not-touch"
        );

        // Symlinked `workspace.yaml` fails closed even with `--force`.
        let outside = tmp.path().join("outside.yaml");
        fs::write(&outside, "version: 1\n").unwrap();
        fs::remove_file(ws.join("workspace.yaml")).unwrap();
        symlink(&outside, ws.join("workspace.yaml")).unwrap();
        let sym_file_err = init_workspace(&test_init_args(ws.clone(), None, true, true))
            .expect_err("symlinked workspace.yaml must fail closed even with --force");
        assert!(matches!(sym_file_err, InitError::SymlinkEscape(_)));

        // Symlinked target workspace directory fails closed (even with trailing slash).
        let real_dir = tmp.path().join("real-dir");
        fs::create_dir_all(&real_dir).unwrap();
        let sym_dir = tmp.path().join("sym-dir");
        symlink(&real_dir, &sym_dir).unwrap();
        let sym_dir_err = init_workspace(&test_init_args(
            PathBuf::from(format!("{}/", sym_dir.display())),
            None,
            true,
            false,
        ))
        .expect_err("symlinked target directory must fail closed");
        assert!(matches!(sym_dir_err, InitError::SymlinkEscape(_)));

        // B2: Intermediate symlink components MUST fail closed with 0 files created outside.
        let outside_dir = tmp.path().join("outside-tree");
        let existing_sub = outside_dir.join("existing_sub");
        fs::create_dir_all(&existing_sub).unwrap();
        let sym_mid = tmp.path().join("sym_mid");
        symlink(&outside_dir, &sym_mid).unwrap();

        let mid_existing_err = init_workspace(&test_init_args(
            sym_mid.join("existing_sub"),
            None,
            true,
            false,
        ))
        .expect_err("intermediate symlink sym_mid/existing_sub must fail closed");
        assert!(matches!(mid_existing_err, InitError::SymlinkEscape(_)));
        assert!(fs::read_dir(&existing_sub).unwrap().next().is_none());

        let mid_child_err = init_workspace(&test_init_args(
            sym_mid.join("existing_sub").join("new_child"),
            None,
            true,
            false,
        ))
        .expect_err("intermediate symlink sym_mid/existing_sub/new_child must fail closed");
        assert!(matches!(mid_child_err, InitError::SymlinkEscape(_)));
        assert!(!existing_sub.join("new_child").exists());

        // Empty workspace path & invalid `--name` slugs fail closed with exit code 2.
        for bad_name in ["", "../evil", "UPPER", "-dash"] {
            let e = init_workspace(&test_init_args(
                tmp.path().join("fresh-bad"),
                Some(bad_name),
                true,
                false,
            ))
            .expect_err("invalid slug must fail closed");
            assert_eq!(e.exit_code(), 2);
        }
        let empty_err = init_workspace(&test_init_args(PathBuf::from(""), None, true, false))
            .expect_err("empty workspace path must fail closed");
        assert_eq!(empty_err.exit_code(), 2);
    }

    fn setup_existing_git_repo(tmp: &tempfile::TempDir) -> PathBuf {
        let repo = tmp.path().join("my-service");
        fs::create_dir_all(&repo).unwrap();
        assert!(
            git_clean_cmd()
                .arg("-C")
                .arg(&repo)
                .args(["init", "-q"])
                .status()
                .unwrap()
                .success()
        );
        fs::write(repo.join("README.md"), "# My Service\nOriginal README.\n").unwrap();
        fs::write(repo.join("AGENTS.md"), "# Human Agent Policy\n").unwrap();
        fs::write(repo.join(".gitignore"), "target/\n").unwrap();
        repo
    }

    fn assert_existing_repo_files_preserved(repo: &Path) {
        let readme = fs::read_to_string(repo.join("README.md")).unwrap();
        let agents = fs::read_to_string(repo.join("AGENTS.md")).unwrap();
        let gitignore = fs::read_to_string(repo.join(".gitignore")).unwrap();
        assert_eq!(readme, "# My Service\nOriginal README.\n");
        assert_eq!(agents, "# Human Agent Policy\n");
        assert_eq!(gitignore, "target/\n");
    }

    #[test]
    fn init_in_repo_preserves_existing_repo_files_and_refuses_duplicate() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = setup_existing_git_repo(&tmp);
        let summary = init_workspace(&InitCliArgs {
            workspace: repo.clone(),
            name: None,
            no_git: false,
            force: false,
            in_repo: true,
            json: true,
        })
        .expect("init --in-repo must succeed on existing git repo");

        assert!(summary.in_repo && !summary.git_initialized && !summary.overwritten);
        assert_eq!(summary.member_slug, "my-service");
        assert_existing_repo_files_preserved(&repo);

        let dot_gitignore = fs::read_to_string(repo.join(".2brain/.gitignore")).unwrap();
        assert!(!repo.join("workspace.yaml").exists());
        assert!(dot_gitignore.contains("engine/"));

        let dup = init_workspace(&InitCliArgs {
            workspace: repo,
            name: None,
            no_git: true,
            force: false,
            in_repo: true,
            json: true,
        })
        .expect_err("re-init --in-repo without --force must fail closed");
        assert_eq!(dup.exit_code(), 2);
    }

    #[test]
    fn init_in_repo_loads_memory_root_and_passes_strict_doctor() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = setup_existing_git_repo(&tmp);
        init_workspace(&InitCliArgs {
            workspace: repo.clone(),
            name: None,
            no_git: true,
            force: false,
            in_repo: true,
            json: true,
        })
        .expect("init --in-repo must succeed");

        let (store, snap) = tb_fs_git::load_snapshot(&repo).expect("load in-repo snapshot");
        assert_eq!(snap.files.len(), 2, "only .2brain/memory notes indexed");
        assert!(snap.diagnostics.is_empty(), "diags: {:?}", snap.diagnostics);
        assert_eq!(
            snap.member_paths_for("my-service").note_root_rel.as_deref(),
            Some(".2brain/memory")
        );

        let doc_out = tb_app::run_workspace_doctor(
            &store,
            &snap,
            &tb_app::DoctorOptions {
                strict: true,
                ..tb_app::DoctorOptions::default()
            },
            Vec::new(),
        )
        .expect("doctor must run cleanly");
        assert_eq!(doc_out.report.summary.errored, 0, "doctor: {doc_out:?}");
        assert_eq!(doc_out.report.summary.warned, 0, "doctor: {doc_out:?}");
    }
}
