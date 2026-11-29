//! Zero-clone speculative overlay evaluator over `&VaultSnapshot` for `tb_preview_mutation`.
//!
//! Computes exact post-mutation link breakage, resolved links, newly ambiguous stems,
//! and schema-error deltas WITHOUT cloning `VaultSnapshot`, `SearchIndex`, or `TypedLinkGraph`.
//! Enforces Rule #18 (`repo_filter`) so cross-repo revoked notes can never leak as an
//! existence oracle.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use tb_contracts::Locator;
use tb_schema::Severity;
use tb_syntax::ParsedDocument;

use crate::{LinkResolution, VaultSnapshot, file_stem};

/// Lightweight zero-clone overlay over an immutable [`VaultSnapshot`].
#[derive(Clone, Debug, Default)]
pub struct OverlaySpec {
    /// Notes speculatively removed (e.g. `delete_file` or source of `rename`).
    pub deleted: BTreeSet<Locator>,
    /// Notes speculatively created or replaced (e.g. `create_file`, `write_file`, `edit_file`,
    /// or destination of `rename`). Only `.md` paths participate in note link resolution.
    pub replaced: BTreeMap<Locator, ParsedDocument>,
    /// Optional rename lineage mapping `dst_locator -> src_locator` so renamed notes diff
    /// against their pre-rename source instead of flagging pre-existing broken links as new.
    pub renamed_from: BTreeMap<Locator, Locator>,
}

/// One concrete wikilink resolution transition produced by an overlay.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OverlayLinkChange {
    pub source_repo: String,
    pub source_path: String,
    pub target: String,
    pub target_repo: Option<String>,
    pub before: String,
    pub after: String,
}

/// Exact zero-clone speculative diff report attached to `tb_preview_mutation`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SpeculativeOverlayReport {
    pub zero_clone: bool,
    pub scope_repo: Option<String>,
    pub newly_broken_links_total: usize,
    pub resolved_broken_links_total: usize,
    pub net_broken_links_delta: i64,
    pub newly_ambiguous_stems: Vec<String>,
    pub schema_errors_before: usize,
    pub schema_errors_after: usize,
    pub net_schema_errors_delta: i64,
    pub newly_broken_links: Vec<OverlayLinkChange>,
    pub resolved_broken_links: Vec<OverlayLinkChange>,
}

fn is_markdown_locator(loc: &Locator) -> bool {
    loc.path.ends_with(".md")
}

/// Resolve a wikilink target against `snap` patched in-place by `overlay` (zero clone).
#[must_use]
pub fn resolve_link_overlay(
    snap: &VaultSnapshot,
    overlay: &OverlaySpec,
    from_repo: &str,
    target: &str,
    explicit_repo: Option<&str>,
) -> LinkResolution {
    let repo = explicit_repo.unwrap_or(from_repo);
    if !snap.members.contains_key(repo) {
        return LinkResolution::Unresolved;
    }

    // 1. Exact path match (with or without `.md`), overlay `.md` replacements take precedence.
    for loc in overlay.replaced.keys() {
        if is_markdown_locator(loc)
            && loc.repo == repo
            && (loc.path == target || loc.path.strip_suffix(".md") == Some(target))
        {
            return LinkResolution::Resolved(loc.clone());
        }
    }
    if let Some(loc) = snap.path_index.get(&(repo.to_owned(), target.to_owned()))
        && !overlay.deleted.contains(loc)
    {
        return LinkResolution::Resolved(loc.clone());
    }

    // 2. Stem match: base stems minus deleted plus `.md` replaced.
    let mut matches: BTreeSet<Locator> = BTreeSet::new();
    if let Some(base) = snap.stem_index.get(&(repo.to_owned(), target.to_owned())) {
        for loc in base {
            if !overlay.deleted.contains(loc) {
                matches.insert(loc.clone());
            }
        }
    }
    for loc in overlay.replaced.keys() {
        if is_markdown_locator(loc) && loc.repo == repo && file_stem(&loc.path) == target {
            matches.insert(loc.clone());
        }
    }
    match matches.len() {
        0 => LinkResolution::Unresolved,
        1 => LinkResolution::Resolved(matches.into_iter().next().expect("len == 1")),
        _ => LinkResolution::Ambiguous(matches.into_iter().collect()),
    }
}

fn resolution_label(r: &LinkResolution) -> &'static str {
    match r {
        LinkResolution::Resolved(_) => "resolved",
        LinkResolution::Ambiguous(_) => "ambiguous",
        LinkResolution::Unresolved => "unresolved",
    }
}

fn is_bad(r: &LinkResolution) -> bool {
    !matches!(r, LinkResolution::Resolved(_))
}

