//! Workspace manifest parsing (`workspace.yaml`, `.2brain/repo.yaml`, `.2brain/ignore`),
//! snapshot loading (`load_snapshot*`), incremental Arc-sharing reloads
//! (`refresh_snapshot_incremental`), shared `collect_note_edges`, single-pass `check_workspace*`,
//! and YAML manifest section splicing.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use rustix::fs::{Mode, OFlags, open};
use saphyr::{LoadableYamlNode, Scalar, Yaml};
use tb_app::search_doc::{extract_enrichment_fields, extract_freshness_meta};
use tb_app::{
    IndexedFile, MemberMeta, MemberPaths, NoteRecallMeta, StoreError, VaultSnapshot,
    extract_note_recall_meta, normalize_member_subpath,
};
use tb_contracts::{Generation, Locator, RevisionDigest, WriteGuardHash};
use tb_graph::{GraphHealth, GraphShape, HubRow, TypedLinkGraph};
use tb_schema::{Diagnostic, SchemaRegistry, Severity, parse_type_def};
use tb_search::{
    DEFAULT_SYNONYM_WEIGHT, FreshnessMeta, SearchConfig, SearchDocInput, SearchIndex, SynonymTable,
};
use tb_syntax::{EdgeKind, FrontmatterValue, ParsedDocument, parse_document};

use crate::confinement::{
    confined_dir, confined_read_bytes, confined_read_bytes_from_dirfd_with_symlink, is_confined,
    open_confined_subdir_nofollow, rel_posix_path,
};
use crate::{FsError, FsWorkspaceStore};

/// Build an immutable [`VaultSnapshot`] and its confined [`FsWorkspaceStore`] from `root`.
pub fn load_snapshot(root: &Path) -> Result<(FsWorkspaceStore, VaultSnapshot), FsError> {
    load_snapshot_inner(root, Generation(1))
}

/// Reload an immutable [`VaultSnapshot`] at an explicit monotonically advancing [`Generation`].
pub fn load_snapshot_with_generation(
    root: &Path,
    generation: Generation,
) -> Result<VaultSnapshot, FsError> {
    load_snapshot_inner(root, generation).map(|(_, snap)| snap)
}

/// Detailed outcome of a filesystem-watcher refresh (`refresh_for_watcher_detailed`).
#[derive(Debug)]
pub struct WatcherRefreshResult {
    /// Newly built snapshot when observable disk state changed, or `None` when disk already
    /// matched `prev` (allowing the caller to skip `VaultSnapshot::clone()` and swap completely).
    pub snapshot: Option<VaultSnapshot>,
    /// True when the refresh fell back to (or was forced into) a full workspace reload.
    pub did_full: bool,
    /// True when incremental search tombstone compaction triggered a full `SearchIndex` rebuild.
    pub search_compacted: bool,
}

pub(crate) struct IncrementalRefreshOutcome {
    pub(crate) snapshot: Option<VaultSnapshot>,
    pub(crate) did_full: bool,
    pub(crate) search_compacted: bool,
}

/// Incrementally refresh a [`VaultSnapshot`] when a bounded set of `.md` files changed on disk,
/// avoiding re-reading untouched notes. Automatically falls back to a full reload if any
/// schema (`*.type.yaml`), manifest (`workspace.yaml`, `.2brain/repo.yaml`, `.2brain/ignore`),
/// directory, or large batch (> 16 paths) changed.
pub fn refresh_snapshot_incremental(
    root: &Path,
    prev: &VaultSnapshot,
    changed_paths: &[PathBuf],
    generation: Generation,
) -> Result<VaultSnapshot, FsError> {
    let outcome = refresh_snapshot_incremental_with_flag(root, prev, changed_paths, generation)?;
    Ok(outcome.snapshot.unwrap_or_else(|| {
        let mut unchanged = prev.clone();
        unchanged.generation = generation;
        unchanged
    }))
}

fn is_structural_manifest_or_schema_path(path: &Path) -> bool {
    let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if fname == "workspace.yaml" || fname.ends_with(".type.yaml") || path.is_dir() {
        return true;
    }
    matches!(fname, "repo.yaml" | "ignore")
        && path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            == Some(".2brain")
}

fn open_member_note_root_nofollow(
    workspace_root: &Path,
    member_root: &Path,
    mp: &MemberPaths,
) -> Result<Option<OwnedFd>, FsError> {
    let canonical_ws = fs::canonicalize(workspace_root).map_err(|source| FsError::Io {
        path: workspace_root.to_path_buf(),
        source,
    })?;
    let Ok(member_rel) = member_root.strip_prefix(&canonical_ws) else {
        return Err(FsError::SymlinkEscape(member_root.to_path_buf()));
    };
    let ws_fd = open(
        &canonical_ws,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|errno| FsError::Io {
        path: canonical_ws.clone(),
        source: std::io::Error::from_raw_os_error(errno.raw_os_error()),
    })?;
    let member_rel_s = member_rel.to_string_lossy().replace('\\', "/");
    let Some(member_fd) =
        open_confined_subdir_nofollow(ws_fd.as_fd(), &member_rel_s, &canonical_ws)?
    else {
        return Ok(None);
    };
    let Some(note_rel) = mp.note_root_prefix() else {
        return Ok(Some(member_fd));
    };
    open_confined_subdir_nofollow(member_fd.as_fd(), note_rel, member_root)
}

struct IncrementalLookup<'a> {
    prev: &'a VaultSnapshot,
    files: &'a BTreeMap<Locator, Arc<IndexedFile>>,
    path_index: &'a BTreeMap<(String, String), Locator>,
    stem_index: &'a BTreeMap<(String, String), Vec<Locator>>,
}

fn collect_single_note_target_edges(
    ctx: &IncrementalLookup<'_>,
    loc: &Locator,
    file: &IndexedFile,
) -> Vec<(tb_contracts::NodeId, EdgeKind)> {
    let mut raw_edges: Vec<(Locator, Locator, EdgeKind)> = Vec::new();
    collect_note_edges(
        loc,
        &file.doc,
        |repo| ctx.prev.members.contains_key(repo),
        |repo, target| ctx.path_index.get(&(repo.to_owned(), target.to_owned())),
        |repo, target| {
            ctx.stem_index
                .get(&(repo.to_owned(), target.to_owned()))
                .map(Vec::as_slice)
        },
        &mut raw_edges,
        None,
    );
    let mut resolved: Vec<(tb_contracts::NodeId, EdgeKind)> = raw_edges
        .into_iter()
        .filter_map(|(_, dst, kind)| ctx.prev.graph.node_id(&dst).map(|vid| (vid, kind)))
        .collect();
    resolved.sort_unstable_by_key(|&(v, k)| (v.0, k));
    resolved
}

fn try_rebuild_graph_in_place(
    ctx: &IncrementalLookup<'_>,
    touched_in_place: &[Locator],
) -> Option<Arc<TypedLinkGraph>> {
    let mut updates: Vec<(tb_contracts::NodeId, Vec<(tb_contracts::NodeId, EdgeKind)>)> =
        Vec::new();
    for loc in touched_in_place {
        let uid = ctx.prev.graph.node_id(loc)?;
        let file = ctx.files.get(loc)?;
        let resolved = collect_single_note_target_edges(ctx, loc, file);
        let (old_targets, old_kinds) = ctx.prev.graph.out_neighbors(uid);
        let same_edges = resolved.len() == old_targets.len()
            && resolved
                .iter()
                .zip(old_targets.iter().zip(old_kinds.iter()))
                .all(|(&(nv, nk), (&ov, &ok))| nv == ov && nk == ok);
        if !same_edges {
            updates.push((uid, resolved));
        }
    }
    if updates.is_empty() {
        Some(Arc::clone(&ctx.prev.graph))
    } else {
        Some(Arc::new(
            ctx.prev.graph.rebuild_with_updated_outgoing(&updates),
        ))
    }
}

fn rebuild_graph_borrowed(ctx: &IncrementalLookup<'_>) -> Arc<TypedLinkGraph> {
    let mut path_lookup: tb_contracts::FxHashMap<(&str, &str), &Locator> =
        tb_contracts::fx_hash_map_with_capacity(ctx.path_index.len());
    for ((repo, path), loc) in ctx.path_index {
        path_lookup.insert((repo.as_str(), path.as_str()), loc);
    }
    let mut stem_lookup: tb_contracts::FxHashMap<(&str, &str), &[Locator]> =
        tb_contracts::fx_hash_map_with_capacity(ctx.stem_index.len());
    for ((repo, stem), locs) in ctx.stem_index {
        stem_lookup.insert((repo.as_str(), stem.as_str()), locs.as_slice());
    }
    let mut locators = Vec::with_capacity(ctx.files.len());
    let mut edges: Vec<(Locator, Locator, EdgeKind)> = Vec::new();
    for (loc, file) in ctx.files {
        locators.push(loc.clone());
        collect_note_edges(
            loc,
            &file.doc,
            |repo| ctx.prev.members.contains_key(repo),
            |repo, target| path_lookup.get(&(repo, target)).copied(),
            |repo, target| stem_lookup.get(&(repo, target)).copied(),
            &mut edges,
            None,
        );
    }
    Arc::new(TypedLinkGraph::build(locators, &edges))
}

fn rebuild_incremental_graph(
    ctx: &IncrementalLookup<'_>,
    touched_in_place: &[Locator],
    topology_keys_changed: bool,
) -> Arc<TypedLinkGraph> {
    if topology_keys_changed || touched_in_place.is_empty() {
        return rebuild_graph_borrowed(ctx);
    }
    try_rebuild_graph_in_place(ctx, touched_in_place).unwrap_or_else(|| rebuild_graph_borrowed(ctx))
}

struct MutableLinkIndexes<'a> {
    path_index: &'a mut BTreeMap<(String, String), Locator>,
    stem_index: &'a mut BTreeMap<(String, String), Vec<Locator>>,
}

