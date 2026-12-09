//! Isolated `git worktree` rehearsal, strict doctor gate, `write.lock` CAS/absence check,
//! and compensating rollback shared by `--features gardener` and `--features research`.

use std::collections::BTreeMap;
#[cfg(any(feature = "gardener", feature = "research"))]
use std::collections::BTreeSet;
use std::fs;
#[cfg(feature = "gardener")]
use std::io::Read;
use std::io::Write;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::fs::{
    AtFlags, FileType, Mode, OFlags, fsync, mkdir, mkdirat, open, openat, renameat, statat,
    unlinkat,
};
use rustix::io::Errno;
use tb_app::VaultSnapshot;
use tb_app::doctor::{DoctorOptions, run_workspace_doctor};
#[cfg(any(feature = "gardener", feature = "research"))]
use tb_app::overlay::{OverlaySpec, evaluate_overlay};
use tb_contracts::Locator;
use tb_fs_git::FsWorkspaceStore;
use tb_syntax::parse_document;

const GIT_OVERRIDE_ENV_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
];

static ATOMIC_SEQ: AtomicU64 = AtomicU64::new(1);

#[cfg(feature = "gardener")]
pub(crate) struct PlannedPromotion {
    pub(crate) src_loc: Locator,
    pub(crate) dst_loc: Locator,
    pub(crate) new_content: String,
    pub(crate) stem: String,
    pub(crate) description: String,
    pub(crate) topics: Vec<String>,
}

#[cfg(feature = "gardener")]
pub(crate) struct RehearsalApplyContext<'a> {
    pub(crate) canonical_ws: &'a Path,
    pub(crate) repo_root: &'a Path,
    pub(crate) git_toplevel: &'a Path,
    pub(crate) member_prefix: &'a str,
    pub(crate) target_repo: &'a str,
    pub(crate) store: &'a FsWorkspaceStore,
    pub(crate) snap: &'a VaultSnapshot,
    pub(crate) promotions: &'a [PlannedPromotion],
    pub(crate) moc_updates: &'a [(Locator, String)],
}

#[cfg(feature = "research")]
pub(crate) struct RehearsalCreateContext<'a> {
    pub(crate) canonical_ws: &'a Path,
    pub(crate) repo_root: &'a Path,
    pub(crate) git_toplevel: &'a Path,
    pub(crate) member_prefix: &'a str,
    pub(crate) target_repo: &'a str,
    pub(crate) store: &'a FsWorkspaceStore,
    pub(crate) snap: &'a VaultSnapshot,
    pub(crate) creates: &'a [(Locator, String)],
    pub(crate) commit_message: &'a str,
    pub(crate) tag_prefix: &'a str,
}

struct WorktreeRehearsalEnv<'a> {
    canonical_ws: &'a Path,
    git_toplevel: &'a Path,
    member_prefix: &'a str,
    target_repo: &'a str,
    store: &'a FsWorkspaceStore,
    snap: &'a VaultSnapshot,
}

struct RehearsalTempDir(PathBuf);

impl RehearsalTempDir {
    fn create() -> Result<Self, String> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = ATOMIC_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("2brain-rehearsal-{pid}-{seq}"));
            match mkdir(&dir, Mode::from_raw_mode(0o700)) {
                Ok(()) => return Ok(Self(dir)),
                Err(Errno::EXIST) => continue,
                Err(err) => return Err(format!("mkdir {}: {err}", dir.display())),
            }
        }
        Err("exhausted unique rehearsal tempdir names".to_owned())
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for RehearsalTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct RehearsalWorktreeGuard {
    repo_root: PathBuf,
    worktree_dir: PathBuf,
    active: bool,
}

