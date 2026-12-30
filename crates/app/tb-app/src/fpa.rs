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

pub const DEFAULT_WAKEUP_RECALL_ITEMS: usize = 5;
pub const MAX_WAKEUP_RECALL_ITEMS: usize = 10;
pub const DEFAULT_WAKEUP_RECALL_BYTES: usize = 1_200;
pub const MAX_WAKEUP_RECALL_BYTES: usize = 4_096;
pub const MAX_DIRTY_PATHS: usize = 256;
pub const MAX_DIRTY_PATH_BYTES: usize = 4_096;
const MAX_GLOB_SEG_CHARS: usize = 256;

/// Parameters for [`crate::App::wakeup_with_options`] (`C6`: fast path-matched recall).
#[derive(Clone, Debug)]
pub struct WakeupOptions<'a> {
    pub max_tokens: usize,
    pub repo_filter: Option<&'a str>,
    pub dirty_paths: &'a [String],
    pub max_recall_items: usize,
    pub max_recall_bytes: usize,
    pub include_historical: bool,
}

/// Standard section heading for surfaced rejected approaches (`Issue #12`).
pub const REJECTED_APPROACHES_HEADING: &str = "Rejected Approaches (Do Not Retry)";

/// Compact recalled `rejected_approach` warning surfaced alongside active solutions in
/// `tb_search`, `tb_context`, and `2brain sleep` (`Issue #12`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RejectedApproachMatch {
    pub repo: String,
    pub path: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rationale: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejected_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<String>,
    pub score: f64,
}

/// Return `true` when an indexed note represents a first-class `rejected_approach` record
/// (matching either `type: rejected_approach` or backward-compatible `kind: rejected_approach`).
#[must_use]
pub fn is_rejected_approach_note(file: &crate::IndexedFile) -> bool {
    if file
        .declared_type
        .as_deref()
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("rejected_approach"))
    {
        return true;
    }
    file.doc
        .frontmatter
        .as_ref()
        .and_then(|fm| fm.get("kind"))
        .and_then(FrontmatterValue::as_str)
        .is_some_and(|k| k.trim().eq_ignore_ascii_case("rejected_approach"))
}

fn truncate_meta_chars(raw: &str, max_chars: usize) -> String {
    let collapsed: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let mut out: String = collapsed
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect();
    out.push('…');
    out
}

/// Scoped query parameters for [`collect_matching_rejected_approaches`].
pub(crate) struct RejectedRecallQuery<'a> {
    pub query: &'a str,
    pub repo: Option<&'a str>,
    pub fpa: FpaOptions,
    pub validated_as_of: Option<&'a str>,
    pub not_yet_known_locs: &'a std::collections::BTreeSet<Locator>,
    pub active_as_of_locs: &'a std::collections::BTreeSet<Locator>,
    pub linked_from: Option<&'a std::collections::BTreeSet<Locator>>,
    pub limit: usize,
}

fn collect_scoped_linked_targets(
    snap: &crate::VaultSnapshot,
    linked_from: Option<&std::collections::BTreeSet<Locator>>,
    repo: Option<&str>,
) -> std::collections::BTreeSet<Locator> {
    let mut targets = std::collections::BTreeSet::new();
    let Some(selected) = linked_from else {
        return targets;
    };
    for sel in selected {
        let Some(nid) = snap.graph.node_id(sel) else {
            continue;
        };
        let neighbors = snap
            .graph
            .out_neighbors(nid)
            .0
            .iter()
            .chain(snap.graph.in_neighbors(nid).0.iter());
        for &v in neighbors {
            if let Some(loc) = snap.graph.locator(v)
                && repo.is_none_or(|r| loc.repo == r)
            {
                targets.insert(loc.clone());
            }
        }
    }
    targets
}

fn is_future_rejected_date(
    observed_at: Option<&str>,
    rejected_at: Option<&str>,
    as_of: &str,
) -> bool {
    let is_future = |raw: Option<&str>| {
        raw.and_then(tb_cognition::parse_iso_date_prefix)
            .is_some_and(|d| d > as_of)
    };
    is_future(observed_at) || is_future(rejected_at)
}