impl MutableLinkIndexes<'_> {
    fn remove_locator(&mut self, loc: &Locator) {
        self.path_index
            .remove(&(loc.repo.clone(), loc.path.clone()));
        if let Some(no_ext) = loc.path.strip_suffix(".md") {
            self.path_index
                .remove(&(loc.repo.clone(), no_ext.to_owned()));
        }
        let file_name = loc.path.rsplit('/').next().unwrap_or(&loc.path);
        if let Some(stem) = file_name.strip_suffix(".md")
            && let Some(vec) = self
                .stem_index
                .get_mut(&(loc.repo.clone(), stem.to_owned()))
        {
            vec.retain(|l| l != loc);
            if vec.is_empty() {
                self.stem_index.remove(&(loc.repo.clone(), stem.to_owned()));
            }
        }
    }

    fn insert_locator(&mut self, loc: &Locator) {
        let file_name = loc.path.rsplit('/').next().unwrap_or(&loc.path);
        if let Some(stem) = file_name.strip_suffix(".md") {
            let entry = self
                .stem_index
                .entry((loc.repo.clone(), stem.to_owned()))
                .or_default();
            entry.push(loc.clone());
            entry.sort();
            entry.dedup();
        }
        self.path_index
            .insert((loc.repo.clone(), loc.path.clone()), loc.clone());
        if let Some(no_ext) = loc.path.strip_suffix(".md") {
            self.path_index
                .insert((loc.repo.clone(), no_ext.to_owned()), loc.clone());
        }
    }
}

fn requires_full_reload(changed_paths: &[PathBuf], prev: &VaultSnapshot) -> bool {
    changed_paths.is_empty() || changed_paths.len() > 16 || prev.members.is_empty()
}

pub(crate) fn refresh_snapshot_incremental_with_flag(
    root: &Path,
    prev: &VaultSnapshot,
    changed_paths: &[PathBuf],
    generation: Generation,
) -> Result<IncrementalRefreshOutcome, FsError> {
    if requires_full_reload(changed_paths, prev) {
        return Ok(IncrementalRefreshOutcome {
            snapshot: Some(load_snapshot_with_generation(root, generation)?),
            did_full: true,
            search_compacted: false,
        });
    }

    // Deduplicate and classify every changed path; any non-markdown or structural path
    // triggers a full reload for exactness.
    let mut member_roots: Vec<(String, PathBuf, PathBuf)> = prev
        .members
        .iter()
        .map(|(repo, meta)| {
            let mroot = PathBuf::from(&meta.root);
            let mp = prev.member_paths_for(repo);
            let nroot = mp
                .note_root_prefix()
                .map_or_else(|| mroot.clone(), |p| mroot.join(p));
            (repo.clone(), mroot, nroot)
        })
        .collect();
    // Longest-prefix match first in case a member root is nested under workspace_root.
    member_roots.sort_by_key(|(_, _, nr)| std::cmp::Reverse(nr.as_os_str().len()));

    let mut targets: Vec<(String, PathBuf, PathBuf, String)> = Vec::new(); // (repo, member_root, note_root, rel_posix)
    let mut seen: std::collections::BTreeSet<(String, String)> = std::collections::BTreeSet::new();

    for raw_path in changed_paths {
        let fname = raw_path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if is_structural_manifest_or_schema_path(raw_path) {
            return Ok(IncrementalRefreshOutcome {
                snapshot: Some(load_snapshot_with_generation(root, generation)?),
                did_full: true,
                search_compacted: false,
            });
        }
        if !fname.ends_with(".md") {
            continue;
        }
        let matching_members: Vec<&(String, PathBuf, PathBuf)> = member_roots
            .iter()
            .filter(|(_, _, nroot)| raw_path.starts_with(nroot))
            .collect();
        if matching_members.is_empty() {
            // If the path is inside a member with a scoped `memory_root` (e.g. code repo README.md),
            // ignore it cleanly; otherwise fall back to full reload.
            if member_roots
                .iter()
                .any(|(_, mr, _)| raw_path.starts_with(mr))
            {
                continue;
            }
            return Ok(IncrementalRefreshOutcome {
                snapshot: Some(load_snapshot_with_generation(root, generation)?),
                did_full: true,
                search_compacted: false,
            });
        }
        // Refresh EVERY containing member when member roots overlap (nested members).
        for (repo, member_root, note_root) in matching_members {
            let Ok(rel) = raw_path.strip_prefix(note_root) else {
                return Ok(IncrementalRefreshOutcome {
                    snapshot: Some(load_snapshot_with_generation(root, generation)?),
                    did_full: true,
                    search_compacted: false,
                });
            };
            let rel_posix = rel.to_string_lossy().replace('\\', "/");
            if rel_posix.starts_with(".git/") || rel_posix.starts_with(".2brain/engine/") {
                continue;
            }
            if seen.insert((repo.clone(), rel_posix.clone())) {
                targets.push((
                    repo.clone(),
                    member_root.clone(),
                    note_root.clone(),
                    rel_posix,
                ));
            }
        }
    }

    // If any symlink aliases exist in the workspace, refresh them too whenever a target note
    // changes so symlinked aliases never retain stale content or edges.
    if !targets.is_empty() && !prev.indexed_symlinks.is_empty() {
        for sym_loc in &prev.indexed_symlinks {
            if let Some(meta) = prev.members.get(&sym_loc.repo) {
                let mroot = PathBuf::from(&meta.root);
                let mp = prev.member_paths_for(&sym_loc.repo);
                let nroot = mp
                    .note_root_prefix()
                    .map_or_else(|| mroot.clone(), |p| mroot.join(p));
                if seen.insert((sym_loc.repo.clone(), sym_loc.path.clone())) {
                    targets.push((sym_loc.repo.clone(), mroot, nroot, sym_loc.path.clone()));
                }
            }
        }
    }

    if targets.is_empty() {
        return Ok(IncrementalRefreshOutcome {
            snapshot: None,
            did_full: false,
            search_compacted: false,
        });
    }

    enum TargetDiskState {
        Absent,
        Present {
            bytes: Vec<u8>,
            sha256: RevisionDigest,
            is_symlink: bool,
        },
    }

    // Load ignore matchers and validate O_NOFOLLOW note_root dirfds per touched member ONCE.
    let mut ignore_by_repo: HashMap<String, Gitignore> = HashMap::new();
    let mut note_root_fds: HashMap<String, Option<OwnedFd>> = HashMap::new();
    let mut utf8_errors = 0usize;
    let mut changed_entries: Vec<(String, String, Locator, TargetDiskState)> = Vec::new();

    for (repo, member_root, note_root, rel_posix) in &targets {
        let Ok(loc) = Locator::new(repo, rel_posix) else {
            continue;
        };
        let gitignore = if let Some(ig) = ignore_by_repo.get(repo) {
            ig
        } else {
            let mut ig_diags = Vec::new();
            let ig = load_ignore_rules(member_root, repo, &mut ig_diags, &mut utf8_errors)?;
            ignore_by_repo.insert(repo.clone(), ig);
            &ignore_by_repo[repo]
        };
        if !note_root_fds.contains_key(repo) {
            let mp = prev.member_paths_for(repo);
            let fd_opt = match open_member_note_root_nofollow(root, member_root, &mp) {
                Ok(fd_opt) => fd_opt,
                Err(FsError::SymlinkEscape(_)) => None,
                Err(err) => return Err(err),
            };
            note_root_fds.insert(repo.clone(), fd_opt);
        }

        let full_path = note_root.join(rel_posix);
        let disk_state = if gitignore
            .matched_path_or_any_parents(&full_path, false)
            .is_ignore()
        {
            TargetDiskState::Absent
        } else if let Some(Some(nroot_fd)) = note_root_fds.get(repo) {
            match confined_read_bytes_from_dirfd_with_symlink(
                nroot_fd.as_fd(),
                note_root,
                Path::new(rel_posix),
                &full_path,
            ) {
                Ok(Some((bytes, is_symlink))) if !bytes.iter().take(8192).any(|&b| b == 0) => {
                    let sha256 = RevisionDigest::of_bytes(&bytes);
                    TargetDiskState::Present {
                        bytes,
                        sha256,
                        is_symlink,
                    }
                }
                Ok(_) | Err(FsError::SymlinkEscape(_)) => TargetDiskState::Absent,
                Err(err) => return Err(err),
            }
        } else {
            TargetDiskState::Absent
        };

        let is_unchanged = match &disk_state {
            TargetDiskState::Present {
                sha256, is_symlink, ..
            } => {
                prev.files.get(&loc).is_some_and(|f| f.sha256 == *sha256)
                    && prev.indexed_symlinks.contains(&loc) == *is_symlink
            }
            TargetDiskState::Absent => {
                !prev.files.contains_key(&loc)
                    && !prev.indexed_symlinks.contains(&loc)
                    && !prev
                        .diagnostics
                        .iter()
                        .any(|d| d.repo == *repo && d.path == *rel_posix)
            }
        };
        if !is_unchanged {
            changed_entries.push((repo.clone(), rel_posix.clone(), loc, disk_state));
        }
    }

    if changed_entries.is_empty() {
        return Ok(IncrementalRefreshOutcome {
            snapshot: None,
            did_full: false,
            search_compacted: false,
        });
    }

    let mut files = prev.files.clone();
    let mut path_index = prev.path_index.clone();
    let mut stem_index = prev.stem_index.clone();
    let mut diags_arc = Arc::clone(&prev.diagnostics);
    let mut indexed_symlinks = prev.indexed_symlinks.clone();
    let mut recall_arc = Arc::clone(&prev.recall_index);
    let mut search_arc = Arc::clone(&prev.search);
    let search = Arc::make_mut(&mut search_arc);
    let mut topology_keys_changed = false;
    let mut touched_in_place: Vec<Locator> = Vec::with_capacity(changed_entries.len());

    let mut link_indexes = MutableLinkIndexes {
        path_index: &mut path_index,
        stem_index: &mut stem_index,
    };

    for (repo, rel_posix, loc, disk_state) in changed_entries {
        let had_file = prev.files.contains_key(&loc);
        indexed_symlinks.remove(&loc);

        if diags_arc
            .iter()
            .any(|d| d.repo == repo && d.path == rel_posix)
        {
            Arc::make_mut(&mut diags_arc).retain(|d| !(d.repo == repo && d.path == rel_posix));
        }

        let TargetDiskState::Present {
            bytes,
            sha256,
            is_symlink,
        } = disk_state
        else {
            if had_file {
                topology_keys_changed = true;
                files.remove(&loc);
                link_indexes.remove_locator(&loc);
            }
            if recall_arc.contains_key(&loc) {
                Arc::make_mut(&mut recall_arc).remove(&loc);
            }
            search.remove_document(&loc);
            continue;
        };
        if is_symlink {
            indexed_symlinks.insert(loc.clone());
        }

        let short_hash = WriteGuardHash::of_bytes(&bytes).to_hex();
        match parse_document(&bytes) {
            Ok(doc) => {
                let diags = prev.registry.validate_document(&repo, &rel_posix, &doc);
                if !diags.is_empty() {
                    Arc::make_mut(&mut diags_arc).extend(diags);
                }
                let raw_text = String::from_utf8(bytes)
                    .unwrap_or_default()
                    .into_boxed_str();
                let description =
                    doc.frontmatter
                        .as_ref()
                        .and_then(|fm| match fm.get("description") {
                            Some(FrontmatterValue::String(s)) => Some(s.clone()),
                            _ => None,
                        });
                let declared_type = doc
                    .frontmatter
                    .as_ref()
                    .and_then(|fm| match fm.get("type") {
                        Some(FrontmatterValue::String(s)) => Some(s.clone()),
                        _ => None,
                    });
                if !had_file {
                    topology_keys_changed = true;
                    link_indexes.insert_locator(&loc);
                } else {
                    touched_in_place.push(loc.clone());
                }
                let indexed = Arc::new(IndexedFile {
                    locator: loc.clone(),
                    sha256,
                    short_hash,
                    size_bytes: raw_text.len(),
                    raw_text,
                    doc,
                    description,
                    declared_type,
                });
                let (kw, sq) = extract_enrichment_fields(&indexed);
                let fresh = extract_freshness_meta(&indexed);
                search.upsert_rich_document(SearchDocInput {
                    locator: loc.clone(),
                    body: indexed.body(),
                    description: indexed.description.as_deref().unwrap_or(""),
                    keywords: &kw,
                    search_questions: &sq,
                    freshness: fresh,
                });
                let recall_meta = extract_note_recall_meta(&indexed.doc);
                if recall_arc.get(&loc) != Some(&recall_meta) {
                    Arc::make_mut(&mut recall_arc).insert(loc.clone(), recall_meta);
                }
                files.insert(loc, indexed);
            }
            Err(_) => {
                if had_file {
                    topology_keys_changed = true;
                    files.remove(&loc);
                    link_indexes.remove_locator(&loc);
                }
                if recall_arc.contains_key(&loc) {
                    Arc::make_mut(&mut recall_arc).remove(&loc);
                }
                search.remove_document(&loc);
                Arc::make_mut(&mut diags_arc).push(Diagnostic {
                    repo,
                    path: rel_posix,
                    byte_start: 0,
                    code: "invalid-utf8".to_owned(),
                    severity: Severity::Error,
                    message: "file contains invalid UTF-8 bytes".to_owned(),
                });
            }
        }
    }

    let lookup = IncrementalLookup {
        prev,
        files: &files,
        path_index: &path_index,
        stem_index: &stem_index,
    };
    let graph = rebuild_incremental_graph(&lookup, &touched_in_place, topology_keys_changed);

    let today_days = current_utc_epoch_days();
    let search_compacted = search.needs_compaction();
    if search_compacted {
        search_arc = Arc::new(build_rich_search_index(
            &files,
            today_days,
            prev.search.config(),
        ));
    } else {
        search.set_default_reference_days(today_days);
    }

    Ok(IncrementalRefreshOutcome {
        snapshot: Some(VaultSnapshot {
            generation,
            members: Arc::clone(&prev.members),
            files,
            registry: Arc::clone(&prev.registry),
            graph,
            search: search_arc,
            diagnostics: diags_arc,
            path_index,
            stem_index,
            indexed_symlinks,
            member_paths: Arc::clone(&prev.member_paths),
            recall_index: recall_arc,
        }),
        did_full: false,
        search_compacted,
    })
}