impl RehearsalWorktreeGuard {
    fn create(repo_root: &Path, worktree_dir: PathBuf) -> Result<Self, String> {
        let out = git_cmd_clean_env(repo_root)
            .arg("worktree")
            .arg("add")
            .arg("--detach")
            .arg(&worktree_dir)
            .arg("HEAD")
            .output()
            .map_err(|e| format!("git worktree add failed: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "git worktree add --detach failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(Self {
            repo_root: repo_root.to_path_buf(),
            worktree_dir,
            active: true,
        })
    }

    fn cleanup(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let _ = git_cmd_clean_env(&self.repo_root)
            .arg("worktree")
            .arg("remove")
            .arg("--force")
            .arg(&self.worktree_dir)
            .output();
        let _ = git_cmd_clean_env(&self.repo_root)
            .args(["worktree", "prune"])
            .output();
    }
}

impl Drop for RehearsalWorktreeGuard {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn git_cmd_clean_env(repo_root: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo_root);
    for var in GIT_OVERRIDE_ENV_VARS {
        cmd.env_remove(var);
    }
    cmd
}

pub(crate) fn resolve_git_toplevel_and_prefix(
    repo_root: &Path,
) -> Result<(PathBuf, String), String> {
    let top_out = git_cmd_clean_env(repo_root)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .map_err(|e| format!("git rev-parse failed: {e}"))?;
    if !top_out.status.success() {
        return Err(format!(
            "workspace '{}' is not inside a Git repository (required for --apply rehearsal & rollback tag)",
            repo_root.display()
        ));
    }
    let raw_top = String::from_utf8_lossy(&top_out.stdout).trim().to_owned();
    let git_toplevel = fs::canonicalize(Path::new(&raw_top))
        .map_err(|e| format!("canonicalize git toplevel '{raw_top}': {e}"))?;
    let pfx_out = git_cmd_clean_env(repo_root)
        .args(["rev-parse", "--show-prefix"])
        .output()
        .map_err(|e| format!("git rev-parse --show-prefix failed: {e}"))?;
    if !pfx_out.status.success() {
        return Err(format!(
            "git rev-parse --show-prefix failed: {}",
            String::from_utf8_lossy(&pfx_out.stderr).trim()
        ));
    }
    let member_prefix = String::from_utf8_lossy(&pfx_out.stdout)
        .trim()
        .replace('\\', "/");
    Ok((git_toplevel, member_prefix))
}

pub(crate) fn check_git_clean_excluding_stage(
    git_toplevel: &Path,
    member_prefix: &str,
) -> Result<(), String> {
    let gardener_stage_excl = format!(":!{member_prefix}.2brain/gardener-stage");
    let research_stage_excl = format!(":!{member_prefix}.2brain/research-stage");
    let engine_excl = format!(":!{member_prefix}.2brain/engine");
    let scope = if member_prefix.is_empty() {
        "."
    } else {
        member_prefix.trim_end_matches('/')
    };
    let out = git_cmd_clean_env(git_toplevel)
        .args([
            "status",
            "--porcelain",
            "--",
            scope,
            ":!.2brain/gardener-stage",
            ":!.2brain/research-stage",
            ":!.2brain/engine",
            &gardener_stage_excl,
            &research_stage_excl,
            &engine_excl,
        ])
        .output()
        .map_err(|e| format!("git status failed: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git status failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let dirty = String::from_utf8_lossy(&out.stdout);
    if !dirty.trim().is_empty() {
        return Err(format!(
            "working tree has uncommitted changes; commit or stash before --apply:\n{}",
            dirty.trim()
        ));
    }
    Ok(())
}

#[cfg(feature = "gardener")]
pub(crate) fn rehearse_and_apply_promotions(
    ctx: &RehearsalApplyContext<'_>,
) -> Result<(String, String), String> {
    ensure_unique_destinations(ctx.promotions)?;
    let (overlay_schema_errs, overlay_broken) = run_overlay_gate(ctx)?;
    let (planned_writes, planned_deletes) = build_planned_ops(ctx.promotions, ctx.moc_updates);
    let env = WorktreeRehearsalEnv {
        canonical_ws: ctx.canonical_ws,
        git_toplevel: ctx.git_toplevel,
        member_prefix: ctx.member_prefix,
        target_repo: ctx.target_repo,
        store: ctx.store,
        snap: ctx.snap,
    };
    run_isolated_worktree_doctor(
        &env,
        &planned_writes,
        &planned_deletes,
        (overlay_schema_errs, overlay_broken),
    )?;
    commit_promotions_under_lock(ctx, &planned_writes, &planned_deletes)
}

#[cfg(feature = "research")]
pub(crate) fn rehearse_and_apply_creates(
    ctx: &RehearsalCreateContext<'_>,
) -> Result<(String, String), String> {
    if ctx.creates.is_empty() {
        return Err("no research artifacts to apply".to_owned());
    }
    let mut seen = BTreeSet::new();
    let mut overlay = OverlaySpec::default();
    let mut planned_writes = Vec::with_capacity(ctx.creates.len());
    for (loc, content) in ctx.creates {
        if loc.repo != ctx.target_repo {
            return Err(format!(
                "refusing cross-repo create target '{}' (expected '{}')",
                loc.repo, ctx.target_repo
            ));
        }
        Locator::new(&loc.repo, &loc.path)
            .map_err(|e| format!("invalid create locator '{}': {e}", loc.path))?;
        if !seen.insert(loc.path.clone()) {
            return Err(format!("duplicate create destination '{}'", loc.path));
        }
        let doc = parse_overlay_doc(loc, content)?;
        overlay.replaced.insert(loc.clone(), doc);
        planned_writes.push((loc.path.clone(), content.clone()));
    }
    let report = evaluate_overlay(ctx.snap, &overlay, Some(ctx.target_repo), 50);
    if report.net_schema_errors_delta > 0 || report.newly_broken_links_total > 0 {
        return Err(format!(
            "research rehearsal failed SpeculativeOverlay gate (net_schema_errors_delta={}, newly_broken_links={})",
            report.net_schema_errors_delta, report.newly_broken_links_total
        ));
    }
    let env = WorktreeRehearsalEnv {
        canonical_ws: ctx.canonical_ws,
        git_toplevel: ctx.git_toplevel,
        member_prefix: ctx.member_prefix,
        target_repo: ctx.target_repo,
        store: ctx.store,
        snap: ctx.snap,
    };
    run_isolated_worktree_doctor(
        &env,
        &planned_writes,
        &[],
        (
            usize::try_from(report.net_schema_errors_delta.max(0)).unwrap_or(0),
            report.newly_broken_links_total,
        ),
    )?;
    commit_creates_under_lock(ctx, &planned_writes)
}

#[cfg(feature = "gardener")]
pub(crate) fn partition_destination_collisions(
    promotions: Vec<PlannedPromotion>,
) -> (Vec<PlannedPromotion>, Vec<PlannedPromotion>) {
    let mut seen_dests = BTreeSet::new();
    let mut unique = Vec::with_capacity(promotions.len());
    let mut collided = Vec::new();
    for promo in promotions {
        if seen_dests.insert(promo.dst_loc.path.clone()) {
            unique.push(promo);
        } else {
            collided.push(promo);
        }
    }
    (unique, collided)
}

#[cfg(feature = "gardener")]
fn ensure_unique_destinations(promotions: &[PlannedPromotion]) -> Result<(), String> {
    let mut seen_dests = BTreeSet::new();
    for p in promotions {
        if !seen_dests.insert(p.dst_loc.path.clone()) {
            return Err(format!(
                "duplicate promotion destination '{}' in intake batch",
                p.dst_loc.path
            ));
        }
    }
    Ok(())
}

fn parse_overlay_doc(loc: &Locator, text: &str) -> Result<tb_syntax::ParsedDocument, String> {
    let doc = parse_document(text.as_bytes()).map_err(|err| {
        format!(
            "rehearsal failed parsing staged markdown '{}': {err}",
            loc.path
        )
    })?;
    if let Some(fm_err) = &doc.frontmatter_error {
        return Err(format!(
            "rehearsal staged frontmatter error in '{}': {fm_err}",
            loc.path
        ));
    }
    Ok(doc)
}

#[cfg(feature = "gardener")]
fn run_overlay_gate(ctx: &RehearsalApplyContext<'_>) -> Result<(usize, usize), String> {
    let mut overlay = OverlaySpec::default();
    for p in ctx.promotions {
        if p.dst_loc != p.src_loc {
            overlay.deleted.insert(p.src_loc.clone());
            overlay
                .renamed_from
                .insert(p.dst_loc.clone(), p.src_loc.clone());
        }
        let doc = parse_overlay_doc(&p.dst_loc, &p.new_content)?;
        overlay.replaced.insert(p.dst_loc.clone(), doc);
    }
    for (moc_loc, moc_text) in ctx.moc_updates {
        let doc = parse_overlay_doc(moc_loc, moc_text)?;
        overlay.replaced.insert(moc_loc.clone(), doc);
    }
    let report = evaluate_overlay(ctx.snap, &overlay, Some(ctx.target_repo), 50);
    if report.schema_errors_after > 0 || report.newly_broken_links_total > 0 {
        return Err(format!(
            "intake rehearsal failed SpeculativeOverlay gate (schema_errors_after={}, newly_broken_links={})",
            report.schema_errors_after, report.newly_broken_links_total
        ));
    }
    Ok((report.schema_errors_after, report.newly_broken_links_total))
}

#[cfg(feature = "gardener")]
fn build_planned_ops(
    promotions: &[PlannedPromotion],
    moc_updates: &[(Locator, String)],
) -> (Vec<(String, String)>, Vec<String>) {
    let mut writes = Vec::with_capacity(promotions.len() + moc_updates.len());
    let mut deletes = Vec::new();
    for p in promotions {
        writes.push((p.dst_loc.path.clone(), p.new_content.clone()));
        if p.dst_loc != p.src_loc {
            deletes.push(p.src_loc.path.clone());
        }
    }
    for (moc_loc, moc_text) in moc_updates {
        writes.push((moc_loc.path.clone(), moc_text.clone()));
    }
    (writes, deletes)
}

fn run_isolated_worktree_doctor(
    env: &WorktreeRehearsalEnv<'_>,
    planned_writes: &[(String, String)],
    planned_deletes: &[String],
    (overlay_schema_errs, overlay_broken): (usize, usize),
) -> Result<(), String> {
    let rehearsal_tmp = RehearsalTempDir::create()?;
    let rehearsal_wt = rehearsal_tmp.path().join("worktree");
    let mut wt_guard = RehearsalWorktreeGuard::create(env.git_toplevel, rehearsal_wt.clone())?;
    let member_root = if env.member_prefix.is_empty() {
        rehearsal_wt.clone()
    } else {
        rehearsal_wt.join(env.member_prefix.trim_end_matches('/'))
    };
    if let Err(err) = apply_plan_to_root(&member_root, planned_writes, planned_deletes) {
        wt_guard.cleanup();
        return Err(format!("applying plan to rehearsal worktree: {err}"));
    }
    let rehearsal_ws_root =
        stage_rehearsal_workspace(env, &rehearsal_wt, &member_root, rehearsal_tmp.path())?;
    let (r_store, r_snap) = tb_fs_git::load_snapshot(&rehearsal_ws_root)
        .map_err(|err| format!("loading rehearsal worktree snapshot: {err}"))?;
    let doc_opts = DoctorOptions {
        repo_filter: Some(env.target_repo.to_owned()),
        strict: true,
        include_git_renames: false,
        ..DoctorOptions::default()
    };
    let base_warned = run_workspace_doctor(env.store, env.snap, &doc_opts, Vec::new())
        .map_or(0, |d| d.report.summary.warned);
    let doc_out = run_workspace_doctor(&r_store, &r_snap, &doc_opts, Vec::new())
        .map_err(|err| format!("running doctor in rehearsal worktree: {err}"))?;
    wt_guard.cleanup();
    assert_rehearsal_healthy(
        env,
        &doc_out,
        base_warned,
        (&r_snap, overlay_schema_errs, overlay_broken),
    )
}

fn assert_rehearsal_healthy(
    env: &WorktreeRehearsalEnv<'_>,
    doc_out: &tb_app::doctor::DoctorRunOutput,
    base_warned: usize,
    (r_snap, overlay_schema_errs, overlay_broken): (&VaultSnapshot, usize, usize),
) -> Result<(), String> {
    let (base_broken, _, _) = tb_app::snapshot_link_health_counts(env.snap, Some(env.target_repo));
    let (reh_broken, _, _) = tb_app::snapshot_link_health_counts(r_snap, Some(env.target_repo));
    let doctor_regressed =
        doc_out.report.summary.errored > 0 || doc_out.report.summary.warned > base_warned;
    let overlay_failed = overlay_schema_errs > 0 || overlay_broken > 0 || reh_broken > base_broken;
    if doctor_regressed || overlay_failed {
        return Err(format!(
            "rehearsal doctor gate failed (errored={}, warned={} -> {}, broken_links={} -> {})",
            doc_out.report.summary.errored,
            base_warned,
            doc_out.report.summary.warned,
            base_broken,
            reh_broken
        ));
    }
    Ok(())
}

fn stage_rehearsal_workspace(
    env: &WorktreeRehearsalEnv<'_>,
    rehearsal_wt: &Path,
    member_root: &Path,
    rehearsal_tmp: &Path,
) -> Result<PathBuf, String> {
    if !env.canonical_ws.join("workspace.yaml").exists() {
        return Ok(member_root.to_path_buf());
    }
    let all_inside_git = env.snap.members.keys().all(|m| {
        env.store
            .member_root(m)
            .and_then(|p| fs::canonicalize(p).ok())
            .is_some_and(|p| p.starts_with(env.git_toplevel))
    });
    if all_inside_git {
        let ws_rel = env
            .canonical_ws
            .strip_prefix(env.git_toplevel)
            .unwrap_or_else(|_| Path::new(""));
        return Ok(if ws_rel.as_os_str().is_empty() {
            rehearsal_wt.to_path_buf()
        } else {
            rehearsal_wt.join(ws_rel)
        });
    }
    write_multi_repo_rehearsal_manifest(env, rehearsal_tmp)?;
    Ok(rehearsal_tmp.to_path_buf())
}

fn write_multi_repo_rehearsal_manifest(
    env: &WorktreeRehearsalEnv<'_>,
    rehearsal_tmp: &Path,
) -> Result<(), String> {
    let mut yaml = String::from("members:\n");
    let target_rel = if env.member_prefix.is_empty() {
        "worktree".to_owned()
    } else {
        format!("worktree/{}", env.member_prefix.trim_end_matches('/'))
    };
    for (name, meta) in env.snap.members.as_ref() {
        if name == env.target_repo {
            yaml.push_str(&format!(
                "  - name: {name}\n    path: {target_rel}\n    role: {}\n",
                meta.role
            ));
        } else if let Some(mroot) = env.store.member_root(name) {
            let dst = rehearsal_tmp.join("members").join(name);
            copy_member_tree_for_rehearsal(&mroot, &dst)
                .map_err(|err| format!("staging dependency '{name}' for rehearsal: {err}"))?;
            yaml.push_str(&format!(
                "  - name: {name}\n    path: members/{name}\n    role: {}\n",
                meta.role
            ));
        }
    }
    fs::write(rehearsal_tmp.join("workspace.yaml"), yaml)
        .map_err(|err| format!("writing rehearsal workspace.yaml: {err}"))
}

#[cfg(feature = "gardener")]
fn commit_promotions_under_lock(
    ctx: &RehearsalApplyContext<'_>,
    planned_writes: &[(String, String)],
    planned_deletes: &[String],
) -> Result<(String, String), String> {
    let _write_lock = ctx
        .store
        .acquire_repo_write_lock(ctx.target_repo)
        .map_err(|err| format!("acquiring workspace write lock: {err}"))?;
    let prior_state = verify_cas_and_capture_prior(ctx)?;
    let msg = format!(
        "2brain: garden intake promoted {} note(s), updated {} MOC(s)",
        ctx.promotions.len(),
        ctx.moc_updates.len()
    );
    commit_with_rollback_tag(
        (ctx.repo_root, ctx.git_toplevel, ctx.member_prefix),
        (planned_writes, planned_deletes),
        &prior_state,
        ("pre-gardener", &msg),
    )
}

#[cfg(feature = "research")]
fn commit_creates_under_lock(
    ctx: &RehearsalCreateContext<'_>,
    planned_writes: &[(String, String)],
) -> Result<(String, String), String> {
    let _write_lock = ctx
        .store
        .acquire_repo_write_lock(ctx.target_repo)
        .map_err(|err| format!("acquiring workspace write lock: {err}"))?;
    let mut prior_state = BTreeMap::new();
    for (rel_path, _) in planned_writes {
        check_absent_rel_nofollow(ctx.repo_root, rel_path)?;
        prior_state.insert(rel_path.clone(), None);
    }
    commit_with_rollback_tag(
        (ctx.repo_root, ctx.git_toplevel, ctx.member_prefix),
        (planned_writes, &[]),
        &prior_state,
        (ctx.tag_prefix, ctx.commit_message),
    )
}

enum CommitPathsOutcome {
    Committed(String),
    PostCommitRevParseFailed(String),
    PreCommitFailed(String),
}

fn handle_commit_failure(
    (repo_root, git_toplevel): (&Path, &Path),
    prior_state: &BTreeMap<String, Option<Vec<u8>>>,
    staged_paths: &[&str],
    (tag, err): (&str, String),
) -> String {
    let unstage_err = unstage_git_paths(git_toplevel, staged_paths).err();
    let failed_paths = rollback_live_paths(repo_root, prior_state);
    if failed_paths.is_empty() && unstage_err.is_none() {
        delete_git_tag(git_toplevel, tag);
        format!("committing manifest paths (rolled back): {err}")
    } else {
        format!(
            "outcome_unknown: commit failed ({err}); incomplete rollback (tag={tag}, uncompensated={failed_paths:?}, unstage_err={unstage_err:?})"
        )
    }
}

fn commit_with_rollback_tag(
    (repo_root, git_toplevel, member_prefix): (&Path, &Path, &str),
    (planned_writes, planned_deletes): (&[(String, String)], &[String]),
    prior_state: &BTreeMap<String, Option<Vec<u8>>>,
    (tag_prefix, commit_msg): (&str, &str),
) -> Result<(String, String), String> {
    let tag = create_rollback_tag(git_toplevel, tag_prefix)?;
    if let Err(err) = apply_plan_to_root(repo_root, planned_writes, planned_deletes) {
        let failed = rollback_live_paths(repo_root, prior_state);
        if failed.is_empty() {
            delete_git_tag(git_toplevel, &tag);
            return Err(format!("applying live changes (rolled back): {err}"));
        }
        return Err(format!(
            "outcome_unknown: applying live changes failed ({err}); incomplete rollback (tag={tag}, uncompensated={failed:?})"
        ));
    }
    let git_writes: Vec<String> = planned_writes
        .iter()
        .map(|(p, _)| format!("{member_prefix}{p}"))
        .collect();
    let git_deletes: Vec<String> = planned_deletes
        .iter()
        .map(|p| format!("{member_prefix}{p}"))
        .collect();
    let write_refs: Vec<&str> = git_writes.iter().map(String::as_str).collect();
    let delete_refs: Vec<&str> = git_deletes.iter().map(String::as_str).collect();
    let all_staged: Vec<&str> = write_refs
        .iter()
        .chain(delete_refs.iter())
        .copied()
        .collect();
    match commit_manifest_paths(git_toplevel, &write_refs, &delete_refs, commit_msg) {
        CommitPathsOutcome::Committed(sha) => Ok((tag, sha)),
        CommitPathsOutcome::PostCommitRevParseFailed(err) => Err(format!(
            "outcome_unknown: git commit succeeded (rollback tag '{tag}' preserved) but reading HEAD SHA failed: {err}"
        )),
        CommitPathsOutcome::PreCommitFailed(err) => Err(handle_commit_failure(
            (repo_root, git_toplevel),
            prior_state,
            &all_staged,
            (&tag, err),
        )),
    }
}

#[cfg(feature = "gardener")]
fn verify_cas_and_capture_prior(
    ctx: &RehearsalApplyContext<'_>,
) -> Result<BTreeMap<String, Option<Vec<u8>>>, String> {
    let mut prior = BTreeMap::new();
    for p in ctx.promotions {
        let live_src = verify_expected_bytes(ctx.repo_root, &p.src_loc, ctx.snap)?;
        prior.insert(p.src_loc.path.clone(), Some(live_src));
        if p.dst_loc != p.src_loc {
            check_absent_rel_nofollow(ctx.repo_root, &p.dst_loc.path)
                .map_err(|err| format!("destination conflict: {err}"))?;
            prior.insert(p.dst_loc.path.clone(), None);
        }
    }
    for (moc_loc, _) in ctx.moc_updates {
        let live_moc = verify_expected_bytes(ctx.repo_root, moc_loc, ctx.snap)?;
        prior.insert(moc_loc.path.clone(), Some(live_moc));
    }
    Ok(prior)
}

#[cfg(feature = "gardener")]
fn verify_expected_bytes(
    root: &Path,
    loc: &Locator,
    snap: &VaultSnapshot,
) -> Result<Vec<u8>, String> {
    let live = read_rel_nofollow(root, &loc.path)
        .map_err(|err| format!("reading live '{}' for CAS check: {err}", loc.path))?;
    let expected = snap
        .files
        .get(loc)
        .map(|f| f.raw_text.as_bytes())
        .unwrap_or(&[]);
    if live != expected {
        return Err(format!(
            "live CAS mismatch for '{}' (modified concurrently since snapshot)",
            loc.path
        ));
    }
    Ok(live)
}

fn parse_confined_rel_segments(rel_path: &str) -> Result<(Vec<String>, String), String> {
    let mut segs = Vec::new();
    for comp in Path::new(rel_path).components() {
        match comp {
            Component::Normal(s) => {
                let s_str = s
                    .to_str()
                    .ok_or_else(|| format!("non-UTF-8 path segment in '{rel_path}'"))?;
                segs.push(s_str.to_owned());
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("refusing escaping path '{rel_path}'"));
            }
        }
    }
    let Some(file_name) = segs.pop() else {
        return Err(format!("empty relative path '{rel_path}'"));
    };
    Ok((segs, file_name))
}

fn open_confined_parent_in_root(
    root: &Path,
    rel_path: &str,
    create_parents: bool,
) -> Result<(OwnedFd, String), String> {
    let (segs, file_name) = parse_confined_rel_segments(rel_path)?;
    let mut cur_fd = open(
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| format!("open root '{}': {e}", root.display()))?;
    for dir in segs {
        cur_fd = step_confined_dir(&cur_fd, &dir, rel_path, create_parents)?;
    }
    Ok((cur_fd, file_name))
}

fn step_confined_dir(
    cur_fd: &OwnedFd,
    dir: &str,
    rel_path: &str,
    create_parents: bool,
) -> Result<OwnedFd, String> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match openat(cur_fd, dir, flags, Mode::empty()) {
        Ok(next) => Ok(next),
        Err(Errno::NOENT) if create_parents => {
            match mkdirat(cur_fd, dir, Mode::from_raw_mode(0o755)) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(e) => return Err(format!("mkdirat '{dir}' in '{rel_path}': {e}")),
            }
            openat(cur_fd, dir, flags, Mode::empty())
                .map_err(|e| format!("openat created dir '{dir}' (O_NOFOLLOW): {e}"))
        }
        Err(Errno::LOOP | Errno::NOTDIR) => Err(format!(
            "refusing symlink or non-directory component '{dir}' in '{rel_path}'"
        )),
        Err(e) => Err(format!("openat dir '{dir}' in '{rel_path}': {e}")),
    }
}

fn check_not_symlink_leaf(parent_fd: BorrowedFd<'_>, file_name: &str) -> Result<(), String> {
    match statat(parent_fd, file_name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::Symlink => {
            Err(format!("refusing symlink file '{file_name}'"))
        }
        Ok(st) if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile => {
            Err(format!("'{file_name}' exists and is not a regular file"))
        }
        Ok(_) | Err(Errno::NOENT) => Ok(()),
        Err(e) => Err(format!("statat '{file_name}': {e}")),
    }
}

fn atomic_write_in_dirfd(parent_fd: &OwnedFd, file_name: &str, bytes: &[u8]) -> Result<(), String> {
    check_not_symlink_leaf(std::os::fd::AsFd::as_fd(parent_fd), file_name)?;
    let seq = ATOMIC_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = format!(".2brain-rehearsal-{}-{seq}.tmp", std::process::id());
    let fd = openat(
        parent_fd,
        tmp.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o644),
    )
    .map_err(|e| format!("create temp file '{tmp}': {e}"))?;
    let mut file = fs::File::from(fd);
    let write_res = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = write_res {
        let _ = unlinkat(parent_fd, tmp.as_str(), AtFlags::empty());
        return Err(format!("write temp file '{tmp}': {err}"));
    }
    if let Err(err) = renameat(parent_fd, tmp.as_str(), parent_fd, file_name) {
        let _ = unlinkat(parent_fd, tmp.as_str(), AtFlags::empty());
        return Err(format!("rename temp file '{file_name}': {err}"));
    }
    let _ = fsync(parent_fd);
    Ok(())
}