pub(crate) fn compute_search_as_of_sets(
    snap: &crate::VaultSnapshot,
    repo: Option<&str>,
    exact: bool,
    as_of: Option<&str>,
) -> (
    std::collections::BTreeSet<Locator>,
    std::collections::BTreeSet<Locator>,
) {
    if !exact && as_of.is_some() {
        let scoped_claims = crate::extract_claims_scoped(snap, repo);
        compute_as_of_sets(&scoped_claims, as_of)
    } else {
        (
            std::collections::BTreeSet::new(),
            std::collections::BTreeSet::new(),
        )
    }
}

pub(crate) fn resolve_search_ref_days(as_of: Option<&str>) -> Result<Option<i64>, crate::AppError> {
    match as_of {
        Some(raw) => tb_search::parse_iso_date_exact(raw)
            .map(Some)
            .ok_or_else(|| {
                crate::AppError::InvalidArguments(format!(
                    "invalid 'as_of' date '{raw}' (expected strict YYYY-MM-DD)"
                ))
            }),
        None => Ok(std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|d| (d.as_secs() / 86_400) as i64)),
    }
}

pub(crate) struct SearchPayloadMeta<'a> {
    pub(crate) query: &'a str,
    pub(crate) query_class: tb_search::QueryClass,
    pub(crate) alpha: f64,
    pub(crate) exact: bool,
    pub(crate) as_of: Option<&'a str>,
    pub(crate) ignore_freshness: bool,
    pub(crate) fpa: FpaOptions,
    pub(crate) collapsed_family_count: usize,
}

pub(crate) fn build_search_object(
    meta: &SearchPayloadMeta<'_>,
    matches: Vec<serde_json::Value>,
    rejected: Vec<RejectedApproachMatch>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut obj = serde_json::Map::new();
    obj.insert("query".into(), serde_json::json!(meta.query));
    obj.insert("query_class".into(), serde_json::json!(meta.query_class));
    obj.insert("alpha".into(), serde_json::json!(meta.alpha));
    obj.insert("exact".into(), serde_json::json!(meta.exact));
    obj.insert("as_of".into(), serde_json::json!(meta.as_of));
    obj.insert(
        "ignore_freshness".into(),
        serde_json::json!(meta.ignore_freshness),
    );
    obj.insert(
        "include_historical".into(),
        serde_json::json!(meta.fpa.include_historical),
    );
    obj.insert(
        "exclude_proposed".into(),
        serde_json::json!(meta.fpa.exclude_proposed),
    );
    if meta.collapsed_family_count > 0 {
        obj.insert(
            "collapsed_family_count".into(),
            serde_json::json!(meta.collapsed_family_count),
        );
    }
    obj.insert("matches".into(), serde_json::json!(matches));
    if !rejected.is_empty() {
        obj.insert(
            "rejected_approaches_heading".into(),
            serde_json::json!(crate::REJECTED_APPROACHES_HEADING),
        );
        obj.insert("rejected_approaches".into(), serde_json::json!(rejected));
    }
    obj
}

fn count_rejected_term_overlap(
    q_terms: &std::collections::BTreeSet<String>,
    fields: &[&str],
) -> usize {
    if q_terms.is_empty() {
        return 0;
    }
    let hay = fields.join(" ");
    let doc_tokens: std::collections::BTreeSet<String> = tb_syntax::tokenize(&hay)
        .into_iter()
        .map(|t| t.term)
        .collect();
    q_terms.iter().filter(|t| doc_tokens.contains(*t)).count()
}

struct RejectedScoreCtx<'a> {
    snap: &'a crate::VaultSnapshot,
    req: &'a RejectedRecallQuery<'a>,
    q_terms: std::collections::BTreeSet<String>,
    linked_targets: std::collections::BTreeSet<Locator>,
}