#[derive(Clone, Debug)]
pub(crate) struct WorkspaceManifestEntry {
    pub(crate) name: String,
    pub(crate) path: String,
    pub(crate) role: String,
}

pub(crate) fn parse_workspace_yaml_entries(raw: &str) -> Vec<WorkspaceManifestEntry> {
    let Ok(docs) = Yaml::load_from_str(raw) else {
        return Vec::new();
    };
    let Some(Yaml::Mapping(root)) = docs.first() else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for (k, v) in root {
        let Yaml::Value(Scalar::String(ks)) = k else {
            continue;
        };
        if ks.as_ref() != "members" {
            continue;
        }
        let Yaml::Sequence(seq) = v else {
            continue;
        };
        for item in seq {
            let Yaml::Mapping(m) = item else {
                continue;
            };
            let mut name = None;
            let mut path = None;
            let mut role = "own".to_owned();
            for (mk, mv) in m {
                let (Yaml::Value(Scalar::String(mks)), Yaml::Value(Scalar::String(mvs))) = (mk, mv)
                else {
                    continue;
                };
                match mks.as_ref() {
                    "name" => name = Some(mvs.to_string()),
                    "path" => path = Some(mvs.to_string()),
                    "role" => role = mvs.to_string(),
                    _ => {}
                }
            }
            if let (Some(n), Some(p)) = (name, path)
                && !n.is_empty()
                && !p.is_empty()
            {
                entries.push(WorkspaceManifestEntry {
                    name: n,
                    path: p,
                    role,
                });
            }
        }
    }
    entries
}

pub(crate) fn resolve_confined_member_path(
    workspace_root: &Path,
    rel_or_dot: &str,
) -> Result<PathBuf, StoreError> {
    let p = Path::new(rel_or_dot);
    if p.is_absolute() {
        return Err(StoreError::InvalidEdit(format!(
            "member path '{rel_or_dot}' must be relative to workspace root"
        )));
    }
    for c in p.components() {
        if matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return Err(StoreError::SymlinkEscape(format!(
                "member path '{rel_or_dot}' escapes workspace root"
            )));
        }
    }
    let joined = workspace_root.join(p);
    let canonical = fs::canonicalize(&joined)
        .map_err(|e| StoreError::NotFound(format!("member path '{rel_or_dot}': {e}")))?;
    if !canonical.starts_with(workspace_root) {
        return Err(StoreError::SymlinkEscape(format!(
            "member path '{rel_or_dot}' escapes workspace root via symlink"
        )));
    }
    Ok(canonical)
}

pub(crate) struct ParsedRepoPaths {
    pub paths: MemberPaths,
    pub memory_root_valid: bool,
}

impl Default for ParsedRepoPaths {
    fn default() -> Self {
        Self {
            paths: MemberPaths::default(),
            memory_root_valid: true,
        }
    }
}

