//! In-repo `MemberPaths`, pre-extracted note recall metadata, FPA
//! (`Family-Provenance-Authority`) retrieval admission, and deterministic
//! path-glob matching for `wakeup --dirty-paths` (`ADR-0015` / `spec/04`).
//!
//! Pure 0-I/O application logic; safe under Miri and deterministic across
//! all platforms.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use tb_contracts::Locator;
use tb_syntax::{FrontmatterValue, ParsedDocument};

/// Default human-owned policy files strictly hard-refused for sleep mutation.
pub const DEFAULT_AUDIT_ONLY_PATHS: &[&str] =
    &["AGENTS.md", "CODING_STANDARDS.md", "REVIEW.md", "CLAUDE.md"];

/// Per-member repository path topology declared in `.2brain/repo.yaml` (`C1-Topo`).
///
/// `Locator.path` is always canonical relative to `note_root` (`<member_root>/<note_root_rel>`).
/// When `note_root_rel` is `None`, `note_root == member_root` (legacy standalone vault).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MemberPaths {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note_root_rel: Option<String>,
    #[serde(default = "default_code_root_rel")]
    pub code_root_rel: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audit_only_paths: Vec<String>,
}

fn default_code_root_rel() -> String {
    ".".to_owned()
}

impl Default for MemberPaths {
    fn default() -> Self {
        Self {
            note_root_rel: None,
            code_root_rel: default_code_root_rel(),
            audit_only_paths: DEFAULT_AUDIT_ONLY_PATHS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        }
    }
}

impl MemberPaths {
    /// Translate a canonical `Locator.path` (relative to `note_root`) into a POSIX path
    /// relative to `member_root` (used for Git pathspecs and filesystem confinement).
    #[must_use]
    pub fn note_rel_to_member_rel(&self, note_rel: &str) -> String {
        let trimmed = note_rel.trim_start_matches('/');
        match self.note_root_rel.as_deref() {
            Some(prefix) if !prefix.is_empty() && prefix != "." => {
                if trimmed.is_empty() {
                    prefix.to_owned()
                } else {
                    format!("{prefix}/{trimmed}")
                }
            }
            _ => trimmed.to_owned(),
        }
    }

    /// Translate a `member_root`-relative POSIX path into a canonical `Locator.path`
    /// relative to `note_root`. Returns `None` if `member_rel` lies outside `note_root`.
    #[must_use]
    pub fn member_rel_to_note_rel<'a>(&self, member_rel: &'a str) -> Option<&'a str> {
        let trimmed = member_rel.trim_start_matches('/');
        match self.note_root_rel.as_deref() {
            Some(prefix) if !prefix.is_empty() && prefix != "." => {
                let rest = trimmed.strip_prefix(prefix)?;
                let rest = rest.strip_prefix('/')?;
                (!rest.is_empty()).then_some(rest)
            }
            _ => (!trimmed.is_empty()).then_some(trimmed),
        }
    }

    /// Return the normalized `note_root` prefix (`".2brain/memory"` or `None` for repo root).
    #[must_use]
    pub fn note_root_prefix(&self) -> Option<&str> {
        self.note_root_rel
            .as_deref()
            .filter(|s| !s.is_empty() && *s != ".")
    }
}

/// Validate a member-relative path config value (`memory_root` or `code_root`).
///
/// Returns `Ok(None)` for `"."` / empty (meaning `member_root` itself), `Ok(Some(canonical))`
/// for safe POSIX relative directories (e.g. `".2brain/memory"`), or `Err(reason)` if absolute,
/// escaping (`..`), containing backslashes/NUL, or colliding with `.git` / `.2brain/engine`.
pub fn normalize_member_subpath(raw: &str, field_name: &str) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == "./" {
        return Ok(None);
    }
    if trimmed.starts_with('/') || trimmed.contains('\\') || trimmed.contains('\0') {
        return Err(format!(
            "{field_name} '{raw}' must be a relative POSIX path without backslashes or NUL"
        ));
    }
    let mut segs: Vec<&str> = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(format!(
                "{field_name} '{raw}' must not contain parent '..' segments"
            ));
        }
        segs.push(seg);
    }
    if segs.is_empty() {
        return Ok(None);
    }
    let normalized = segs.join("/");
    if field_name == "memory_root"
        && (normalized == ".git"
            || normalized.starts_with(".git/")
            || normalized == ".2brain/engine"
            || normalized.starts_with(".2brain/engine/"))
    {
        return Err(format!(
            "memory_root '{raw}' must not overlap '.git' or '.2brain/engine'"
        ));
    }
    Ok(Some(normalized))
}