fn is_rejected_note_admitted(
    ctx: &RejectedScoreCtx<'_>,
    loc: &Locator,
    file: &crate::IndexedFile,
) -> bool {
    if ctx.req.repo.is_some_and(|r| loc.repo != r) || !is_rejected_approach_note(file) {
        return false;
    }
    let active_fpa = FpaOptions {
        include_historical: false,
        exclude_proposed: ctx.req.fpa.exclude_proposed,
    };
    !ctx.req.not_yet_known_locs.contains(loc)
        && !is_note_fpa_excluded(ctx.snap, loc, active_fpa, ctx.req.active_as_of_locs)
}

fn score_rejected_approach_candidate(
    ctx: &RejectedScoreCtx<'_>,
    loc: &Locator,
    file: &crate::IndexedFile,
) -> Option<RejectedApproachMatch> {
    if !is_rejected_note_admitted(ctx, loc, file) {
        return None;
    }
    let fm = file.doc.frontmatter.as_ref();
    let rejected_at = fm.and_then(|m| get_trimmed_string(m, "rejected_at"));
    let observed_at = fm.and_then(|m| get_trimmed_string(m, "observed_at"));
    if ctx.req.validated_as_of.is_some_and(|as_of| {
        is_future_rejected_date(observed_at.as_deref(), rejected_at.as_deref(), as_of)
    }) {
        return None;
    }
    let rationale = fm
        .and_then(|m| get_trimmed_string(m, "rationale"))
        .map(|r| truncate_meta_chars(&r, 280));
    let provenance = fm
        .and_then(|m| get_trimmed_string(m, "provenance"))
        .map(|p| truncate_meta_chars(&p, 128));
    let title = truncate_meta_chars(
        &ctx.snap
            .recall_meta_for(loc)
            .title
            .unwrap_or_else(|| crate::file_stem(&loc.path).to_owned()),
        120,
    );
    let description = file
        .description
        .as_deref()
        .map(|d| truncate_meta_chars(d, 200));
    let is_linked = ctx.linked_targets.contains(loc);
    let overlap = count_rejected_term_overlap(
        &ctx.q_terms,
        &[
            &title,
            description.as_deref().unwrap_or(""),
            rationale.as_deref().unwrap_or(""),
            file.body(),
        ],
    );
    if !is_linked && overlap == 0 {
        return None;
    }
    let link_bonus = if is_linked { 0.5 } else { 0.0 };
    let score = if ctx.q_terms.is_empty() {
        f64::from(u8::from(is_linked))
    } else {
        (overlap as f64 / ctx.q_terms.len() as f64) + link_bonus
    };
    Some(RejectedApproachMatch {
        repo: loc.repo.clone(),
        path: loc.path.clone(),
        title,
        description,
        rationale,
        rejected_at,
        provenance,
        score,
    })
}

/// Collect matching active `rejected_approach` notes scoped strictly by `repo`, `as_of`, and FPA.
///
/// Retired warnings (`status: superseded|archived|rejected|deprecated|stale` or `freshness: stale`)
/// are ALWAYS excluded from the unconditional `"Rejected Approaches (Do Not Retry)"` section even
/// when `fpa.include_historical == true`, and notes whose `observed_at` or `rejected_at` exceeds
/// `validated_as_of` are strictly excluded from retrospective recall (Rules #34, #54).
#[must_use]
pub(crate) fn collect_matching_rejected_approaches(
    snap: &crate::VaultSnapshot,
    req: &RejectedRecallQuery<'_>,
) -> Vec<RejectedApproachMatch> {
    let ctx = RejectedScoreCtx {
        snap,
        req,
        q_terms: tb_syntax::tokenize(req.query)
            .into_iter()
            .map(|t| t.term)
            .filter(|t| t.chars().count() >= 2)
            .collect(),
        linked_targets: collect_scoped_linked_targets(snap, req.linked_from, req.repo),
    };
    let mut scored: Vec<(f64, Locator, RejectedApproachMatch)> = snap
        .files
        .iter()
        .filter_map(|(loc, file)| {
            let item = score_rejected_approach_candidate(&ctx, loc, file)?;
            Some((item.score, loc.clone(), item))
        })
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored
        .into_iter()
        .take(req.limit)
        .map(|(_, _, item)| item)
        .collect()
}