/// Evaluate exact speculative link, ambiguity, and schema-error deltas without cloning `snap`.
#[must_use]
pub fn evaluate_overlay(
    snap: &VaultSnapshot,
    overlay: &OverlaySpec,
    repo_filter: Option<&str>,
    limit: usize,
) -> SpeculativeOverlayReport {
    let cap = limit.clamp(1, 200);
    let mut newly_broken: Vec<OverlayLinkChange> = Vec::new();
    let mut resolved_broken: Vec<OverlayLinkChange> = Vec::new();
    let mut newly_broken_total = 0usize;
    let mut resolved_broken_total = 0usize;
    let mut total_bad_before: i64 = 0;
    let mut total_bad_after: i64 = 0;

    let rename_sources: BTreeSet<&Locator> = overlay.renamed_from.values().collect();

    // 1. Evaluate all existing snapshot files in scope.
    for (loc, file) in &snap.files {
        if let Some(allowed) = repo_filter
            && loc.repo != allowed
        {
            continue;
        }
        let is_deleted = overlay.deleted.contains(loc);
        let is_replaced = overlay.replaced.contains_key(loc);

        if is_replaced || rename_sources.contains(loc) {
            // Handled in step 2 with before/after diff against the replaced or renamed document.
            continue;
        }

        if is_deleted {
            for wl in &file.doc.wikilinks {
                let target_repo = wl.repo.as_deref().unwrap_or(loc.repo.as_str());
                if repo_filter.is_some_and(|a| target_repo != a) {
                    continue;
                }
                if is_bad(&snap.resolve_link(&loc.repo, &wl.target, wl.repo.as_deref())) {
                    total_bad_before += 1;
                }
            }
            continue;
        }

        // Unchanged surviving note: compare base resolution vs overlay resolution per wikilink.
        for wl in &file.doc.wikilinks {
            let target_repo = wl.repo.as_deref().unwrap_or(loc.repo.as_str());
            if repo_filter.is_some_and(|a| target_repo != a) {
                continue;
            }
            let before = snap.resolve_link(&loc.repo, &wl.target, wl.repo.as_deref());
            let after =
                resolve_link_overlay(snap, overlay, &loc.repo, &wl.target, wl.repo.as_deref());
            let bad_before = is_bad(&before);
            let bad_after = is_bad(&after);
            if bad_before {
                total_bad_before += 1;
            }
            if bad_after {
                total_bad_after += 1;
            }
            if !bad_before && bad_after {
                newly_broken_total += 1;
                if newly_broken.len() < cap {
                    newly_broken.push(OverlayLinkChange {
                        source_repo: loc.repo.clone(),
                        source_path: loc.path.clone(),
                        target: wl.target.clone(),
                        target_repo: wl.repo.clone(),
                        before: resolution_label(&before).to_owned(),
                        after: resolution_label(&after).to_owned(),
                    });
                }
            } else if bad_before && !bad_after {
                resolved_broken_total += 1;
                if resolved_broken.len() < cap {
                    resolved_broken.push(OverlayLinkChange {
                        source_repo: loc.repo.clone(),
                        source_path: loc.path.clone(),
                        target: wl.target.clone(),
                        target_repo: wl.repo.clone(),
                        before: resolution_label(&before).to_owned(),
                        after: resolution_label(&after).to_owned(),
                    });
                }
            }
        }
    }

    // 2. Evaluate deleted-only and created/replaced/renamed notes in scope.
    let mut schema_errors_before = 0usize;
    let mut schema_errors_after = 0usize;

    for loc in &overlay.deleted {
        if let Some(allowed) = repo_filter
            && loc.repo != allowed
        {
            continue;
        }
        if !overlay.replaced.contains_key(loc)
            && !rename_sources.contains(loc)
            && let Some(old_file) = snap.files.get(loc)
        {
            schema_errors_before += snap
                .registry
                .validate_document(&loc.repo, &loc.path, &old_file.doc)
                .into_iter()
                .filter(|d| d.severity == Severity::Error)
                .count();
        }
    }

    for (loc, new_doc) in &overlay.replaced {
        if let Some(allowed) = repo_filter
            && loc.repo != allowed
        {
            continue;
        }
        if !is_markdown_locator(loc) {
            continue;
        }
        // For rename destinations, diff against the original source note rather than empty.
        let source_loc = overlay.renamed_from.get(loc).unwrap_or(loc);
        // Track exact per-target multiplicities so duplicate wikilinks match net_broken_links_delta.
        let mut old_bad_counts: BTreeMap<(Option<String>, String), (usize, &'static str)> =
            BTreeMap::new();
        if let Some(old_file) = snap.files.get(source_loc) {
            schema_errors_before += snap
                .registry
                .validate_document(&source_loc.repo, &source_loc.path, &old_file.doc)
                .into_iter()
                .filter(|d| d.severity == Severity::Error)
                .count();
            for wl in &old_file.doc.wikilinks {
                let target_repo = wl.repo.as_deref().unwrap_or(source_loc.repo.as_str());
                if repo_filter.is_some_and(|a| target_repo != a) {
                    continue;
                }
                let res = snap.resolve_link(&source_loc.repo, &wl.target, wl.repo.as_deref());
                if is_bad(&res) {
                    total_bad_before += 1;
                    let key = (wl.repo.clone(), wl.target.clone());
                    old_bad_counts
                        .entry(key)
                        .and_modify(|(c, _)| *c += 1)
                        .or_insert((1, resolution_label(&res)));
                }
            }
        }

        schema_errors_after += snap
            .registry
            .validate_document(&loc.repo, &loc.path, new_doc)
            .into_iter()
            .filter(|d| d.severity == Severity::Error)
            .count();

        let mut new_bad_counts: BTreeMap<(Option<String>, String), (usize, &'static str)> =
            BTreeMap::new();
        for wl in &new_doc.wikilinks {
            let target_repo = wl.repo.as_deref().unwrap_or(loc.repo.as_str());
            if repo_filter.is_some_and(|a| target_repo != a) {
                continue;
            }
            let res =
                resolve_link_overlay(snap, overlay, &loc.repo, &wl.target, wl.repo.as_deref());
            if is_bad(&res) {
                total_bad_after += 1;
                let key = (wl.repo.clone(), wl.target.clone());
                new_bad_counts
                    .entry(key)
                    .and_modify(|(c, _)| *c += 1)
                    .or_insert((1, resolution_label(&res)));
            }
        }

        let all_keys: BTreeSet<(Option<String>, String)> = old_bad_counts
            .keys()
            .chain(new_bad_counts.keys())
            .cloned()
            .collect();
        for key in all_keys {
            let (old_cnt, old_lbl) = old_bad_counts.get(&key).copied().unwrap_or((0, "none"));
            let (new_cnt, new_lbl) = new_bad_counts
                .get(&key)
                .copied()
                .unwrap_or((0, "resolved_or_removed"));
            if new_cnt > old_cnt {
                let delta = new_cnt - old_cnt;
                newly_broken_total += delta;
                for _ in 0..delta {
                    if newly_broken.len() >= cap {
                        break;
                    }
                    newly_broken.push(OverlayLinkChange {
                        source_repo: loc.repo.clone(),
                        source_path: loc.path.clone(),
                        target: key.1.clone(),
                        target_repo: key.0.clone(),
                        before: old_lbl.to_owned(),
                        after: new_lbl.to_owned(),
                    });
                }
            } else if old_cnt > new_cnt {
                let delta = old_cnt - new_cnt;
                resolved_broken_total += delta;
                for _ in 0..delta {
                    if resolved_broken.len() >= cap {
                        break;
                    }
                    resolved_broken.push(OverlayLinkChange {
                        source_repo: loc.repo.clone(),
                        source_path: loc.path.clone(),
                        target: key.1.clone(),
                        target_repo: key.0.clone(),
                        before: old_lbl.to_owned(),
                        after: new_lbl.to_owned(),
                    });
                }
            }
        }
    }

    // 3. Detect newly ambiguous stems introduced by created/renamed `.md` notes.
    let mut newly_ambiguous_stems: BTreeSet<String> = BTreeSet::new();
    for loc in overlay.replaced.keys() {
        if !is_markdown_locator(loc) {
            continue;
        }
        if let Some(allowed) = repo_filter
            && loc.repo != allowed
        {
            continue;
        }
        let stem = file_stem(&loc.path);
        let before_count = snap
            .stem_index
            .get(&(loc.repo.clone(), stem.to_owned()))
            .map_or(0, Vec::len);
        let mut after_set: BTreeSet<Locator> = snap
            .stem_index
            .get(&(loc.repo.clone(), stem.to_owned()))
            .into_iter()
            .flatten()
            .filter(|l| !overlay.deleted.contains(l))
            .cloned()
            .collect();
        for added in overlay.replaced.keys() {
            if is_markdown_locator(added)
                && added.repo == loc.repo
                && file_stem(&added.path) == stem
            {
                after_set.insert(added.clone());
            }
        }
        if before_count <= 1 && after_set.len() > 1 {
            newly_ambiguous_stems.insert(format!("{}::{}", loc.repo, stem));
        }
    }

    SpeculativeOverlayReport {
        zero_clone: true,
        scope_repo: repo_filter.map(str::to_owned),
        newly_broken_links_total: newly_broken_total,
        resolved_broken_links_total: resolved_broken_total,
        net_broken_links_delta: total_bad_after - total_bad_before,
        newly_ambiguous_stems: newly_ambiguous_stems.into_iter().collect(),
        schema_errors_before,
        schema_errors_after,
        net_schema_errors_delta: (schema_errors_after as i64) - (schema_errors_before as i64),
        newly_broken_links: newly_broken,
        resolved_broken_links: resolved_broken,
    }
}