#[cfg(feature = "gardener")]
fn read_rel_nofollow(root: &Path, rel_path: &str) -> Result<Vec<u8>, String> {
    let (parent_fd, file_name) = open_confined_parent_in_root(root, rel_path, false)?;
    let fd = openat(
        &parent_fd,
        file_name.as_str(),
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| format!("open '{rel_path}': {e}"))?;
    let st = rustix::fs::fstat(&fd).map_err(|e| format!("fstat '{rel_path}': {e}"))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        return Err(format!("'{rel_path}' is not a regular file"));
    }
    let mut buf = Vec::new();
    fs::File::from(fd)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read '{rel_path}': {e}"))?;
    Ok(buf)
}

fn check_absent_rel_nofollow(root: &Path, rel_path: &str) -> Result<(), String> {
    let (segs, file_name) = parse_confined_rel_segments(rel_path)?;
    let mut cur_fd = open(
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| format!("open root '{}': {e}", root.display()))?;
    for dir in segs {
        match openat(
            &cur_fd,
            dir.as_str(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(next) => cur_fd = next,
            Err(Errno::NOENT) => return Ok(()),
            Err(Errno::LOOP | Errno::NOTDIR) => {
                return Err(format!(
                    "refusing symlink or non-directory component '{dir}' in '{rel_path}'"
                ));
            }
            Err(e) => return Err(format!("openat dir '{dir}' in '{rel_path}': {e}")),
        }
    }
    match statat(&cur_fd, file_name.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => Ok(()),
        Ok(_) => Err(format!("destination '{rel_path}' already exists")),
        Err(e) => Err(format!("statat '{rel_path}': {e}")),
    }
}

fn write_rel_nofollow(
    root: &Path,
    rel_path: &str,
    bytes: &[u8],
    create_parents: bool,
) -> Result<(), String> {
    let (parent_fd, file_name) = open_confined_parent_in_root(root, rel_path, create_parents)?;
    atomic_write_in_dirfd(&parent_fd, &file_name, bytes)
}

fn unlink_rel_nofollow(root: &Path, rel_path: &str) -> Result<(), String> {
    let (parent_fd, file_name) = open_confined_parent_in_root(root, rel_path, false)?;
    check_not_symlink_leaf(std::os::fd::AsFd::as_fd(&parent_fd), &file_name)?;
    unlinkat(&parent_fd, file_name.as_str(), AtFlags::empty())
        .map_err(|e| format!("unlinkat '{rel_path}': {e}"))?;
    let _ = fsync(&parent_fd);
    Ok(())
}

fn rollback_live_paths(
    root: &Path,
    prior_state: &BTreeMap<String, Option<Vec<u8>>>,
) -> Vec<String> {
    let mut failed = Vec::new();
    for (rel_path, maybe_bytes) in prior_state {
        let res = match maybe_bytes {
            Some(bytes) => write_rel_nofollow(root, rel_path, bytes, true),
            None => unlink_rel_nofollow(root, rel_path),
        };
        if let Err(err) = res {
            failed.push(format!("{rel_path} ({err})"));
        }
    }
    failed
}

fn unstage_git_paths(git_toplevel: &Path, paths: &[&str]) -> Result<(), String> {
    if paths.is_empty() {
        return Ok(());
    }
    let mut reset = git_cmd_clean_env(git_toplevel);
    reset.args(["reset", "-q", "HEAD", "--"]);
    for p in paths {
        reset.arg(p);
    }
    let out = reset
        .output()
        .map_err(|e| format!("git reset failed: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git reset failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

fn delete_git_tag(git_toplevel: &Path, tag: &str) {
    let _ = git_cmd_clean_env(git_toplevel)
        .args(["tag", "-d", tag])
        .output();
}

fn copy_rehearsal_entry(
    src_root: &Path,
    entry: &fs::DirEntry,
    dst_root: &Path,
) -> Result<(), String> {
    let name = entry.file_name();
    let name_str = name.to_string_lossy();
    let ft = entry
        .file_type()
        .map_err(|e| format!("file_type '{}': {e}", entry.path().display()))?;
    if name_str == ".git" || ft.is_symlink() {
        return Ok(());
    }
    let dst_path = dst_root.join(&name);
    if ft.is_dir() {
        let is_engine_dir =
            src_root.file_name().is_some_and(|p| p == ".2brain") && name_str == "engine";
        if !is_engine_dir {
            copy_member_tree_for_rehearsal(&entry.path(), &dst_path)?;
        }
    } else if ft.is_file() {
        let bytes = fs::read(entry.path())
            .map_err(|e| format!("read '{}': {e}", entry.path().display()))?;
        fs::write(&dst_path, bytes).map_err(|e| format!("write '{}': {e}", dst_path.display()))?;
    }
    Ok(())
}

fn copy_member_tree_for_rehearsal(src_root: &Path, dst_root: &Path) -> Result<(), String> {
    fs::create_dir_all(dst_root)
        .map_err(|e| format!("create rehearsal dir '{}': {e}", dst_root.display()))?;
    for entry in
        fs::read_dir(src_root).map_err(|e| format!("read_dir '{}': {e}", src_root.display()))?
    {
        let entry = entry.map_err(|e| format!("read_dir entry: {e}"))?;
        copy_rehearsal_entry(src_root, &entry, dst_root)?;
    }
    Ok(())
}

fn apply_plan_to_root(
    root: &Path,
    writes: &[(String, String)],
    deletes: &[String],
) -> Result<(), String> {
    for (rel_path, content) in writes {
        write_rel_nofollow(root, rel_path, content.as_bytes(), true)?;
    }
    for rel_path in deletes {
        unlink_rel_nofollow(root, rel_path)?;
    }
    Ok(())
}

fn create_rollback_tag(repo_root: &Path, prefix: &str) -> Result<String, String> {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let base = format!("{prefix}-{secs}");
    for suffix in [String::new(), format!("-{}", std::process::id())] {
        let candidate = format!("{base}{suffix}");
        let exists = git_cmd_clean_env(repo_root)
            .args([
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/tags/{candidate}"),
            ])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if exists {
            continue;
        }
        let out = git_cmd_clean_env(repo_root)
            .args(["tag", &candidate])
            .output()
            .map_err(|e| format!("git tag failed: {e}"))?;
        if out.status.success() {
            return Ok(candidate);
        }
    }
    Err(format!("failed to create unique {prefix} rollback tag"))
}

fn commit_manifest_paths(
    repo_root: &Path,
    writes: &[&str],
    deletes: &[&str],
    message: &str,
) -> CommitPathsOutcome {
    if let Err(err) = stage_git_adds(repo_root, writes) {
        return CommitPathsOutcome::PreCommitFailed(err);
    }
    if let Err(err) = stage_git_deletes(repo_root, deletes) {
        return CommitPathsOutcome::PreCommitFailed(err);
    }
    let mut commit = git_cmd_clean_env(repo_root);
    commit.args([
        "-c",
        "user.name=2brain",
        "-c",
        "user.email=2brain@local",
        "commit",
        "-q",
        "-m",
        message,
        "--",
    ]);
    for p in writes.iter().chain(deletes.iter()) {
        commit.arg(p);
    }
    let out = match commit.output() {
        Ok(o) => o,
        Err(e) => return CommitPathsOutcome::PreCommitFailed(format!("git commit failed: {e}")),
    };
    if !out.status.success() {
        return CommitPathsOutcome::PreCommitFailed(format!(
            "git commit failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    match git_cmd_clean_env(repo_root)
        .args(["rev-parse", "--short=12", "HEAD"])
        .output()
    {
        Ok(rev) if rev.status.success() => {
            CommitPathsOutcome::Committed(String::from_utf8_lossy(&rev.stdout).trim().to_owned())
        }
        Ok(rev) => CommitPathsOutcome::PostCommitRevParseFailed(
            String::from_utf8_lossy(&rev.stderr).trim().to_owned(),
        ),
        Err(e) => CommitPathsOutcome::PostCommitRevParseFailed(e.to_string()),
    }
}

fn stage_git_adds(repo_root: &Path, writes: &[&str]) -> Result<(), String> {
    if writes.is_empty() {
        return Ok(());
    }
    let mut add = git_cmd_clean_env(repo_root);
    add.args(["add", "--"]);
    for p in writes {
        add.arg(p);
    }
    let out = add.output().map_err(|e| format!("git add failed: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git add failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

fn stage_git_deletes(repo_root: &Path, deletes: &[&str]) -> Result<(), String> {
    let tracked: Vec<&str> = deletes
        .iter()
        .copied()
        .filter(|p| {
            git_cmd_clean_env(repo_root)
                .args(["ls-files", "--error-unmatch", "--", p])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        })
        .collect();
    if tracked.is_empty() {
        return Ok(());
    }
    let mut rm = git_cmd_clean_env(repo_root);
    rm.args(["rm", "-q", "--"]);
    for p in &tracked {
        rm.arg(p);
    }
    let out = rm.output().map_err(|e| format!("git rm failed: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git rm failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}