/// One FPA-filtered path-matched note emitted under `wakeup.matched_notes` (`C6`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct WakeupRecallMatch {
    pub locator: String,
    pub repo: String,
    pub path: String,
    pub kind: Option<String>,
    pub title: String,
    pub tldr: String,
    pub matched_by: &'static str,
    pub freshness: Option<String>,
}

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
        match self.note_root_prefix() {
            Some(prefix) => {
                if trimmed.is_empty() {
                    prefix.to_owned()
                } else {
                    format!("{prefix}/{trimmed}")
                }
            }
            None => trimmed.to_owned(),
        }
    }

    /// Translate a `member_root`-relative POSIX path into a canonical `Locator.path`
    /// relative to `note_root`. Returns `None` if `member_rel` lies outside `note_root`.
    #[must_use]
    pub fn member_rel_to_note_rel<'a>(&self, member_rel: &'a str) -> Option<&'a str> {
        let trimmed = member_rel.trim_start_matches('/');
        match self.note_root_prefix() {
            Some(prefix) => {
                let rest = trimmed.strip_prefix(prefix)?;
                let rest = rest.strip_prefix('/')?;
                (!rest.is_empty()).then_some(rest)
            }
            None => (!trimmed.is_empty()).then_some(trimmed),
        }
    }

    /// Return the normalized `note_root` prefix (`".2brain/memory"` or `None` for repo root).
    #[must_use]
    pub fn note_root_prefix(&self) -> Option<&str> {
        self.note_root_rel
            .as_deref()
            .map(|s| s.trim().trim_start_matches("./").trim_matches('/'))
            .filter(|s| !s.is_empty() && *s != ".")
    }
}

fn has_forbidden_path_chars(raw: &str) -> bool {
    raw.starts_with('/') || raw.contains('\\') || raw.contains('\0')
}

fn parse_safe_relative_segments<'a>(
    trimmed: &'a str,
    label: &str,
    raw: &str,
) -> Result<Vec<&'a str>, String> {
    if has_forbidden_path_chars(trimmed) {
        return Err(format!(
            "{label} '{raw}' must be a relative POSIX path without backslashes or NUL"
        ));
    }
    let mut segs = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(format!(
                "{label} '{raw}' must not contain parent '..' segments"
            ));
        }
        segs.push(seg);
    }
    Ok(segs)
}

fn is_reserved_memory_root(normalized: &str) -> bool {
    let overlaps_git = normalized == ".git" || normalized.starts_with(".git/");
    let overlaps_engine =
        normalized == ".2brain/engine" || normalized.starts_with(".2brain/engine/");
    overlaps_git || overlaps_engine
}