/// Pre-extracted FPA and path-matched recall metadata cached on [`crate::VaultSnapshot`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct NoteRecallMeta {
    pub family: Option<String>,
    pub status: Option<String>,
    pub freshness: Option<String>,
    pub title: Option<String>,
    pub module: Option<String>,
    pub path_globs: Vec<String>,
    pub code_ref_paths: Vec<String>,
}

/// Extract FPA and path-matched recall metadata once from a parsed Markdown document (`0` I/O).
#[must_use]
pub fn extract_note_recall_meta(doc: &ParsedDocument) -> NoteRecallMeta {
    let Some(fm) = doc.frontmatter.as_ref() else {
        return NoteRecallMeta::default();
    };
    let family = get_trimmed_string(fm, "family");
    let status = get_trimmed_string(fm, "status").map(|s| s.to_ascii_lowercase());
    let freshness = get_trimmed_string(fm, "freshness").map(|s| s.to_ascii_lowercase());
    let title = get_trimmed_string(fm, "title");
    let module = get_trimmed_string(fm, "module");
    let path_globs = extract_string_list(fm.get("path_globs"));
    let code_ref_paths = extract_code_ref_paths(fm.get("code_refs"));
    NoteRecallMeta {
        family,
        status,
        freshness,
        title,
        module,
        path_globs,
        code_ref_paths,
    }
}

fn get_trimmed_string(fm: &BTreeMap<String, FrontmatterValue>, key: &str) -> Option<String> {
    fm.get(key)
        .and_then(FrontmatterValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn extract_string_list(val: Option<&FrontmatterValue>) -> Vec<String> {
    let mut out = Vec::new();
    match val {
        Some(FrontmatterValue::String(s)) => push_non_empty(&mut out, s),
        Some(FrontmatterValue::Seq(items)) => {
            for item in items {
                if let FrontmatterValue::String(s) = item {
                    push_non_empty(&mut out, s);
                }
            }
        }
        _ => {}
    }
    out
}

fn extract_code_ref_paths(val: Option<&FrontmatterValue>) -> Vec<String> {
    let mut out = Vec::new();
    let Some(FrontmatterValue::Seq(items)) = val else {
        return out;
    };
    for item in items {
        match item {
            FrontmatterValue::String(s) => push_non_empty(&mut out, s),
            FrontmatterValue::Map(map) => {
                if let Some(FrontmatterValue::String(p)) = map.get("path") {
                    push_non_empty(&mut out, p);
                }
            }
            _ => {}
        }
    }
    out
}

fn push_non_empty(out: &mut Vec<String>, raw: &str) {
    let trimmed = raw.trim().trim_start_matches("./");
    if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
        out.push(trimmed.to_owned());
    }
}

/// FPA (`Family-Provenance-Authority`) serving-time admission options (`C1-FPA`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct FpaOptions {
    /// When `true`, disables default exclusion of `superseded|archived|rejected|deprecated|stale`
    /// and `freshness: stale`.
    pub include_historical: bool,
    /// When `true`, additionally excludes `status: proposed` notes from default retrieval.
    pub exclude_proposed: bool,
}

/// Return `true` when a note is excluded from default conceptual retrieval under FPA rules.
#[must_use]
pub fn is_fpa_excluded(meta: &NoteRecallMeta, opts: FpaOptions) -> bool {
    if opts.include_historical {
        return false;
    }
    let excluded_status = matches!(
        meta.status.as_deref(),
        Some("superseded" | "archived" | "rejected" | "deprecated" | "stale")
    );
    let excluded_freshness = matches!(meta.freshness.as_deref(), Some("stale"));
    let excluded_proposed = opts.exclude_proposed && meta.status.as_deref() == Some("proposed");
    excluded_status || excluded_freshness || excluded_proposed
}

/// Authority precedence tuple `(status_rank, freshness_rank)` for FPA `family:` deduplication.
///
/// Higher tuple wins:
/// - `status`: `accepted | current | active` (3) > unset/other (2) > `draft | review` (1) > `proposed` (0)
/// - `freshness`: `fresh | durable | evergreen | permanent` / unset (2) > `aging` (1) > other (0)
#[must_use]
pub fn fpa_authority_rank(meta: &NoteRecallMeta) -> (u8, u8) {
    let status_rank = match meta.status.as_deref() {
        Some("accepted" | "current" | "active") => 3,
        Some("draft" | "review") => 1,
        Some("proposed") => 0,
        _ => 2,
    };
    let freshness_rank = match meta.freshness.as_deref() {
        None | Some("fresh" | "durable" | "evergreen" | "permanent") => 2,
        Some("aging") => 1,
        _ => 0,
    };
    (status_rank, freshness_rank)
}