/// Parse optional `memory_root`, `code_root`, and `audit_only_paths` from `.2brain/repo.yaml`
/// (`ADR-0015` / `spec/04`), emitting fail-closed `Diagnostic` entries on invalid values.
pub(crate) fn parse_repo_manifest_paths_from_str(
    repo_name: &str,
    raw_yaml: &str,
    diags: &mut Vec<Diagnostic>,
) -> ParsedRepoPaths {
    let mut out = ParsedRepoPaths::default();
    let Ok(docs) = Yaml::load_from_str(raw_yaml) else {
        return out;
    };
    let Some(Yaml::Mapping(map)) = docs.first() else {
        return out;
    };
    for (k, v) in map {
        let Yaml::Value(Scalar::String(key)) = k else {
            continue;
        };
        match key.as_ref() {
            "memory_root" => {
                if !apply_manifest_subpath(
                    (repo_name, "memory_root"),
                    v,
                    &mut out.paths.note_root_rel,
                    diags,
                ) {
                    out.memory_root_valid = false;
                }
            }
            "code_root" => {
                let mut parsed: Option<String> = None;
                let _ = apply_manifest_subpath((repo_name, "code_root"), v, &mut parsed, diags);
                out.paths.code_root_rel = parsed.unwrap_or_else(|| ".".to_owned());
            }
            "audit_only_paths" => {
                if let Yaml::Sequence(seq) = v {
                    let mut paths = Vec::new();
                    for item in seq {
                        if let Yaml::Value(Scalar::String(s)) = item {
                            let trimmed = s.trim().trim_start_matches("./");
                            if !trimmed.is_empty() {
                                paths.push(trimmed.to_owned());
                            }
                        }
                    }
                    if !paths.is_empty() {
                        out.paths.audit_only_paths = paths;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn apply_manifest_subpath(
    (repo_name, field): (&str, &str),
    val: &Yaml<'_>,
    dest: &mut Option<String>,
    diags: &mut Vec<Diagnostic>,
) -> bool {
    let Yaml::Value(Scalar::String(raw)) = val else {
        diags.push(Diagnostic {
            repo: repo_name.to_owned(),
            path: ".2brain/repo.yaml".to_owned(),
            byte_start: 0,
            code: "invalid-repo-manifest".to_owned(),
            severity: Severity::Error,
            message: format!("{field} in .2brain/repo.yaml must be a string"),
        });
        return false;
    };
    match normalize_member_subpath(raw.as_ref(), field) {
        Ok(norm) => {
            *dest = norm;
            true
        }
        Err(msg) => {
            diags.push(Diagnostic {
                repo: repo_name.to_owned(),
                path: ".2brain/repo.yaml".to_owned(),
                byte_start: 0,
                code: "invalid-repo-manifest".to_owned(),
                severity: Severity::Error,
                message: msg,
            });
            false
        }
    }
}

fn read_repo_manifest_paths(
    canonical_root: &Path,
    repo_name: &str,
    diags: &mut Vec<Diagnostic>,
) -> ParsedRepoPaths {
    let manifest = canonical_root.join(".2brain/repo.yaml");
    let Ok(Some(bytes)) = confined_read_bytes(canonical_root, &manifest) else {
        return ParsedRepoPaths::default();
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return ParsedRepoPaths::default();
    };
    parse_repo_manifest_paths_from_str(repo_name, text, diags)
}

fn resolve_scoped_note_root(
    member_root: &Path,
    repo_name: &str,
    parsed: &ParsedRepoPaths,
    diags: &mut Vec<Diagnostic>,
) -> Result<Option<PathBuf>, FsError> {
    if !parsed.memory_root_valid {
        return Ok(None);
    }
    let Some(rel) = parsed.paths.note_root_prefix() else {
        return Ok(Some(member_root.to_path_buf()));
    };
    let member_fd = open(
        member_root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|errno| FsError::Io {
        path: member_root.to_path_buf(),
        source: std::io::Error::from_raw_os_error(errno.raw_os_error()),
    })?;
    match open_confined_subdir_nofollow(member_fd.as_fd(), rel, member_root) {
        Ok(Some(_dir_fd)) => Ok(Some(member_root.join(rel))),
        Ok(None) | Err(FsError::SymlinkEscape(_)) => {
            diags.push(Diagnostic {
                repo: repo_name.to_owned(),
                path: rel.to_owned(),
                byte_start: 0,
                code: "invalid-memory-root".to_owned(),
                severity: Severity::Error,
                message: format!(
                    "memory_root '{rel}' is missing, not a directory, or contains a symlink"
                ),
            });
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

fn read_repo_deps(canonical_root: &Path) -> Vec<String> {
    let manifest = canonical_root.join(".2brain/repo.yaml");
    let Ok(Some(bytes)) = confined_read_bytes(canonical_root, &manifest) else {
        return Vec::new();
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Vec::new();
    };
    let Ok(docs) = Yaml::load_from_str(text) else {
        return Vec::new();
    };
    let Some(Yaml::Mapping(map)) = docs.first() else {
        return Vec::new();
    };
    let mut deps = Vec::new();
    for (k, v) in map {
        if let (Yaml::Value(Scalar::String(ks)), Yaml::Sequence(seq)) = (k, v)
            && ks.as_ref() == "deps"
        {
            for item in seq {
                match item {
                    Yaml::Value(Scalar::String(s)) => deps.push(s.to_string()),
                    Yaml::Mapping(m) => {
                        for (mk, mv) in m {
                            if let (
                                Yaml::Value(Scalar::String(mks)),
                                Yaml::Value(Scalar::String(mvs)),
                            ) = (mk, mv)
                                && mks.as_ref() == "name"
                            {
                                deps.push(mvs.to_string());
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    deps.sort();
    deps.dedup();
    deps
}

pub(crate) fn load_snapshot_inner(
    root: &Path,
    generation: Generation,
) -> Result<(FsWorkspaceStore, VaultSnapshot), FsError> {
    let canonical_root = fs::canonicalize(root).map_err(|source| FsError::Io {
        path: root.to_path_buf(),
        source,
    })?;

    let mut all_diags: Vec<Diagnostic> = Vec::new();
    let mut utf8_errors = 0usize;

    // Discover members: multi-member `workspace.yaml` if present, otherwise single primary repo.
    let mut member_specs: Vec<(String, PathBuf, String)> = Vec::new();
    let ws_yaml = canonical_root.join("workspace.yaml");
    let mut ws_yaml_valid_text: Option<String> = None;
    let mut ws_manifest_invalid = false;
    if let Some(bytes) = confined_read_bytes(&canonical_root, &ws_yaml)? {
        match String::from_utf8(bytes) {
            Ok(text) => match Yaml::load_from_str(&text) {
                Ok(docs) => match docs.first() {
                    Some(Yaml::Mapping(_)) => {
                        for entry in parse_workspace_yaml_entries(&text) {
                            match resolve_confined_member_path(&canonical_root, &entry.path) {
                                Ok(member_dir) if member_dir.is_dir() => {
                                    member_specs.push((entry.name, member_dir, entry.role));
                                }
                                Ok(_) | Err(_) => {
                                    all_diags.push(Diagnostic {
                                        repo: entry.name,
                                        path: "workspace.yaml".to_owned(),
                                        byte_start: 0,
                                        code: "invalid-workspace-member".to_owned(),
                                        severity: Severity::Error,
                                        message: format!(
                                            "workspace member path '{}' is missing or escapes workspace root",
                                            entry.path
                                        ),
                                    });
                                }
                            }
                        }
                        ws_yaml_valid_text = Some(text);
                    }
                    None => {}
                    Some(_) => {
                        ws_manifest_invalid = true;
                        all_diags.push(Diagnostic {
                            repo: "workspace".to_owned(),
                            path: "workspace.yaml".to_owned(),
                            byte_start: 0,
                            code: "invalid-workspace-manifest".to_owned(),
                            severity: Severity::Error,
                            message: "workspace.yaml root must be a YAML mapping".to_owned(),
                        });
                    }
                },
                Err(err) => {
                    ws_manifest_invalid = true;
                    all_diags.push(Diagnostic {
                        repo: "workspace".to_owned(),
                        path: "workspace.yaml".to_owned(),
                        byte_start: 0,
                        code: "invalid-workspace-manifest".to_owned(),
                        severity: Severity::Error,
                        message: format!("failed to parse workspace.yaml: {err}"),
                    });
                }
            },
            Err(_) => {
                ws_manifest_invalid = true;
                utf8_errors += 1;
                all_diags.push(Diagnostic {
                    repo: "workspace".to_owned(),
                    path: "workspace.yaml".to_owned(),
                    byte_start: 0,
                    code: "invalid-utf8".to_owned(),
                    severity: Severity::Error,
                    message: "workspace.yaml contains invalid UTF-8 bytes".to_owned(),
                });
            }
        }
    }

    if member_specs.is_empty() && !ws_manifest_invalid {
        let repo_name = read_repo_name(&canonical_root)?.unwrap_or_else(|| {
            canonical_root
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("workspace")
                .to_owned()
        });
        member_specs.push((repo_name, canonical_root.clone(), "primary".to_owned()));
    }

    let mut registry = SchemaRegistry::new();
    let mut files: BTreeMap<Locator, Arc<IndexedFile>> = BTreeMap::new();
    let mut path_index: BTreeMap<(String, String), Locator> = BTreeMap::new();
    let mut stem_index: BTreeMap<(String, String), Vec<Locator>> = BTreeMap::new();
    let mut indexed_symlinks: std::collections::BTreeSet<Locator> =
        std::collections::BTreeSet::new();
    let mut members: BTreeMap<String, MemberMeta> = BTreeMap::new();
    let mut member_paths_map: BTreeMap<String, MemberPaths> = BTreeMap::new();
    let mut recall_index: BTreeMap<Locator, NoteRecallMeta> = BTreeMap::new();
    let mut store_members: BTreeMap<String, PathBuf> = BTreeMap::new();

    for (repo_name, member_root, role) in member_specs {
        store_members.insert(repo_name.clone(), member_root.clone());
        let gitignore =
            load_ignore_rules(&member_root, &repo_name, &mut all_diags, &mut utf8_errors)?;
        let parsed_paths = read_repo_manifest_paths(&member_root, &repo_name, &mut all_diags);
        member_paths_map.insert(repo_name.clone(), parsed_paths.paths.clone());
        let Some(note_root) =
            resolve_scoped_note_root(&member_root, &repo_name, &parsed_paths, &mut all_diags)?
        else {
            let deps = read_repo_deps(&member_root);
            members.insert(
                repo_name.clone(),
                MemberMeta {
                    repo: repo_name,
                    root: member_root.display().to_string(),
                    role,
                    deps,
                },
            );
            continue;
        };

        let type_dir = note_root.join("type");
        if let Some(real_type_dir) = confined_dir(&note_root, &type_dir)? {
            let mut type_entries: Vec<PathBuf> = fs::read_dir(&real_type_dir)
                .map_err(|source| FsError::Io {
                    path: real_type_dir.clone(),
                    source,
                })?
                .filter_map(|e| e.ok().map(|entry| entry.path()))
                .collect();
            type_entries.sort();

            for path in type_entries {
                let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                let Some(stem) = fname.strip_suffix(".type.yaml") else {
                    continue;
                };
                if gitignore
                    .matched_path_or_any_parents(&path, false)
                    .is_ignore()
                {
                    continue;
                }
                let rel_posix = rel_posix_path(&note_root, &path);
                match confined_read_bytes(&note_root, &path) {
                    Ok(Some(bytes)) => match std::str::from_utf8(&bytes) {
                        Ok(raw) => match parse_type_def(&repo_name, stem, raw) {
                            Ok(def) => registry.insert(def),
                            Err(err) => all_diags.push(Diagnostic {
                                repo: repo_name.clone(),
                                path: rel_posix,
                                byte_start: 0,
                                code: "invalid-type-def".to_owned(),
                                severity: Severity::Error,
                                message: err.to_string(),
                            }),
                        },
                        Err(_) => all_diags.push(Diagnostic {
                            repo: repo_name.clone(),
                            path: rel_posix,
                            byte_start: 0,
                            code: "invalid-utf8".to_owned(),
                            severity: Severity::Error,
                            message: "type definition contains invalid UTF-8 bytes".to_owned(),
                        }),
                    },
                    Ok(None) => {}
                    Err(FsError::SymlinkEscape(_)) => all_diags.push(Diagnostic {
                        repo: repo_name.clone(),
                        path: rel_posix,
                        byte_start: 0,
                        code: "symlink-escape".to_owned(),
                        severity: Severity::Error,
                        message: "type definition symlink escapes member root".to_owned(),
                    }),
                    Err(FsError::Io { source, .. }) => all_diags.push(Diagnostic {
                        repo: repo_name.clone(),
                        path: rel_posix,
                        byte_start: 0,
                        code: "type-read-error".to_owned(),
                        severity: Severity::Error,
                        message: format!("failed to read type definition: {source}"),
                    }),
                    Err(FsError::InvalidGitRef(msg)) => all_diags.push(Diagnostic {
                        repo: repo_name.clone(),
                        path: rel_posix,
                        byte_start: 0,
                        code: "type-read-error".to_owned(),
                        severity: Severity::Error,
                        message: msg,
                    }),
                }
            }
        }

        let mut stack = vec![note_root.clone()];
        while let Some(dir) = stack.pop() {
            let mut dir_entries: Vec<fs::DirEntry> = Vec::new();
            for entry in fs::read_dir(&dir).map_err(|source| FsError::Io {
                path: dir.clone(),
                source,
            })? {
                dir_entries.push(entry.map_err(|source| FsError::Io {
                    path: dir.clone(),
                    source,
                })?);
            }
            dir_entries.sort_by_key(|e| e.file_name());

            for entry in dir_entries {
                let path = entry.path();
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str == ".git" {
                    continue;
                }
                if dir == member_root.join(".2brain") && name_str == "engine" {
                    continue;
                }
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                let is_dir = ft.is_dir();
                if gitignore
                    .matched_path_or_any_parents(&path, is_dir)
                    .is_ignore()
                {
                    continue;
                }
                if ft.is_symlink() {
                    if !is_confined(&note_root, &path)? {
                        continue;
                    }
                    if path.is_dir() {
                        continue;
                    }
                }
                if is_dir {
                    stack.push(path);
                } else if path.extension().and_then(|e| e.to_str()) == Some("md") {
                    let Ok(rel) = path.strip_prefix(&note_root) else {
                        continue;
                    };
                    let rel_posix = rel.to_string_lossy().replace('\\', "/");
                    let Ok(loc) = Locator::new(&repo_name, &rel_posix) else {
                        continue;
                    };
                    let bytes = match confined_read_bytes(&note_root, &path) {
                        Ok(Some(b)) => b,
                        Ok(None) | Err(FsError::SymlinkEscape(_)) => continue,
                        Err(err) => return Err(err),
                    };
                    if bytes.iter().take(8192).any(|&b| b == 0) {
                        continue;
                    }
                    if ft.is_symlink() {
                        indexed_symlinks.insert(loc.clone());
                    }
                    let sha256 = RevisionDigest::of_bytes(&bytes);
                    let short_hash = WriteGuardHash::of_bytes(&bytes).to_hex();
                    match parse_document(&bytes) {
                        Ok(doc) => {
                            let diags = registry.validate_document(&repo_name, &rel_posix, &doc);
                            all_diags.extend(diags);
                            let raw_text = String::from_utf8(bytes)
                                .unwrap_or_default()
                                .into_boxed_str();
                            let description = doc.frontmatter.as_ref().and_then(|fm| {
                                match fm.get("description") {
                                    Some(FrontmatterValue::String(s)) => Some(s.clone()),
                                    _ => None,
                                }
                            });
                            let declared_type =
                                doc.frontmatter
                                    .as_ref()
                                    .and_then(|fm| match fm.get("type") {
                                        Some(FrontmatterValue::String(s)) => Some(s.clone()),
                                        _ => None,
                                    });
                            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                                stem_index
                                    .entry((repo_name.clone(), stem.to_owned()))
                                    .or_default()
                                    .push(loc.clone());
                            }
                            path_index.insert((repo_name.clone(), rel_posix.clone()), loc.clone());
                            if let Some(no_ext) = rel_posix.strip_suffix(".md") {
                                path_index
                                    .insert((repo_name.clone(), no_ext.to_owned()), loc.clone());
                            }
                            recall_index.insert(loc.clone(), extract_note_recall_meta(&doc));
                            files.insert(
                                loc.clone(),
                                Arc::new(IndexedFile {
                                    locator: loc,
                                    sha256,
                                    short_hash,
                                    size_bytes: raw_text.len(),
                                    raw_text,
                                    doc,
                                    description,
                                    declared_type,
                                }),
                            );
                        }
                        Err(_) => {
                            all_diags.push(Diagnostic {
                                repo: repo_name.clone(),
                                path: rel_posix,
                                byte_start: 0,
                                code: "invalid-utf8".to_owned(),
                                severity: Severity::Error,
                                message: "file contains invalid UTF-8 bytes".to_owned(),
                            });
                        }
                    }
                }
            }
        }

        let mut deps = read_repo_deps(&member_root);
        for d in registry.deps_of(&repo_name) {
            if !deps.contains(&d) {
                deps.push(d);
            }
        }
        deps.sort();
        members.insert(
            repo_name.clone(),
            MemberMeta {
                repo: repo_name,
                root: member_root.display().to_string(),
                role,
                deps,
            },
        );
    }

    for matches in stem_index.values_mut() {
        matches.sort();
    }

    let mut locators = Vec::with_capacity(files.len());
    let mut edges: Vec<(Locator, Locator, EdgeKind)> = Vec::new();
    for (loc, file) in &files {
        locators.push(loc.clone());
        collect_note_edges(
            loc,
            &file.doc,
            |repo| members.contains_key(repo),
            |repo, target| path_index.get(&(repo.to_owned(), target.to_owned())),
            |repo, target| {
                stem_index
                    .get(&(repo.to_owned(), target.to_owned()))
                    .map(Vec::as_slice)
            },
            &mut edges,
            None,
        );
    }

    let graph = TypedLinkGraph::build(locators, &edges);
    let search_config = resolve_workspace_search_config(
        &canonical_root,
        ws_yaml_valid_text.as_deref(),
        &members,
        &mut all_diags,
    )?;
    let search = build_rich_search_index(&files, current_utc_epoch_days(), search_config);

    let store =
        FsWorkspaceStore::multi_with_paths(canonical_root, store_members, member_paths_map.clone());
    let snapshot = VaultSnapshot {
        generation,
        members: Arc::new(members),
        files,
        registry: Arc::new(registry),
        graph: Arc::new(graph),
        search: Arc::new(search),
        diagnostics: Arc::new(all_diags),
        path_index,
        stem_index,
        indexed_symlinks,
        member_paths: Arc::new(member_paths_map),
        recall_index: Arc::new(recall_index),
    };

    Ok((store, snapshot))
}

pub(crate) struct CheckLinkDiagSink<'a> {
    repo_name: &'a str,
    broken_links: &'a mut usize,
    ambiguous_links: &'a mut usize,
    unresolved_qualified_links: &'a mut usize,
    all_diags: &'a mut Vec<Diagnostic>,
}

/// Shared edge collector across all 4 graph builders (`load_snapshot_inner`,
/// `refresh_snapshot_incremental`, `load_snapshot_at_git_ref`, `check_workspace_inner`).
///
/// 1. Resolves `doc.wikilinks` (which already classify top-level `supersedes`/`conflicts_with`
///    `[[...]]` frontmatter links as `EdgeKind::Supersedes` / `EdgeKind::ConflictsWith`).
/// 2. Scans bare-string top-level `supersedes` / `conflicts_with` frontmatter entries (without
///    `[[`) under Rules #4/#18/#28 (in-scope repo, unambiguous single stem match, deduplicated
///    against step 1).
pub(crate) fn collect_note_edges<'a, FRepo, FPath, FStem>(
    loc: &Locator,
    doc: &ParsedDocument,
    mut has_repo: FRepo,
    mut lookup_path: FPath,
    mut lookup_stem: FStem,
    edges: &mut Vec<(Locator, Locator, EdgeKind)>,
    mut diag_sink: Option<&mut CheckLinkDiagSink<'_>>,
) where
    FRepo: FnMut(&str) -> bool,
    FPath: FnMut(&str, &str) -> Option<&'a Locator>,
    FStem: FnMut(&str, &str) -> Option<&'a [Locator]>,
{
    let mut emitted_semantic: BTreeSet<(Locator, EdgeKind)> = BTreeSet::new();

    for link in &doc.wikilinks {
        let target_repo = link.repo.as_deref().unwrap_or(&loc.repo);
        if !has_repo(target_repo) {
            if let Some(sink) = diag_sink.as_deref_mut()
                && let Some(explicit) = &link.repo
            {
                *sink.unresolved_qualified_links += 1;
                sink.all_diags.push(Diagnostic {
                    repo: sink.repo_name.to_owned(),
                    path: loc.path.clone(),
                    byte_start: link.byte_start,
                    code: "unresolved-qualified-link".to_owned(),
                    severity: Severity::Warning,
                    message: format!(
                        "qualified wikilink '[[{}::{}]]' references repository '{}' outside single-member scope",
                        link.target, explicit, explicit
                    ),
                });
            }
            continue;
        }
        if let Some(target_loc) = lookup_path(target_repo, &link.target) {
            if !matches!(link.kind, EdgeKind::Supersedes | EdgeKind::ConflictsWith)
                || emitted_semantic.insert((target_loc.clone(), link.kind))
            {
                edges.push((loc.clone(), target_loc.clone(), link.kind));
            }
        } else if let Some(matches) = lookup_stem(target_repo, &link.target) {
            if matches.len() == 1 {
                if !matches!(link.kind, EdgeKind::Supersedes | EdgeKind::ConflictsWith)
                    || emitted_semantic.insert((matches[0].clone(), link.kind))
                {
                    edges.push((loc.clone(), matches[0].clone(), link.kind));
                }
            } else if let Some(sink) = diag_sink.as_deref_mut() {
                *sink.ambiguous_links += 1;
                sink.all_diags.push(Diagnostic {
                    repo: sink.repo_name.to_owned(),
                    path: loc.path.clone(),
                    byte_start: link.byte_start,
                    code: "ambiguous-link".to_owned(),
                    severity: Severity::Warning,
                    message: format!(
                        "wikilink '[[{}]]' matches {} files; qualify with relative path",
                        link.target,
                        matches.len()
                    ),
                });
            }
        } else if let Some(sink) = diag_sink.as_deref_mut() {
            *sink.broken_links += 1;
        }
    }

    let Some(fm) = doc.frontmatter.as_ref() else {
        return;
    };
    for (field, kind) in [
        ("supersedes", EdgeKind::Supersedes),
        ("conflicts_with", EdgeKind::ConflictsWith),
    ] {
        let Some(val) = fm.get(field) else {
            continue;
        };
        let mut raw_strings: Vec<&str> = Vec::new();
        match val {
            FrontmatterValue::String(s) => raw_strings.push(s.as_str()),
            FrontmatterValue::Seq(items) => {
                for item in items {
                    if let FrontmatterValue::String(s) = item {
                        raw_strings.push(s.as_str());
                    }
                }
            }
            _ => {}
        }
        for raw in raw_strings {
            if raw.contains("[[") {
                continue;
            }
            let cleaned = raw
                .trim()
                .split('|')
                .next()
                .unwrap_or("")
                .split('#')
                .next()
                .unwrap_or("")
                .trim();
            if cleaned.is_empty() {
                continue;
            }
            let (target_str, target_repo) = match cleaned.split_once("::") {
                Some((t, r)) => {
                    let r_trimmed = r.trim();
                    let repo = if r_trimmed.is_empty() {
                        loc.repo.as_str()
                    } else {
                        r_trimmed
                    };
                    (t.trim(), repo)
                }
                None => (cleaned, loc.repo.as_str()),
            };
            if target_str.is_empty() || !has_repo(target_repo) {
                continue;
            }
            let resolved = if let Some(target_loc) = lookup_path(target_repo, target_str) {
                Some(target_loc)
            } else if let Some(matches) = lookup_stem(target_repo, target_str)
                && matches.len() == 1
            {
                Some(&matches[0])
            } else {
                None
            };
            if let Some(target_loc) = resolved
                && emitted_semantic.insert((target_loc.clone(), kind))
            {
                edges.push((loc.clone(), target_loc.clone(), kind));
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct CheckSummary {
    pub repo_name: String,
    pub types_loaded: usize,
    pub markdown_files: usize,
    pub schema_diagnostics: usize,
    pub broken_links: usize,
    pub ambiguous_links: usize,
    pub unresolved_qualified_links: usize,
    pub utf8_errors: usize,
    pub symlink_refusals: usize,
    pub diagnostics: Vec<Diagnostic>,
    pub shape: GraphShape,
    pub health: GraphHealth,
    pub top_hubs: Vec<HubRow>,
}

/// Read-only scan, parse, validate, and CSR graph build for a single folder-repo.
pub fn check_workspace(root: &Path) -> Result<CheckSummary, FsError> {
    check_workspace_inner(root, None).map(|(summary, _)| summary)
}

/// Single-pass read-only scan, parse, validate, CSR graph build, and frontmatter description
/// audit for a single folder-repo (zero second disk scan, zero BM25 build).
pub fn check_workspace_with_descriptions(
    root: &Path,
    description_limit: usize,
) -> Result<(CheckSummary, tb_app::ingest::DescriptionAuditReport), FsError> {
    let (summary, desc) = check_workspace_inner(root, Some(description_limit))?;
    Ok((summary, desc.expect("description_limit was Some")))
}

fn check_workspace_inner(
    root: &Path,
    description_limit: Option<usize>,
) -> Result<(CheckSummary, Option<tb_app::ingest::DescriptionAuditReport>), FsError> {
    let canonical_root = fs::canonicalize(root).map_err(|source| FsError::Io {
        path: root.to_path_buf(),
        source,
    })?;

    let mut all_diags: Vec<Diagnostic> = Vec::new();
    let mut utf8_errors = 0usize;
    let mut symlink_refusals = 0usize;

    // 0. Read .2brain/repo.yaml and .2brain/ignore strictly inside canonical_root (SEM-18).
    let repo_name = read_repo_name(&canonical_root)?.unwrap_or_else(|| {
        canonical_root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("workspace")
            .to_owned()
    });
    let gitignore = load_ignore_rules(
        &canonical_root,
        &repo_name,
        &mut all_diags,
        &mut utf8_errors,
    )?;
    let parsed_paths = read_repo_manifest_paths(&canonical_root, &repo_name, &mut all_diags);
    let Some(note_root) =
        resolve_scoped_note_root(&canonical_root, &repo_name, &parsed_paths, &mut all_diags)?
    else {
        all_diags.sort();
        let empty_graph = TypedLinkGraph::build(Vec::new(), &[]);
        let desc_report = description_limit.map(|desc_limit| {
            tb_app::ingest::audit_descriptions_iter(
                std::iter::empty::<(&Locator, Option<&str>, &str)>(),
                desc_limit,
            )
        });
        return Ok((
            CheckSummary {
                repo_name,
                types_loaded: 0,
                markdown_files: 0,
                schema_diagnostics: 0,
                broken_links: 0,
                ambiguous_links: 0,
                unresolved_qualified_links: 0,
                utf8_errors,
                symlink_refusals,
                diagnostics: all_diags,
                shape: empty_graph.shape(),
                health: empty_graph.health(),
                top_hubs: Vec::new(),
            },
            desc_report,
        ));
    };

    // 1. Load type/*.type.yaml (confined, strict UTF-8, explicit schema diagnostics on failure).
    let mut registry = SchemaRegistry::new();
    let type_dir = note_root.join("type");
    if let Some(real_type_dir) = confined_dir(&note_root, &type_dir)? {
        let mut type_entries: Vec<PathBuf> = fs::read_dir(&real_type_dir)
            .map_err(|source| FsError::Io {
                path: real_type_dir.clone(),
                source,
            })?
            .filter_map(|e| e.ok().map(|entry| entry.path()))
            .collect();
        type_entries.sort();

        for path in type_entries {
            let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(stem) = fname.strip_suffix(".type.yaml") else {
                continue;
            };
            if gitignore
                .matched_path_or_any_parents(&path, false)
                .is_ignore()
            {
                continue;
            }
            let rel_posix = rel_posix_path(&note_root, &path);
            match confined_read_bytes(&note_root, &path) {
                Ok(Some(bytes)) => match std::str::from_utf8(&bytes) {
                    Ok(raw) => match parse_type_def(&repo_name, stem, raw) {
                        Ok(def) => registry.insert(def),
                        Err(err) => {
                            all_diags.push(Diagnostic {
                                repo: repo_name.clone(),
                                path: rel_posix,
                                byte_start: 0,
                                code: "invalid-type-def".to_owned(),
                                severity: Severity::Error,
                                message: err.to_string(),
                            });
                        }
                    },
                    Err(_) => {
                        utf8_errors += 1;
                        all_diags.push(Diagnostic {
                            repo: repo_name.clone(),
                            path: rel_posix,
                            byte_start: 0,
                            code: "invalid-utf8".to_owned(),
                            severity: Severity::Error,
                            message: "type definition contains invalid UTF-8 bytes".to_owned(),
                        });
                    }
                },
                Ok(None) => {}
                Err(FsError::SymlinkEscape(_)) => {
                    symlink_refusals += 1;
                    all_diags.push(Diagnostic {
                        repo: repo_name.clone(),
                        path: rel_posix,
                        byte_start: 0,
                        code: "symlink-escape".to_owned(),
                        severity: Severity::Error,
                        message: "type definition symlink escapes member root".to_owned(),
                    });
                }
                Err(FsError::Io { source, .. }) => {
                    all_diags.push(Diagnostic {
                        repo: repo_name.clone(),
                        path: rel_posix,
                        byte_start: 0,
                        code: "type-read-error".to_owned(),
                        severity: Severity::Error,
                        message: format!("failed to read type definition: {source}"),
                    });
                }
                Err(FsError::InvalidGitRef(msg)) => {
                    all_diags.push(Diagnostic {
                        repo: repo_name.clone(),
                        path: rel_posix,
                        byte_start: 0,
                        code: "type-read-error".to_owned(),
                        severity: Severity::Error,
                        message: msg,
                    });
                }
            }
        }
    } else if fs::symlink_metadata(&type_dir).is_ok() {
        // `type` exists as an escaping symlink or broken symlink.
        let meta = fs::symlink_metadata(&type_dir).map_err(|source| FsError::Io {
            path: type_dir.clone(),
            source,
        })?;
        if meta.file_type().is_symlink() {
            symlink_refusals += 1;
            all_diags.push(Diagnostic {
                repo: repo_name.clone(),
                path: "type".to_owned(),
                byte_start: 0,
                code: "symlink-escape".to_owned(),
                severity: Severity::Error,
                message: "type directory symlink escapes member root".to_owned(),
            });
        }
    }

    // 2. Walk markdown files (excluding .git, .2brain/engine, and .2brain/ignore patterns).
    let mut stack = vec![note_root.clone()];
    let mut parsed_files: Vec<(Locator, ParsedDocument, Option<String>)> = Vec::new();
    let mut stem_index: HashMap<String, Vec<Locator>> = HashMap::new();
    let mut path_index: HashMap<String, Locator> = HashMap::new();

    while let Some(dir) = stack.pop() {
        let mut dir_entries: Vec<fs::DirEntry> = Vec::new();
        for entry in fs::read_dir(&dir).map_err(|source| FsError::Io {
            path: dir.clone(),
            source,
        })? {
            dir_entries.push(entry.map_err(|source| FsError::Io {
                path: dir.clone(),
                source,
            })?);
        }
        dir_entries.sort_by_key(|e| e.file_name());

        for entry in dir_entries {
            let path = entry.path();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str == ".git" {
                continue;
            }
            if dir == canonical_root.join(".2brain") && name_str == "engine" {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let is_dir = ft.is_dir();
            if gitignore
                .matched_path_or_any_parents(&path, is_dir)
                .is_ignore()
            {
                continue;
            }
            if ft.is_symlink() {
                if !is_confined(&note_root, &path)? {
                    symlink_refusals += 1;
                    continue;
                }
                if path.is_dir() {
                    continue;
                }
            }
            if is_dir {
                stack.push(path);
            } else if path.extension().and_then(|e| e.to_str()) == Some("md") {
                let Ok(rel) = path.strip_prefix(&note_root) else {
                    continue;
                };
                let rel_posix = rel.to_string_lossy().replace('\\', "/");
                let Ok(loc) = Locator::new(&repo_name, &rel_posix) else {
                    continue;
                };
                let bytes = match confined_read_bytes(&note_root, &path) {
                    Ok(Some(b)) => b,
                    Ok(None) => continue,
                    Err(FsError::SymlinkEscape(_)) => {
                        symlink_refusals += 1;
                        continue;
                    }
                    Err(err) => return Err(err),
                };
                if bytes.iter().take(8192).any(|&b| b == 0) {
                    continue;
                }
                match parse_document(&bytes) {
                    Ok(doc) => {
                        let diags = registry.validate_document(&repo_name, &rel_posix, &doc);
                        all_diags.extend(diags);
                        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                            stem_index
                                .entry(stem.to_owned())
                                .or_default()
                                .push(loc.clone());
                        }
                        path_index.insert(rel_posix.clone(), loc.clone());
                        if let Some(no_ext) = rel_posix.strip_suffix(".md") {
                            path_index.insert(no_ext.to_owned(), loc.clone());
                        }
                        let raw_text = if description_limit.is_some() {
                            Some(
                                String::from_utf8(bytes)
                                    .expect("parse_document already validated UTF-8"),
                            )
                        } else {
                            None
                        };
                        parsed_files.push((loc, doc, raw_text));
                    }
                    Err(_) => {
                        utf8_errors += 1;
                        all_diags.push(Diagnostic {
                            repo: repo_name.clone(),
                            path: rel_posix,
                            byte_start: 0,
                            code: "invalid-utf8".to_owned(),
                            severity: Severity::Error,
                            message: "file contains invalid UTF-8 bytes".to_owned(),
                        });
                    }
                }
            }
        }
    }

    // Deterministic order across all files and stem buckets.
    parsed_files.sort_by(|a, b| a.0.cmp(&b.0));
    for matches in stem_index.values_mut() {
        matches.sort();
    }

    let schema_diagnostics = all_diags.len();

    // 3. Resolve wikilinks and build CSR TypedLinkGraph.
    let mut locators = Vec::with_capacity(parsed_files.len());
    let mut edges: Vec<(Locator, Locator, EdgeKind)> = Vec::new();
    let mut broken_links = 0usize;
    let mut ambiguous_links = 0usize;
    let mut unresolved_qualified_links = 0usize;

    for (loc, doc, _) in &parsed_files {
        locators.push(loc.clone());
        let mut sink = CheckLinkDiagSink {
            repo_name: &repo_name,
            broken_links: &mut broken_links,
            ambiguous_links: &mut ambiguous_links,
            unresolved_qualified_links: &mut unresolved_qualified_links,
            all_diags: &mut all_diags,
        };
        collect_note_edges(
            loc,
            doc,
            |repo| repo == repo_name,
            |_repo, target| path_index.get(target),
            |_repo, target| stem_index.get(target).map(Vec::as_slice),
            &mut edges,
            Some(&mut sink),
        );
    }

    let graph = TypedLinkGraph::build(locators, &edges);
    let shape = graph.shape();
    let health = graph.health();
    let top_hubs = graph.hubs(5);

    let desc_report = description_limit.map(|desc_limit| {
        tb_app::ingest::audit_descriptions_iter(
            parsed_files.iter().map(|(loc, doc, raw)| {
                let body = raw
                    .as_deref()
                    .and_then(|s| s.get(doc.body_offset..))
                    .unwrap_or("");
                (loc, doc.description.as_deref(), body)
            }),
            desc_limit,
        )
    });

    Ok((
        CheckSummary {
            repo_name,
            types_loaded: registry.len(),
            markdown_files: parsed_files.len(),
            schema_diagnostics,
            broken_links,
            ambiguous_links,
            unresolved_qualified_links,
            utf8_errors,
            symlink_refusals,
            diagnostics: all_diags,
            shape,
            health,
            top_hubs,
        },
        desc_report,
    ))
}

fn read_repo_name(canonical_root: &Path) -> Result<Option<String>, FsError> {
    let manifest_path = canonical_root.join(".2brain/repo.yaml");
    let Some(bytes) = confined_read_bytes(canonical_root, &manifest_path)? else {
        return Ok(None);
    };
    let Ok(raw) = std::str::from_utf8(&bytes) else {
        return Ok(None);
    };
    let Ok(docs) = Yaml::load_from_str(raw) else {
        return Ok(None);
    };
    let Some(Yaml::Mapping(map)) = docs.into_iter().next() else {
        return Ok(None);
    };
    for (k, v) in map {
        if matches!(k, Yaml::Value(Scalar::String(ref s)) if s == "name")
            && let Yaml::Value(Scalar::String(val)) = v
        {
            return Ok(Some(val.into_owned()));
        }
    }
    Ok(None)
}

fn load_ignore_rules(
    canonical_root: &Path,
    repo_name: &str,
    diags: &mut Vec<Diagnostic>,
    utf8_errors: &mut usize,
) -> Result<Gitignore, FsError> {
    let mut builder = GitignoreBuilder::new(canonical_root);
    let ignore_path = canonical_root.join(".2brain/ignore");
    if let Some(bytes) = confined_read_bytes(canonical_root, &ignore_path)? {
        match std::str::from_utf8(&bytes) {
            Ok(raw) => {
                for (idx, line) in raw.lines().enumerate() {
                    if let Err(err) = builder.add_line(None, line) {
                        diags.push(Diagnostic {
                            repo: repo_name.to_owned(),
                            path: ".2brain/ignore".to_owned(),
                            byte_start: idx,
                            code: "invalid-ignore-pattern".to_owned(),
                            severity: Severity::Warning,
                            message: format!("invalid ignore pattern on line {}: {err}", idx + 1),
                        });
                    }
                }
            }
            Err(_) => {
                *utf8_errors += 1;
                diags.push(Diagnostic {
                    repo: repo_name.to_owned(),
                    path: ".2brain/ignore".to_owned(),
                    byte_start: 0,
                    code: "invalid-utf8".to_owned(),
                    severity: Severity::Error,
                    message: ".2brain/ignore contains invalid UTF-8 bytes".to_owned(),
                });
            }
        }
    }
    Ok(builder.build().unwrap_or_else(|_| Gitignore::empty()))
}

pub(crate) fn current_utc_epoch_days() -> Option<i64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| (d.as_secs() / 86_400) as i64)
}

pub(crate) fn yaml_safe_scalar(val: &str) -> String {
    let is_plain_safe = !val.is_empty()
        && !matches!(
            val.to_ascii_lowercase().as_str(),
            "true" | "false" | "null" | "~" | "yes" | "no" | "on" | "off"
        )
        && !val.starts_with('-')
        && val
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/'));
    if is_plain_safe {
        val.to_owned()
    } else {
        serde_json::to_string(val).unwrap_or_else(|_| "\"\"".to_owned())
    }
}

pub(crate) fn validate_rendered_yaml_mapping(
    manifest_rel: &str,
    rendered: &str,
) -> Result<(), StoreError> {
    let docs = Yaml::load_from_str(rendered).map_err(|err| {
        StoreError::InvalidEdit(format!(
            "refusing to write invalid YAML for {manifest_rel}: {err}"
        ))
    })?;
    if !matches!(docs.first(), Some(Yaml::Mapping(_))) {
        return Err(StoreError::InvalidEdit(format!(
            "refusing to write non-mapping YAML for {manifest_rel}"
        )));
    }
    Ok(())
}

fn is_top_level_yaml_key(line: &str, key: &str) -> bool {
    if line.starts_with(' ') || line.starts_with('\t') || line.starts_with('#') {
        return false;
    }
    let trimmed_rest = if let Some(r) = line.strip_prefix(key) {
        r
    } else if let Some(r) = line
        .strip_prefix('"')
        .and_then(|s| s.strip_prefix(key))
        .and_then(|s| s.strip_prefix('"'))
    {
        r
    } else if let Some(r) = line
        .strip_prefix('\'')
        .and_then(|s| s.strip_prefix(key))
        .and_then(|s| s.strip_prefix('\''))
    {
        r
    } else {
        return false;
    };
    let after_space = trimmed_rest.trim_start_matches([' ', '\t']);
    let Some(rest) = after_space.strip_prefix(':') else {
        return false;
    };
    rest.is_empty()
        || rest.starts_with(' ')
        || rest.starts_with('\t')
        || rest.starts_with('#')
        || rest.starts_with('[')
        || rest.starts_with('{')
}

fn is_yaml_doc_end_marker(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("...") else {
        return false;
    };
    rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t') || rest.starts_with('#')
}

fn flow_bracket_delta(line: &str) -> isize {
    let mut delta: isize = 0;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for ch in line.chars() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        match ch {
            '#' => break,
            '"' => in_double = true,
            '\'' => in_single = true,
            '[' | '{' => delta += 1,
            ']' | '}' => delta -= 1,
            _ => {}
        }
    }
    delta
}

/// Non-destructively splice a top-level YAML key/block (`deps:` or `members:`) inside an
/// existing block-YAML manifest, preserving all unrelated keys (`search:`, comments, custom
/// metadata), zero-indented block sequences, multiline flow values, and `...` end markers.
pub(crate) fn splice_yaml_top_level_section(
    existing_text: &str,
    key: &str,
    replacement_block: &str,
) -> String {
    let mut out_lines: Vec<String> = Vec::new();
    let mut pending_trivia: Vec<String> = Vec::new();
    let mut skipping = false;
    let mut flow_depth: usize = 0;
    let mut replaced_in_place = false;

    for raw_line in existing_text.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if skipping {
            if flow_depth > 0 {
                flow_depth = flow_depth.saturating_add_signed(flow_bracket_delta(line));
                pending_trivia.clear();
                continue;
            }
            if line.is_empty() || line.starts_with('#') {
                pending_trivia.push(line.to_owned());
                continue;
            }
            let is_block_continuation = line.starts_with(' ')
                || line.starts_with('\t')
                || line == "-"
                || line.starts_with("- ")
                || line.starts_with("-\t");
            if is_block_continuation {
                pending_trivia.clear();
                continue;
            }
            // Reached the next top-level key or document marker; preserve trivia preceding it.
            out_lines.append(&mut pending_trivia);
            skipping = false;
        }

        if is_yaml_doc_end_marker(line) {
            if !replaced_in_place && !replacement_block.is_empty() {
                for dl in replacement_block.lines() {
                    out_lines.push(dl.to_owned());
                }
                replaced_in_place = true;
            }
            out_lines.push(line.to_owned());
            continue;
        }

        if is_top_level_yaml_key(line, key) {
            skipping = true;
            flow_depth = usize::try_from(flow_bracket_delta(line)).unwrap_or(0);
            if !replaced_in_place && !replacement_block.is_empty() {
                for dl in replacement_block.lines() {
                    out_lines.push(dl.to_owned());
                }
                replaced_in_place = true;
            }
            continue;
        }
        out_lines.push(line.to_owned());
    }

    if skipping {
        out_lines.append(&mut pending_trivia);
    }

    if !replaced_in_place && !replacement_block.is_empty() {
        for dl in replacement_block.lines() {
            out_lines.push(dl.to_owned());
        }
    }

    let mut rendered = out_lines.join("\n");
    if !rendered.is_empty() && !rendered.ends_with('\n') {
        rendered.push('\n');
    }
    rendered
}

/// Non-destructively splice the top-level `deps:` section in `.2brain/repo.yaml`,
/// preserving unrelated keys (such as `search:`, comments, and custom metadata).
pub(crate) fn splice_repo_yaml_deps(
    existing_text: Option<&str>,
    fallback_name: &str,
    deps: &[String],
) -> String {
    let mut deps_block = String::new();
    if !deps.is_empty() {
        deps_block.push_str("deps:\n");
        for d in deps {
            deps_block.push_str(&format!("  - name: {}\n", yaml_safe_scalar(d)));
        }
    }

    match existing_text {
        Some(text) if !text.trim().is_empty() => {
            splice_yaml_top_level_section(text, "deps", &deps_block)
        }
        _ => {
            let mut out = format!("name: {}\n", yaml_safe_scalar(fallback_name));
            out.push_str(&deps_block);
            out
        }
    }
}

fn manifest_config_warning(
    repo: &str,
    manifest_rel: &str,
    code: &str,
    message: impl Into<String>,
) -> Diagnostic {
    Diagnostic {
        repo: repo.to_owned(),
        path: manifest_rel.to_owned(),
        byte_start: 0,
        code: code.to_owned(),
        severity: Severity::Warning,
        message: message.into(),
    }
}

fn yaml_finite_f64(val: &Yaml<'_>) -> Option<f64> {
    let parsed = match val {
        Yaml::Value(Scalar::FloatingPoint(f)) => Some(f.into_inner()),
        Yaml::Value(Scalar::Integer(i)) => Some(*i as f64),
        Yaml::Value(Scalar::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    }?;
    parsed.is_finite().then_some(parsed)
}

pub(crate) fn parse_search_config_from_yaml(
    repo: &str,
    manifest_rel: &str,
    raw: &str,
    diags: &mut Vec<Diagnostic>,
) -> Option<SearchConfig> {
    let mut cfg = SearchConfig::default();
    let mut syn_weight = DEFAULT_SYNONYM_WEIGHT;
    let mut raw_synonym_groups: Option<Vec<Vec<String>>> = None;

    let docs = match Yaml::load_from_str(raw) {
        Ok(docs) => docs,
        Err(err) => {
            diags.push(manifest_config_warning(
                repo,
                manifest_rel,
                "invalid-repo-config",
                format!("failed to parse {manifest_rel}: {err}"),
            ));
            return None;
        }
    };
    let first_doc = docs.into_iter().next()?;
    let Yaml::Mapping(root) = first_doc else {
        diags.push(manifest_config_warning(
            repo,
            manifest_rel,
            "invalid-repo-config",
            format!("{manifest_rel} root must be a YAML mapping"),
        ));
        return None;
    };
    let search_val = root.iter().find_map(|(k, v)| {
        matches!(k, Yaml::Value(Scalar::String(s)) if s == "search").then_some(v)
    })?;
    let Yaml::Mapping(search_map) = search_val else {
        diags.push(manifest_config_warning(
            repo,
            manifest_rel,
            "invalid-repo-config",
            format!("search section in {manifest_rel} must be a YAML mapping"),
        ));
        return Some(cfg);
    };

    for (k, v) in search_map {
        let Yaml::Value(Scalar::String(section)) = k else {
            diags.push(manifest_config_warning(
                repo,
                manifest_rel,
                "invalid-repo-config",
                "search section contains a non-string key",
            ));
            continue;
        };
        match section.as_ref() {
            "weights" => {
                let Yaml::Mapping(wmap) = v else {
                    diags.push(manifest_config_warning(
                        repo,
                        manifest_rel,
                        "invalid-repo-config",
                        "search.weights must be a YAML mapping",
                    ));
                    continue;
                };
                for (wk, wv) in wmap {
                    let Yaml::Value(Scalar::String(field)) = wk else {
                        diags.push(manifest_config_warning(
                            repo,
                            manifest_rel,
                            "invalid-repo-config",
                            "search.weights contains a non-string key",
                        ));
                        continue;
                    };
                    let Some(num) = yaml_finite_f64(wv).filter(|n| *n >= 0.0) else {
                        diags.push(manifest_config_warning(
                            repo,
                            manifest_rel,
                            "invalid-repo-config",
                            format!(
                                "search.weights.{field} must be a finite number >= 0.0; keeping default"
                            ),
                        ));
                        continue;
                    };
                    match field.as_ref() {
                        "body" => cfg.weights.body = num,
                        "description" => cfg.weights.description = num,
                        "keywords" => cfg.weights.keywords = num,
                        "search_questions" => cfg.weights.search_questions = num,
                        "title" => cfg.weights.title = num,
                        other => diags.push(manifest_config_warning(
                            repo,
                            manifest_rel,
                            "invalid-repo-config",
                            format!("unknown search.weights field '{other}'"),
                        )),
                    }
                }
            }
            "freshness" => {
                let Yaml::Mapping(fmap) = v else {
                    diags.push(manifest_config_warning(
                        repo,
                        manifest_rel,
                        "invalid-repo-config",
                        "search.freshness must be a YAML mapping",
                    ));
                    continue;
                };
                for (fk, fv) in fmap {
                    let Yaml::Value(Scalar::String(field)) = fk else {
                        diags.push(manifest_config_warning(
                            repo,
                            manifest_rel,
                            "invalid-repo-config",
                            "search.freshness contains a non-string key",
                        ));
                        continue;
                    };
                    match field.as_ref() {
                        "transient_half_life_days" => {
                            if let Some(num) = yaml_finite_f64(fv).filter(|n| *n > 0.0) {
                                cfg.freshness.transient_half_life_days = num;
                            } else {
                                diags.push(manifest_config_warning(
                                    repo,
                                    manifest_rel,
                                    "invalid-repo-config",
                                    "search.freshness.transient_half_life_days must be a finite number > 0.0; keeping default",
                                ));
                            }
                        }
                        "min_transient_time_factor" => {
                            if let Some(num) =
                                yaml_finite_f64(fv).filter(|n| (0.01..=1.0).contains(n))
                            {
                                cfg.freshness.min_transient_time_factor = num;
                            } else {
                                diags.push(manifest_config_warning(
                                    repo,
                                    manifest_rel,
                                    "invalid-repo-config",
                                    "search.freshness.min_transient_time_factor must be a finite number in [0.01, 1.0]; keeping default",
                                ));
                            }
                        }
                        other => diags.push(manifest_config_warning(
                            repo,
                            manifest_rel,
                            "invalid-repo-config",
                            format!("unknown search.freshness field '{other}'"),
                        )),
                    }
                }
            }
            "stemming" => {
                if let Yaml::Value(Scalar::Boolean(b)) = v {
                    cfg.stemming = *b;
                } else {
                    diags.push(manifest_config_warning(
                        repo,
                        manifest_rel,
                        "invalid-repo-config",
                        "search.stemming must be a boolean; keeping default true",
                    ));
                }
            }
            "synonym_weight" => {
                if let Some(num) = yaml_finite_f64(v).filter(|n| *n > 0.0 && *n <= 1.0) {
                    syn_weight = num;
                } else {
                    diags.push(manifest_config_warning(
                        repo,
                        manifest_rel,
                        "invalid-repo-config",
                        format!(
                            "search.synonym_weight must be a finite number in (0.0, 1.0]; keeping default {DEFAULT_SYNONYM_WEIGHT}"
                        ),
                    ));
                }
            }
            "synonyms" => {
                let Yaml::Sequence(groups_seq) = v else {
                    diags.push(manifest_config_warning(
                        repo,
                        manifest_rel,
                        "invalid-repo-config",
                        "search.synonyms must be a YAML sequence of string lists",
                    ));
                    continue;
                };
                let mut parsed_groups: Vec<Vec<String>> = Vec::with_capacity(groups_seq.len());
                for (g_idx, g_val) in groups_seq.iter().enumerate() {
                    let Yaml::Sequence(terms_seq) = g_val else {
                        diags.push(manifest_config_warning(
                            repo,
                            manifest_rel,
                            "invalid-repo-config",
                            format!("search.synonyms group #{g_idx} must be a YAML sequence"),
                        ));
                        continue;
                    };
                    let mut group_terms: Vec<String> = Vec::with_capacity(terms_seq.len());
                    let mut group_bad = false;
                    for t_val in terms_seq {
                        if let Yaml::Value(Scalar::String(s)) = t_val {
                            group_terms.push(s.to_string());
                        } else {
                            diags.push(manifest_config_warning(
                                repo,
                                manifest_rel,
                                "invalid-repo-config",
                                format!(
                                    "search.synonyms group #{g_idx} contains a non-string entry; skipping group"
                                ),
                            ));
                            group_bad = true;
                            break;
                        }
                    }
                    if !group_bad {
                        parsed_groups.push(group_terms);
                    }
                }
                raw_synonym_groups = Some(parsed_groups);
            }
            other => diags.push(manifest_config_warning(
                repo,
                manifest_rel,
                "invalid-repo-config",
                format!("unknown search config section '{other}'"),
            )),
        }
    }

    cfg.synonym_weight = syn_weight;
    if let Some(groups) = raw_synonym_groups {
        let (table, syn_diags) = SynonymTable::from_groups_with_diagnostics(groups, syn_weight);
        for msg in syn_diags {
            diags.push(manifest_config_warning(
                repo,
                manifest_rel,
                "invalid-repo-config",
                msg,
            ));
        }
        cfg.synonyms = table;
    } else {
        cfg.synonyms = SynonymTable::empty().with_sanitized_weight(syn_weight);
    }

    Some(cfg.sanitized())
}

fn read_manifest_search_config(
    canonical_root: &Path,
    manifest_rel: &str,
    repo: &str,
    diags: &mut Vec<Diagnostic>,
) -> Result<Option<SearchConfig>, FsError> {
    let manifest_path = canonical_root.join(manifest_rel);
    let Some(bytes) = confined_read_bytes(canonical_root, &manifest_path)? else {
        return Ok(None);
    };
    let Ok(raw) = std::str::from_utf8(&bytes) else {
        diags.push(Diagnostic {
            repo: repo.to_owned(),
            path: manifest_rel.to_owned(),
            byte_start: 0,
            code: "invalid-utf8".to_owned(),
            severity: Severity::Error,
            message: format!("{manifest_rel} contains invalid UTF-8 bytes"),
        });
        return Ok(None);
    };
    Ok(parse_search_config_from_yaml(
        repo,
        manifest_rel,
        raw,
        diags,
    ))
}

fn resolve_workspace_search_config(
    canonical_root: &Path,
    ws_yaml_valid_text: Option<&str>,
    members: &BTreeMap<String, MemberMeta>,
    diags: &mut Vec<Diagnostic>,
) -> Result<SearchConfig, FsError> {
    let root_repo = members
        .values()
        .find(|m| Path::new(&m.root) == canonical_root)
        .map(|m| m.repo.as_str())
        .unwrap_or("workspace");

    // Priority 1: workspace-level `workspace.yaml` `search:` section (already read & validated once).
    let ws_cfg = ws_yaml_valid_text
        .and_then(|raw| parse_search_config_from_yaml(root_repo, "workspace.yaml", raw, diags));

    // Always validate root and member `.2brain/repo.yaml` confinement, UTF-8, and YAML syntax
    // even when `workspace.yaml` already supplied the winning `search:` config.
    let root_cfg =
        read_manifest_search_config(canonical_root, ".2brain/repo.yaml", root_repo, diags)?;

    let mut member_chosen: Option<(String, SearchConfig)> = None;
    for member in members.values() {
        let member_root = Path::new(&member.root);
        if member_root == canonical_root {
            continue;
        }
        let member_cfg =
            read_manifest_search_config(member_root, ".2brain/repo.yaml", &member.repo, diags)?;
        if member.role == "dependency" {
            continue;
        }
        if let Some(cfg) = member_cfg
            && ws_cfg.is_none()
            && root_cfg.is_none()
        {
            if let Some((ref first_repo, _)) = member_chosen {
                diags.push(manifest_config_warning(
                    &member.repo,
                    ".2brain/repo.yaml",
                    "duplicate-search-config",
                    format!(
                        "ignoring search config in member '{}'; already configured by '{}'",
                        member.repo, first_repo
                    ),
                ));
            } else {
                member_chosen = Some((member.repo.clone(), cfg));
            }
        }
    }

    Ok(ws_cfg
        .or(root_cfg)
        .or_else(|| member_chosen.map(|(_, cfg)| cfg))
        .unwrap_or_default())
}

pub(crate) fn build_rich_search_index(
    files: &BTreeMap<Locator, Arc<IndexedFile>>,
    reference_days: Option<i64>,
    config: SearchConfig,
) -> SearchIndex {
    let owned: Vec<(&IndexedFile, String, String, FreshnessMeta)> = files
        .values()
        .map(|f| {
            let (kw, sq) = extract_enrichment_fields(f);
            (f.as_ref(), kw, sq, extract_freshness_meta(f))
        })
        .collect();
    SearchIndex::build_rich_with_config(
        owned.iter().map(|(f, kw, sq, fresh)| SearchDocInput {
            locator: f.locator.clone(),
            body: f.body(),
            description: f.description.as_deref().unwrap_or(""),
            keywords: kw.as_str(),
            search_questions: sq.as_str(),
            freshness: *fresh,
        }),
        reference_days,
        config,
    )
}