/// Validate a member-relative path config value (`memory_root` or `code_root`).
///
/// Returns `Ok(None)` for `"."` / empty (meaning `member_root` itself), `Ok(Some(canonical))`
/// for safe POSIX relative directories (e.g. `".2brain/memory"`), or `Err(reason)` if absolute,
/// escaping (`..`), containing backslashes/NUL, or colliding with `.git` / `.2brain/engine`.
pub fn normalize_member_subpath(raw: &str, field_name: &str) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    if matches!(trimmed, "" | "." | "./") {
        return Ok(None);
    }
    let segs = parse_safe_relative_segments(trimmed, field_name, raw)?;
    if segs.is_empty() {
        return Ok(None);
    }
    let normalized = segs.join("/");
    if field_name == "memory_root" && is_reserved_memory_root(&normalized) {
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

/// Return `true` when a note is excluded from conceptual retrieval under FPA rules.
///
/// `exclude_proposed` is evaluated orthogonally to `include_historical`: setting
/// `{ include_historical: true, exclude_proposed: true }` admits historical records
/// while still filtering `status: proposed`.
#[must_use]
pub fn is_fpa_excluded(meta: &NoteRecallMeta, opts: FpaOptions) -> bool {
    if opts.exclude_proposed && meta.status.as_deref() == Some("proposed") {
        return true;
    }
    if opts.include_historical {
        return false;
    }
    let excluded_status = matches!(
        meta.status.as_deref(),
        Some("superseded" | "archived" | "rejected" | "deprecated" | "stale")
    );
    let excluded_freshness = matches!(meta.freshness.as_deref(), Some("stale"));
    excluded_status || excluded_freshness
}

/// Evaluate FPA exclusion for a snapshot note, respecting point-in-time `active_as_of_locs`
/// restoration (claims whose only superseders were `NotYetKnown` as of `as_of`).
#[must_use]
pub(crate) fn is_note_fpa_excluded(
    snap: &crate::VaultSnapshot,
    loc: &Locator,
    fpa: FpaOptions,
    active_as_of_locs: &std::collections::BTreeSet<Locator>,
) -> bool {
    let mut meta = snap.recall_meta_for(loc);
    if active_as_of_locs.contains(loc) && meta.status.as_deref() == Some("superseded") {
        meta.status = None;
    }
    is_fpa_excluded(&meta, fpa)
}

/// Compute `(not_yet_known_locs, active_as_of_locs)` for point-in-time `as_of` retrieval parity
/// across `tb_search` and `tb_context` (`spec/04` §3.1.3).
#[must_use]
pub(crate) fn compute_as_of_sets(
    scoped_claims: &[tb_cognition::ClaimRecord],
    validated_as_of: Option<&str>,
) -> (
    std::collections::BTreeSet<Locator>,
    std::collections::BTreeSet<Locator>,
) {
    let Some(as_of) = validated_as_of else {
        return (
            std::collections::BTreeSet::new(),
            std::collections::BTreeSet::new(),
        );
    };
    let not_yet_known: std::collections::BTreeSet<Locator> = scoped_claims
        .iter()
        .filter(|c| {
            c.observed_at
                .as_deref()
                .and_then(tb_cognition::parse_iso_date_prefix)
                .is_some_and(|obs| obs > as_of)
        })
        .map(|c| c.locator.clone())
        .collect();
    if not_yet_known.is_empty() {
        return (not_yet_known, std::collections::BTreeSet::new());
    }
    let mut future_superseded = std::collections::BTreeSet::new();
    let mut known_superseded = std::collections::BTreeSet::new();
    for c in scoped_claims {
        let is_future = not_yet_known.contains(&c.locator);
        let is_known_active = !is_future
            && !c
                .valid_from
                .as_deref()
                .and_then(tb_cognition::parse_iso_date_prefix)
                .is_some_and(|vf| vf > as_of)
            && !c
                .valid_to
                .as_deref()
                .and_then(tb_cognition::parse_iso_date_prefix)
                .is_some_and(|vt| vt < as_of);
        for target in &c.supersedes {
            if is_future {
                future_superseded.insert(target.clone());
            } else if is_known_active {
                known_superseded.insert(target.clone());
            }
        }
    }
    let active_as_of = future_superseded
        .into_iter()
        .filter(|loc| !known_superseded.contains(loc))
        .collect();
    (not_yet_known, active_as_of)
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
    if trimmed.len() > MAX_DIRTY_PATH_BYTES {
        return Err(format!(
            "dirty path exceeds maximum length ({MAX_DIRTY_PATH_BYTES} bytes)"
        ));
    }
    let segs = parse_safe_relative_segments(trimmed, "dirty path", raw)?;
    if segs.is_empty() {
        return Err(format!("dirty path '{raw}' resolved to an empty path"));
    }
    if segs.len() > 64 || segs.iter().any(|s| s.chars().count() > MAX_GLOB_SEG_CHARS) {
        return Err(format!(
            "dirty path '{raw}' exceeds segment depth (64) or segment length ({MAX_GLOB_SEG_CHARS})"
        ));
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
    let mut prev = vec![false; path.len() + 1];
    let mut curr = vec![false; path.len() + 1];
    prev[0] = true;
    for &p in pat {
        advance_segment_row(p, path, &prev, &mut curr);
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[path.len()]
}

fn advance_segment_row(pat_seg: &str, path: &[&str], prev: &[bool], curr: &mut [bool]) {
    curr.fill(false);
    if pat_seg == "**" {
        curr[0] = prev[0];
        for j in 1..=path.len() {
            curr[j] = prev[j] || curr[j - 1];
        }
        return;
    }
    for (j, &seg) in path.iter().enumerate() {
        curr[j + 1] = prev[j] && match_single_segment(pat_seg, seg);
    }
}

fn match_single_segment(pat: &str, seg: &str) -> bool {
    if !pat.contains(['*', '?']) {
        return pat == seg;
    }
    let s: Vec<char> = seg.chars().collect();
    if s.len() > MAX_GLOB_SEG_CHARS {
        return false;
    }
    let mut pat_chars: Vec<char> = Vec::with_capacity(pat.len().min(MAX_GLOB_SEG_CHARS));
    for ch in pat.chars() {
        if ch == '*' && pat_chars.last() == Some(&'*') {
            continue;
        }
        if pat_chars.len() >= MAX_GLOB_SEG_CHARS {
            return false;
        }
        pat_chars.push(ch);
    }
    let mut prev = vec![false; s.len() + 1];
    let mut curr = vec![false; s.len() + 1];
    prev[0] = true;
    for pc in pat_chars {
        advance_char_row(pc, &s, &prev, &mut curr);
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[s.len()]
}

fn advance_char_row(pc: char, seg: &[char], prev: &[bool], curr: &mut [bool]) {
    curr.fill(false);
    if pc == '*' {
        curr[0] = prev[0];
        for j in 1..=seg.len() {
            curr[j] = prev[j] || curr[j - 1];
        }
        return;
    }
    for (j, &sc) in seg.iter().enumerate() {
        let char_ok = pc == '?' || pc == sc;
        curr[j + 1] = prev[j] && char_ok;
    }
}

/// Check if a repo-relative dirty path falls inside a note's declared `module` prefix.
#[must_use]
pub fn match_module_prefix(module: &str, dirty_path: &str) -> bool {
    let m = module.trim().trim_matches('/');
    if m.is_empty() {
        return false;
    }
    if dirty_path == m
        || dirty_path
            .strip_prefix(m)
            .is_some_and(|r| r.starts_with('/'))
    {
        return true;
    }
    // Segment match (e.g. `module: tb-cognition` matches `crates/domain/tb-cognition/src/lib.rs`).
    dirty_path.split('/').any(|seg| seg == m)
}

/// Validate and deduplicate a slice of caller-supplied dirty paths (`C6`, Rule #18 fail-closed).
pub fn normalize_dirty_paths(raw_paths: &[String]) -> Result<Vec<String>, String> {
    if raw_paths.len() > MAX_DIRTY_PATHS {
        return Err(format!(
            "dirty_paths exceeds maximum count ({MAX_DIRTY_PATHS})"
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut normalized = Vec::with_capacity(raw_paths.len());
    for raw in raw_paths {
        let clean = validate_dirty_path(raw)?;
        if seen.insert(clean.clone()) {
            normalized.push(clean);
        }
    }
    Ok(normalized)
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum DirtyPathMatchKind {
    CodeRef,
    PathGlob,
    Module,
}

impl DirtyPathMatchKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::CodeRef => "code_ref",
            Self::PathGlob => "path_glob",
            Self::Module => "module",
        }
    }

    const fn score(self) -> f64 {
        match self {
            Self::CodeRef => 3.0,
            Self::PathGlob => 2.0,
            Self::Module => 1.0,
        }
    }
}

/// Bounded `wakeup --dirty-paths` recall result with explicit truncation accounting.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WakeupMatchedNotes {
    pub(crate) items: Vec<WakeupRecallMatch>,
    pub(crate) total: usize,
    pub(crate) truncated: bool,
}

/// Collect bounded, FPA-filtered path-matched notes for `wakeup --dirty-paths` (`C6`).
#[must_use]
pub(crate) fn collect_wakeup_matched_notes(
    snap: &crate::VaultSnapshot,
    dirty_paths: &[String],
    opts: &WakeupOptions<'_>,
) -> WakeupMatchedNotes {
    let fpa = FpaOptions {
        include_historical: opts.include_historical,
        exclude_proposed: false,
    };
    let mut candidates: Vec<(Locator, f64, (u8, u8), DirtyPathMatchKind)> = snap
        .files
        .keys()
        .filter(|loc| opts.repo_filter.is_none_or(|r| loc.repo == r))
        .filter_map(|loc| {
            let meta = snap.recall_meta_for(loc);
            if is_fpa_excluded(&meta, fpa) {
                return None;
            }
            let kind = best_dirty_path_match(&meta, dirty_paths)?;
            Some((loc.clone(), kind.score(), fpa_authority_rank(&meta), kind))
        })
        .collect();
    candidates.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| a.0.cmp(&b.0))
    });
    if !opts.include_historical {
        candidates = collapse_family_hits(
            candidates,
            |(loc, _, _, _)| loc,
            |(_, score, _, _)| *score,
            |loc| snap.recall_meta_for(loc),
        )
        .0;
    }
    pack_recall_matches(
        snap,
        candidates,
        opts.max_recall_items,
        opts.max_recall_bytes,
    )
}

fn pack_recall_matches(
    snap: &crate::VaultSnapshot,
    candidates: Vec<(Locator, f64, (u8, u8), DirtyPathMatchKind)>,
    max_recall_items: usize,
    max_recall_bytes: usize,
) -> WakeupMatchedNotes {
    let total = candidates.len();
    let max_items = max_recall_items.clamp(1, MAX_WAKEUP_RECALL_ITEMS);
    let max_bytes = max_recall_bytes.clamp(128, MAX_WAKEUP_RECALL_BYTES);
    let mut out = Vec::new();
    let mut used_bytes = 2usize;
    for (loc, _, _, kind) in candidates.into_iter().take(max_items) {
        let Some(file) = snap.files.get(&loc) else {
            continue;
        };
        let item = build_recall_match_item(snap, file, kind);
        let item_bytes = serde_json::to_vec(&item).map_or(0, |b| b.len() + 1);
        if used_bytes.saturating_add(item_bytes) > max_bytes {
            break;
        }
        used_bytes += item_bytes;
        out.push(item);
    }
    let truncated = total > out.len();
    WakeupMatchedNotes {
        items: out,
        total,
        truncated,
    }
}

fn best_dirty_path_match(
    meta: &NoteRecallMeta,
    dirty_paths: &[String],
) -> Option<DirtyPathMatchKind> {
    if dirty_paths
        .iter()
        .any(|dp| meta.code_ref_paths.iter().any(|cr| cr == dp))
    {
        return Some(DirtyPathMatchKind::CodeRef);
    }
    if dirty_paths
        .iter()
        .any(|dp| meta.path_globs.iter().any(|g| match_path_glob(g, dp)))
    {
        return Some(DirtyPathMatchKind::PathGlob);
    }
    let module = meta.module.as_deref()?;
    dirty_paths
        .iter()
        .any(|dp| match_module_prefix(module, dp))
        .then_some(DirtyPathMatchKind::Module)
}

fn build_recall_match_item(
    snap: &crate::VaultSnapshot,
    file: &crate::IndexedFile,
    kind: DirtyPathMatchKind,
) -> WakeupRecallMatch {
    let meta = snap.recall_meta_for(&file.locator);
    let title = meta
        .title
        .clone()
        .unwrap_or_else(|| crate::file_stem(&file.locator.path).to_owned());
    let raw_tldr = file.description.as_deref().unwrap_or_else(|| {
        file.body()
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('#'))
            .unwrap_or("")
    });
    let collapsed: String = raw_tldr.split_whitespace().collect::<Vec<_>>().join(" ");
    let tldr = if collapsed.chars().count() > 160 {
        let mut s: String = collapsed.chars().take(159).collect();
        s.push('…');
        s
    } else {
        collapsed
    };
    WakeupRecallMatch {
        locator: format!("{}::{}", file.locator.repo, file.locator.path),
        repo: file.locator.repo.clone(),
        path: file.locator.path.clone(),
        kind: file.declared_type.clone(),
        title,
        tldr,
        matched_by: kind.as_str(),
        freshness: meta.freshness,
    }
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
        let hits = vec![(loc_p, 10.0), (loc_a.clone(), 5.0), (loc_u.clone(), 3.0)];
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