/// Collapse retrieval hits sharing a non-empty `family:` slug to at most 1 authoritative
/// representative per family, returning `(kept_hits, collapsed_family_count)`.
///
/// Preserves the input ordering of surviving representatives while promoting the highest
/// `(authority_rank DESC, score DESC, locator ASC)` candidate for each family.
#[must_use]
pub fn collapse_family_hits<T, FLoc, FScore, FMeta>(
    items: Vec<T>,
    locator_of: FLoc,
    score_of: FScore,
    meta_of: FMeta,
) -> (Vec<T>, usize)
where
    FLoc: Fn(&T) -> &Locator,
    FScore: Fn(&T) -> f64,
    FMeta: Fn(&Locator) -> NoteRecallMeta,
{
    let mut best_by_family: BTreeMap<String, (usize, (u8, u8), f64, Locator)> = BTreeMap::new();
    let mut item_families: Vec<Option<String>> = Vec::with_capacity(items.len());

    for (idx, item) in items.iter().enumerate() {
        let loc = locator_of(item);
        let meta = meta_of(loc);
        let Some(fam) = meta.family.as_ref().map(|f| f.to_ascii_lowercase()) else {
            item_families.push(None);
            continue;
        };
        let rank = fpa_authority_rank(&meta);
        let score = score_of(item);
        let replace = match best_by_family.get(&fam) {
            None => true,
            Some((_, prev_rank, prev_score, prev_loc)) => rank
                .cmp(prev_rank)
                .then_with(|| score.total_cmp(prev_score))
                .then_with(|| prev_loc.cmp(loc))
                .is_gt(),
        };
        if replace {
            best_by_family.insert(fam.clone(), (idx, rank, score, loc.clone()));
        }
        item_families.push(Some(fam));
    }

    let mut kept = Vec::with_capacity(items.len());
    let mut collapsed = 0usize;
    for (idx, (item, fam_opt)) in items.into_iter().zip(item_families).enumerate() {
        match fam_opt {
            None => kept.push(item),
            Some(fam) => {
                if best_by_family
                    .get(&fam)
                    .is_some_and(|(w, _, _, _)| *w == idx)
                {
                    kept.push(item);
                } else {
                    collapsed += 1;
                }
            }
        }
    }
    (kept, collapsed)
}

/// Validate a caller-supplied repo-relative dirty path (`C6`, Rule #18 fail-closed).
pub fn validate_dirty_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("dirty_paths entries must not be empty".to_owned());
    }
    if trimmed.starts_with('/') || trimmed.contains('\\') || trimmed.contains('\0') {
        return Err(format!(
            "dirty path '{raw}' must be a repo-relative POSIX path without backslashes or NUL"
        ));
    }
    let mut segs: Vec<&str> = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(format!(
                "dirty path '{raw}' must not contain parent '..' segments"
            ));
        }
        segs.push(seg);
    }
    if segs.is_empty() {
        return Err(format!("dirty path '{raw}' resolved to an empty path"));
    }
    Ok(segs.join("/"))
}

/// Deterministic, bounded POSIX path-glob matcher supporting `*`, `**`, and `?` (`0` external crates).
#[must_use]
pub fn match_path_glob(pattern: &str, path: &str) -> bool {
    let pat_norm = pattern.trim().trim_start_matches("./");
    let path_norm = path.trim().trim_start_matches("./");
    if pat_norm.is_empty() || path_norm.is_empty() {
        return false;
    }
    let pat_segs: Vec<&str> = pat_norm.split('/').filter(|s| !s.is_empty()).collect();
    let path_segs: Vec<&str> = path_norm.split('/').filter(|s| !s.is_empty()).collect();
    if pat_segs.len() > 64 || path_segs.len() > 64 {
        return false;
    }
    match_segments(&pat_segs, &path_segs)
}

fn match_segments(pat: &[&str], path: &[&str]) -> bool {
    let (m, n) = (pat.len(), path.len());
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[0][0] = true;
    for i in 1..=m {
        if pat[i - 1] == "**" {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=m {
        for j in 1..=n {
            if pat[i - 1] == "**" {
                dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
            } else if dp[i - 1][j - 1] && match_single_segment(pat[i - 1], path[j - 1]) {
                dp[i][j] = true;
            }
        }
    }
    dp[m][n]
}

fn match_single_segment(pat: &str, seg: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let s: Vec<char> = seg.chars().collect();
    let (mut pi, mut si) = (0usize, 0usize);
    let (mut star_pi, mut star_si) = (None, 0usize);
    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_si = si;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_si += 1;
            si = star_si;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Check if a repo-relative dirty path falls inside a note's declared `module` prefix.
#[must_use]
pub fn match_module_prefix(module: &str, dirty_path: &str) -> bool {
    let m = module.trim().trim_matches('/');
    if m.is_empty() {
        return false;
    }
    if dirty_path == m || dirty_path.starts_with(&format!("{m}/")) {
        return true;
    }
    // Segment match (e.g. `module: tb-cognition` matches `crates/domain/tb-cognition/src/lib.rs`).
    dirty_path.split('/').any(|seg| seg == m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn member_paths_round_trip_and_reject_escapes() {
        let paths = MemberPaths {
            note_root_rel: Some(".2brain/memory".to_owned()),
            ..MemberPaths::default()
        };
        assert_eq!(
            paths.note_rel_to_member_rel("facts/auth.md"),
            ".2brain/memory/facts/auth.md"
        );
        assert_eq!(
            paths.member_rel_to_note_rel(".2brain/memory/facts/auth.md"),
            Some("facts/auth.md")
        );
        assert_eq!(paths.member_rel_to_note_rel("src/lib.rs"), None);
        assert!(normalize_member_subpath("../escape", "memory_root").is_err());
        assert!(normalize_member_subpath(".2brain/engine/sub", "memory_root").is_err());
        assert_eq!(
            normalize_member_subpath("./.2brain/memory/", "memory_root").unwrap(),
            Some(".2brain/memory".to_owned())
        );
    }

    #[test]
    fn fpa_exclusion_and_family_dedup_select_authoritative_winner() {
        let superseded = NoteRecallMeta {
            family: Some("auth-flow".to_owned()),
            status: Some("superseded".to_owned()),
            ..NoteRecallMeta::default()
        };
        let stale_fresh = NoteRecallMeta {
            freshness: Some("stale".to_owned()),
            ..NoteRecallMeta::default()
        };
        let proposed = NoteRecallMeta {
            family: Some("auth-flow".to_owned()),
            status: Some("proposed".to_owned()),
            ..NoteRecallMeta::default()
        };
        let accepted = NoteRecallMeta {
            family: Some("auth-flow".to_owned()),
            status: Some("accepted".to_owned()),
            ..NoteRecallMeta::default()
        };
        assert!(is_fpa_excluded(&superseded, FpaOptions::default()));
        assert!(is_fpa_excluded(&stale_fresh, FpaOptions::default()));
        assert!(!is_fpa_excluded(&proposed, FpaOptions::default()));
        assert!(is_fpa_excluded(
            &proposed,
            FpaOptions {
                include_historical: false,
                exclude_proposed: true,
            }
        ));
        assert!(!is_fpa_excluded(
            &superseded,
            FpaOptions {
                include_historical: true,
                exclude_proposed: false,
            }
        ));

        let loc_p = Locator::new("r", "decisions/proposed.md").unwrap();
        let loc_a = Locator::new("r", "decisions/accepted.md").unwrap();
        let loc_u = Locator::new("r", "notes/unrelated.md").unwrap();
        let meta_map = BTreeMap::from([
            (loc_p.clone(), proposed),
            (loc_a.clone(), accepted),
            (loc_u.clone(), NoteRecallMeta::default()),
        ]);
        let hits = vec![
            (loc_p.clone(), 10.0),
            (loc_a.clone(), 5.0),
            (loc_u.clone(), 3.0),
        ];
        let (kept, collapsed) = collapse_family_hits(
            hits,
            |(l, _)| l,
            |(_, s)| *s,
            |l| meta_map.get(l).cloned().unwrap_or_default(),
        );
        assert_eq!(collapsed, 1);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].0, loc_a);
        assert_eq!(kept[1].0, loc_u);
    }

    #[test]
    fn glob_and_dirty_path_validation() {
        assert!(match_path_glob(
            "crates/**/tb-cognition/*.rs",
            "crates/domain/tb-cognition/lib.rs"
        ));
        assert!(match_path_glob("src/*.rs", "src/main.rs"));
        assert!(!match_path_glob("src/*.rs", "src/sub/main.rs"));
        assert!(match_path_glob("**/*.rs", "a/b/c.rs"));
        assert!(validate_dirty_path("../secret").is_err());
        assert!(validate_dirty_path("/etc/passwd").is_err());
        assert_eq!(
            validate_dirty_path("./crates/app/src/lib.rs").unwrap(),
            "crates/app/src/lib.rs"
        );
    }
}
