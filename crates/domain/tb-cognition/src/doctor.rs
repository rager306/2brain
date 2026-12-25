//! Pure-domain `2brain doctor` engine (0 I/O, Miri-clean).
//!
//! Implements:
//! - Versioned `2brain.doctor/v1` structured check contract (`PASS | WARN | ERROR | SKIP`)
//! - DAG check dependency evaluation with `cascade-skip`
//! - 3-tier fix safety model (`Manual`, `Safe`, `Unsafe`)
//! - 6-class broken-link root-cause classifier (`TemplatePlaceholder`, `GitRenamed`,
//!   `CaseOrFolderDrift`, `FuzzyAliasOrMoc`, `BrokenAnchor`, `MissingConcept`)
//! - Deterministic Levenshtein + token-overlap + MOC-priority ranker and anchor-drift probe

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};
use tb_contracts::Locator;
use tb_syntax::{Anchor, heading_slug};

/// Schema version tag emitted by `2brain doctor --json` and MCP `tb_doctor`.
pub const DOCTOR_SCHEMA_VERSION: &str = "2brain.doctor/v1";

/// Minimum inbound count for a missing concept to be highlighted as a high-demand stub candidate.
pub const HIGH_DEMAND_STUB_THRESHOLD: usize = 3;

/// Minimum fuzzy similarity score to emit a `FuzzyAliasOrMoc` suggestion.
pub const FUZZY_SUGGESTION_MIN_SCORE: f64 = 0.45;

/// Minimum score for a Tier 2 (`Unsafe`) automatic fuzzy link rewrite candidate
/// (near-exact typos or frontmatter aliases; looser semantic MOC matches remain suggestions).
pub const FUZZY_AUTOFIX_MIN_SCORE: f64 = 0.85;

/// Minimum margin over the runner-up candidate for Tier 2 automatic fuzzy rewrite.
pub const FUZZY_AUTOFIX_MIN_MARGIN: f64 = 0.08;

/// Outcome status of a single doctor check.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Pass,
    Warn,
    Error,
    Skip,
}

impl CheckStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Warn => "warn",
            Self::Error => "error",
            Self::Skip => "skip",
        }
    }
}

/// Top-level diagnostic layer / category for `--only <category>`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckCategory {
    Env,
    Journals,
    Config,
    Schema,
    Links,
    Content,
    Graph,
    Governance,
}

impl CheckCategory {
    pub const ALL: &'static [Self] = &[
        Self::Env,
        Self::Journals,
        Self::Config,
        Self::Schema,
        Self::Links,
        Self::Content,
        Self::Graph,
        Self::Governance,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Env => "env",
            Self::Journals => "journals",
            Self::Config => "config",
            Self::Schema => "schema",
            Self::Links => "links",
            Self::Content => "content",
            Self::Graph => "graph",
            Self::Governance => "governance",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "env" => Some(Self::Env),
            "journals" => Some(Self::Journals),
            "config" => Some(Self::Config),
            "schema" => Some(Self::Schema),
            "links" => Some(Self::Links),
            "content" => Some(Self::Content),
            "graph" => Some(Self::Graph),
            "governance" => Some(Self::Governance),
            _ => None,
        }
    }
}

/// Safety tier governing whether a fix may be applied automatically (`ruff`/`biome` model).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FixSafety {
    /// Display-only: human or agent judgement required.
    Manual,
    /// Tier 1 safe fix (`--fix`): deterministic, semantics-preserving, zero data loss.
    Safe,
    /// Tier 2 unsafe fix (`--fix --unsafe-fixes`): alters note text/config semantics.
    Unsafe,
}

impl FixSafety {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Safe => "safe",
            Self::Unsafe => "unsafe",
        }
    }
}

/// 6-class root-cause taxonomy for unresolved or anchor-drifted wikilinks.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrokenLinkCause {
    TemplatePlaceholder,
    GitRenamed,
    CaseOrFolderDrift,
    FuzzyAliasOrMoc,
    BrokenAnchor,
    MissingConcept,
}

impl BrokenLinkCause {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TemplatePlaceholder => "template_placeholder",
            Self::GitRenamed => "git_renamed",
            Self::CaseOrFolderDrift => "case_or_folder_drift",
            Self::FuzzyAliasOrMoc => "fuzzy_alias_or_moc",
            Self::BrokenAnchor => "broken_anchor",
            Self::MissingConcept => "missing_concept",
        }
    }
}

/// Candidate replacement target for a broken wikilink.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LinkSuggestion {
    /// Replacement wikilink target string (stem if unique, otherwise relative path without `.md`).
    pub target: String,
    pub locator: Locator,
    pub score: f64,
    pub reason: String,
    pub is_moc: bool,
}

/// Live indexed target metadata supplied to the pure-domain broken-link classifier.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LiveTargetInfo {
    pub locator: Locator,
    pub stem: String,
    pub stem_lower: String,
    pub path_no_ext: String,
    pub path_no_ext_lower: String,
    pub unique_stem: bool,
    pub is_moc: bool,
    pub in_degree: usize,
    pub declared_type: Option<String>,
    pub aliases_lower: Vec<String>,
    pub tokens: Vec<String>,
}

impl LiveTargetInfo {
    /// Build normalized target metadata from a live note locator, declared type, aliases, and in-degree.
    #[must_use]
    pub fn new(
        locator: Locator,
        unique_stem: bool,
        declared_type: Option<String>,
        aliases: &[String],
        in_degree: usize,
    ) -> Self {
        let path_no_ext = locator
            .path
            .strip_suffix(".md")
            .unwrap_or(&locator.path)
            .to_owned();
        let stem = path_no_ext
            .rsplit('/')
            .next()
            .unwrap_or(&path_no_ext)
            .to_owned();
        let stem_lower = stem.to_ascii_lowercase();
        let path_no_ext_lower = path_no_ext.to_ascii_lowercase();
        let is_moc = declared_type.as_deref().is_some_and(|t| {
            let tl = t.to_ascii_lowercase();
            tl == "moc" || tl.ends_with(".moc") || tl == "map"
        }) || stem_lower.ends_with("-map")
            || stem_lower.ends_with("-moc");
        let aliases_lower: Vec<String> = aliases
            .iter()
            .map(|a| a.trim().to_ascii_lowercase())
            .filter(|a| !a.is_empty())
            .collect();
        let mut token_set: BTreeSet<String> = normalize_slug_tokens(&stem).into_iter().collect();
        for a in &aliases_lower {
            token_set.extend(normalize_slug_tokens(a));
        }
        let tokens: Vec<String> = token_set.into_iter().collect();
        Self {
            locator,
            stem,
            stem_lower,
            path_no_ext,
            path_no_ext_lower,
            unique_stem,
            is_moc,
            in_degree,
            declared_type,
            aliases_lower,
            tokens,
        }
    }

    /// Preferred wikilink target string (stem when unambiguous, relative path without `.md` otherwise).
    #[must_use]
    pub fn preferred_target(&self) -> String {
        if self.unique_stem {
            self.stem.clone()
        } else {
            self.path_no_ext.clone()
        }
    }
}

/// Structured diagnosis of a single unresolved wikilink.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrokenLinkFinding {
    pub source: Locator,
    pub line: usize,
    pub byte_start: usize,
    pub byte_end: usize,
    pub raw: String,
    pub target: String,
    pub field: Option<String>,
    pub target_repo: Option<String>,
    pub anchor: Option<String>,
    pub cause: BrokenLinkCause,
    pub fix_safety: FixSafety,
    pub suggestions: Vec<LinkSuggestion>,
    pub inbound_count: usize,
    pub high_demand_stub_candidate: bool,
    pub fix_command: Option<String>,
}

/// Structured diagnosis of a broken `#heading` or `^block-id` anchor on a resolved note.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AnchorDriftFinding {
    pub source: Locator,
    pub line: usize,
    pub byte_start: usize,
    pub byte_end: usize,
    pub raw: String,
    pub resolved_target: Locator,
    pub missing_anchor: String,
    pub fix_safety: FixSafety,
    pub suggestions: Vec<String>,
}

/// Machine-readable finding attached to a [`DoctorCheck`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DoctorFinding {
    pub check_id: String,
    pub category: CheckCategory,
    pub severity: CheckStatus,
    pub locator: Option<Locator>,
    pub line: Option<usize>,
    pub cause: String,
    pub message: String,
    pub fix_safety: FixSafety,
    pub suggestions: Vec<String>,
    pub fix_command: Option<String>,
}

/// One node in the `2brain doctor` DAG check graph.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub id: String,
    pub category: CheckCategory,
    pub depends_on: Vec<String>,
    pub status: CheckStatus,
    pub summary: String,
    pub fix_safety: FixSafety,
    pub issue_count: usize,
    /// Full (untruncated) count of Tier 1 Safe fixable items in this check.
    #[serde(default)]
    pub safe_fix_count: usize,
    /// Full (untruncated) count of Tier 2 Unsafe fixable items in this check.
    #[serde(default)]
    pub unsafe_fix_count: usize,
    /// Full (untruncated) count of DisplayOnly / Manual issues in this check.
    #[serde(default)]
    pub manual_issue_count: usize,
    pub skip_reason: Option<String>,
    pub findings: Vec<DoctorFinding>,
}

/// Aggregate counts and exit code computed from evaluated checks.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DoctorSummary {
    pub total_checks: usize,
    pub passed: usize,
    pub warned: usize,
    pub errored: usize,
    pub skipped: usize,
    pub safe_fixes_available: usize,
    pub unsafe_fixes_available: usize,
    pub manual_issues: usize,
    pub exit_code: i32,
}

/// Complete `2brain.doctor/v1` diagnostic report.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub schema_version: String,
    pub scope_repo: Option<String>,
    pub strict: bool,
    pub healthy: bool,
    pub summary: DoctorSummary,
    pub checks: Vec<DoctorCheck>,
    pub broken_link_breakdown: BTreeMap<String, usize>,
    pub placeholder_directories: Vec<String>,
    pub high_demand_stubs: Vec<(String, usize)>,
}

/// Exact Unicode character Levenshtein edit distance in $O(\min(|a|, |b|))$ working memory.
#[must_use]
pub fn levenshtein_distance(a: &str, b: &str) -> usize {
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    if a_chars.is_empty() {
        return b_chars.len();
    }
    if b_chars.is_empty() {
        return a_chars.len();
    }
    let (short, long) = if a_chars.len() <= b_chars.len() {
        (&a_chars[..], &b_chars[..])
    } else {
        (&b_chars[..], &a_chars[..])
    };
    let mut prev: Vec<usize> = (0..=short.len()).collect();
    let mut curr: Vec<usize> = vec![0; short.len() + 1];
    for &lc in long {
        curr[0] = prev[0] + 1;
        for (j, &sc) in short.iter().enumerate() {
            let cost = usize::from(lc != sc);
            let del = prev[j + 1] + 1;
            let ins = curr[j] + 1;
            let sub = prev[j] + cost;
            curr[j + 1] = del.min(ins).min(sub);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[short.len()]
}

fn stem_english_token(tok: &str) -> String {
    if tok.len() >= 5 && tok.ends_with("ies") {
        format!("{}y", &tok[..tok.len() - 3])
    } else if tok.len() >= 5 && (tok.ends_with("es") && !tok.ends_with("tes")) {
        tok[..tok.len() - 2].to_owned()
    } else if tok.len() >= 4 && tok.ends_with('s') && !tok.ends_with("ss") {
        tok[..tok.len() - 1].to_owned()
    } else {
        tok.to_owned()
    }
}

/// Split a wikilink target or note stem into normalized lowercase tokens with light English stemming.
#[must_use]
pub fn normalize_slug_tokens(raw: &str) -> Vec<String> {
    let trimmed = raw.strip_suffix(".md").unwrap_or(raw);
    let mut out = Vec::new();
    let mut current = String::new();
    for ch in trimmed.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                current.push(lc);
            }
        } else if !current.is_empty() {
            let tok = std::mem::take(&mut current);
            if tok.chars().count() >= 2 {
                out.push(stem_english_token(&tok));
            }
        }
    }
    if !current.is_empty() && current.chars().count() >= 2 {
        out.push(stem_english_token(&current));
    }
    out.sort();
    out.dedup();
    out
}

/// Directory prefixes whose notes are typically illustrative templates or skills.
pub const PLACEHOLDER_DIR_PREFIXES: &[&str] = &[
    ".claude/skills/",
    ".agents/skills/",
    "ops/skills-archive/",
    "skills-archive/",
    "templates/",
];

/// Return true if `source_path` resides in a skill, template, or archive folder whose wikilinks
/// are typically illustrative examples (`[[A]]`, `[[topic]]`, `[[insight]]`).
#[must_use]
pub fn is_placeholder_source(source_path: &str) -> bool {
    let lower = source_path.to_ascii_lowercase();
    PLACEHOLDER_DIR_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
        || lower.contains("/skills-archive/")
        || lower.contains("/templates/")
        || lower.ends_with("/skill.md")
        || lower == "skill.md"
}

/// Derive a clean directory prefix recommendation for `.2brain/ignore` from a placeholder source path.
#[must_use]
pub fn placeholder_ignore_dir(source_path: &str) -> Option<String> {
    let lower = source_path.to_ascii_lowercase();
    for prefix in PLACEHOLDER_DIR_PREFIXES {
        if lower.starts_with(prefix) {
            return Some(source_path[..prefix.len()].to_owned());
        }
    }
    source_path
        .rsplit_once('/')
        .map(|(dir, _)| format!("{dir}/"))
}

/// Return true when a wikilink target itself is an obvious syntactic placeholder
/// (1-char symbol like `[[A]]`/`[[X]]`, bracketed `<note>`/`{topic}`, or ellipsis `...`).
#[must_use]
pub fn is_explicit_placeholder_token(target: &str) -> bool {
    let t = target.trim();
    if t.is_empty() {
        return true;
    }
    if t.chars().count() == 1 {
        return true;
    }
    if (t.starts_with('<') && t.ends_with('>'))
        || (t.starts_with('{') && t.ends_with('}'))
        || (t.starts_with('[') && t.ends_with(']'))
        || t.contains("...")
    {
        return true;
    }
    let lower = t.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "note-a"
            | "note-b"
            | "note-name"
            | "target-note"
            | "source-note"
            | "other-note"
            | "some-note"
            | "foo"
            | "bar"
            | "baz"
    )
}

/// Classify a single unresolved wikilink into one of the 6 root-cause classes and rank top-3
/// candidate replacements deterministically.
#[must_use]
#[expect(
    clippy::too_many_arguments,
    reason = "pure-domain link classifier receives borrowed span, link fields, and prebuilt lookup tables without allocation"
)]
pub fn classify_broken_link(
    source: &Locator,
    line: usize,
    byte_start: usize,
    byte_end: usize,
    raw: &str,
    target: &str,
    field: Option<&str>,
    target_repo_explicit: Option<&str>,
    anchor: Option<&str>,
    effective_repo: &str,
    live_targets: &[LiveTargetInfo],
    live_by_locator: &HashMap<&Locator, usize>,
    git_renames: &BTreeMap<(String, String), Vec<Locator>>,
    inbound_count: usize,
) -> BrokenLinkFinding {
    let trimmed_target = target.trim();
    let target_no_ext = trimmed_target.strip_suffix(".md").unwrap_or(trimmed_target);
    let target_lower = target_no_ext.to_ascii_lowercase();
    let target_stem = target_no_ext.rsplit('/').next().unwrap_or(target_no_ext);
    let target_stem_lower = target_stem.to_ascii_lowercase();

    // 1. Deterministic Git rename match (checked BEFORE placeholder fallback on real notes;
    //    skipped for skill/template sources so illustrative docs do not get rewritten).
    let is_placeholder_src = is_placeholder_source(&source.path);
    if !is_placeholder_src {
        let mut rename_hits: BTreeSet<Locator> = BTreeSet::new();
        for key in [
            target_no_ext.to_owned(),
            format!("{target_no_ext}.md"),
            target_stem.to_owned(),
        ] {
            if let Some(locs) = git_renames.get(&(effective_repo.to_owned(), key)) {
                for loc in locs {
                    if loc.repo == effective_repo && live_by_locator.contains_key(loc) {
                        rename_hits.insert(loc.clone());
                    }
                }
            }
        }
        if rename_hits.len() == 1 {
            let loc = rename_hits.into_iter().next().expect("len == 1");
            let info = &live_targets[live_by_locator[&loc]];
            return BrokenLinkFinding {
                source: source.clone(),
                line,
                byte_start,
                byte_end,
                raw: raw.to_owned(),
                target: target.to_owned(),
                field: field.map(str::to_owned),
                target_repo: target_repo_explicit.map(str::to_owned),
                anchor: anchor.map(str::to_owned),
                cause: BrokenLinkCause::GitRenamed,
                fix_safety: FixSafety::Safe,
                suggestions: vec![LinkSuggestion {
                    target: info.preferred_target(),
                    locator: loc,
                    score: 1.0,
                    reason: "exact deterministic match from git rename history".to_owned(),
                    is_moc: info.is_moc,
                }],
                inbound_count,
                high_demand_stub_candidate: false,
                fix_command: Some("2brain doctor --fix".to_owned()),
            };
        }
    }

    // 2. Template / skill placeholder detection.
    if is_placeholder_src || is_explicit_placeholder_token(trimmed_target) {
        let ignore_hint = placeholder_ignore_dir(&source.path)
            .map(|dir| format!("Add '{dir}' to .2brain/ignore or wrap example links in backticks"))
            .or_else(|| Some("Wrap placeholder wikilink in inline code backticks".to_owned()));
        return BrokenLinkFinding {
            source: source.clone(),
            line,
            byte_start,
            byte_end,
            raw: raw.to_owned(),
            target: target.to_owned(),
            field: field.map(str::to_owned),
            target_repo: target_repo_explicit.map(str::to_owned),
            anchor: anchor.map(str::to_owned),
            cause: BrokenLinkCause::TemplatePlaceholder,
            fix_safety: FixSafety::Manual,
            suggestions: Vec::new(),
            inbound_count,
            high_demand_stub_candidate: false,
            fix_command: ignore_hint,
        };
    }

    // 3. Case or folder drift: unique live target in the same repo matching case-insensitive path or stem.
    let mut drift_matches: Vec<&LiveTargetInfo> = Vec::new();
    for info in live_targets {
        if info.locator.repo != effective_repo {
            continue;
        }
        if info.path_no_ext_lower == target_lower || info.stem_lower == target_stem_lower {
            drift_matches.push(info);
        }
    }
    if drift_matches.len() == 1 {
        let info = drift_matches[0];
        let reason = if info.path_no_ext_lower == target_lower {
            "unique case-only path match"
        } else if trimmed_target.contains('/') {
            "unique stem moved to another folder"
        } else {
            "unique case-only stem match"
        };
        return BrokenLinkFinding {
            source: source.clone(),
            line,
            byte_start,
            byte_end,
            raw: raw.to_owned(),
            target: target.to_owned(),
            field: field.map(str::to_owned),
            target_repo: target_repo_explicit.map(str::to_owned),
            anchor: anchor.map(str::to_owned),
            cause: BrokenLinkCause::CaseOrFolderDrift,
            fix_safety: FixSafety::Safe,
            suggestions: vec![LinkSuggestion {
                target: info.preferred_target(),
                locator: info.locator.clone(),
                score: 0.98,
                reason: reason.to_owned(),
                is_moc: info.is_moc,
            }],
            inbound_count,
            high_demand_stub_candidate: false,
            fix_command: Some("2brain doctor --fix".to_owned()),
        };
    }

    // 4. Fuzzy alias / MOC / edit-distance + token-overlap ranking within the same repo.
    let query_tokens = normalize_slug_tokens(target_stem);
    let mut scored: Vec<LinkSuggestion> = Vec::new();
    for info in live_targets {
        if info.locator.repo != effective_repo {
            continue;
        }
        let (score, reason) = score_fuzzy_candidate(&target_stem_lower, &query_tokens, info);
        if score >= FUZZY_SUGGESTION_MIN_SCORE {
            scored.push(LinkSuggestion {
                target: info.preferred_target(),
                locator: info.locator.clone(),
                score,
                reason,
                is_moc: info.is_moc,
            });
        }
    }
    scored.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| b.is_moc.cmp(&a.is_moc))
            .then_with(|| a.locator.cmp(&b.locator))
    });
    scored.truncate(3);

    if !scored.is_empty() {
        let top_target = scored[0].target.clone();
        let finding = BrokenLinkFinding {
            source: source.clone(),
            line,
            byte_start,
            byte_end,
            raw: raw.to_owned(),
            target: target.to_owned(),
            field: field.map(str::to_owned),
            target_repo: target_repo_explicit.map(str::to_owned),
            anchor: anchor.map(str::to_owned),
            cause: BrokenLinkCause::FuzzyAliasOrMoc,
            fix_safety: FixSafety::Unsafe,
            suggestions: scored,
            inbound_count,
            high_demand_stub_candidate: false,
            fix_command: Some(format!(
                "2brain doctor --fix --unsafe-fixes --dry-run (candidate: [[{top_target}]])"
            )),
        };
        if is_confident_fuzzy_autofix(&finding) {
            return finding;
        }
        return BrokenLinkFinding {
            fix_safety: FixSafety::Manual,
            fix_command: Some(format!(
                "Review suggested target [[{top_target}]] and update link manually"
            )),
            ..finding
        };
    }

    // 5. Missing concept (no deterministic rename, drift, or close candidate).
    let high_demand = inbound_count >= HIGH_DEMAND_STUB_THRESHOLD;
    let fix_command = if high_demand {
        Some(format!(
            "High-demand missing concept ({inbound_count} references): create note '{target_stem}.md' or remove stale links"
        ))
    } else {
        None
    };
    BrokenLinkFinding {
        source: source.clone(),
        line,
        byte_start,
        byte_end,
        raw: raw.to_owned(),
        target: target.to_owned(),
        field: field.map(str::to_owned),
        target_repo: target_repo_explicit.map(str::to_owned),
        anchor: anchor.map(str::to_owned),
        cause: BrokenLinkCause::MissingConcept,
        fix_safety: FixSafety::Manual,
        suggestions: Vec::new(),
        inbound_count,
        high_demand_stub_candidate: high_demand,
        fix_command,
    }
}

fn score_fuzzy_candidate(
    target_stem_lower: &str,
    query_tokens: &[String],
    info: &LiveTargetInfo,
) -> (f64, String) {
    // Exact alias match (case-insensitive)
    if info
        .aliases_lower
        .iter()
        .any(|a| a == target_stem_lower || a.replace(' ', "-") == target_stem_lower)
    {
        return (0.92, "exact frontmatter alias match".to_owned());
    }

    let max_len = target_stem_lower
        .chars()
        .count()
        .max(info.stem_lower.chars().count());
    let lev_sim = if max_len == 0 {
        0.0
    } else {
        let dist = levenshtein_distance(target_stem_lower, &info.stem_lower);
        1.0 - (dist as f64 / max_len as f64)
    };

    // Token overlap + prefix stem match (e.g. `agent` matches `agentic`).
    let mut matched_q = 0usize;
    let mut prefix_match = false;
    if !query_tokens.is_empty() && !info.tokens.is_empty() {
        for qt in query_tokens {
            if info.tokens.iter().any(|ct| ct == qt) {
                matched_q += 1;
            } else if qt.len() >= 4
                && info
                    .tokens
                    .iter()
                    .any(|ct| ct.starts_with(qt.as_str()) || qt.starts_with(ct.as_str()))
            {
                matched_q += 1;
                prefix_match = true;
            }
        }
    }

    let union_size = query_tokens.len() + info.tokens.len() - matched_q.min(query_tokens.len());
    let jaccard = if union_size > 0 {
        matched_q as f64 / union_size as f64
    } else {
        0.0
    };
    let query_coverage = if !query_tokens.is_empty() {
        matched_q as f64 / query_tokens.len() as f64
    } else {
        0.0
    };

    let mut base = (0.45 * lev_sim + 0.35 * jaccard + 0.20 * query_coverage).clamp(0.0, 1.0);
    if target_stem_lower.len() >= 4
        && (info.stem_lower.contains(target_stem_lower)
            || target_stem_lower.contains(info.stem_lower.as_str()))
    {
        base = (base + 0.14).min(0.95);
    }
    if info.is_moc && matched_q > 0 {
        // Prefer central high-authority MOCs over narrow satellite notes.
        let hub_authority = 0.03 * (1.0 + info.in_degree as f64).ln().min(4.0);
        base = (base + 0.10 + hub_authority).min(0.95);
    }

    let reason = if info.is_moc && matched_q > 0 {
        if prefix_match {
            "canonical MOC with stem/prefix overlap"
        } else {
            "canonical MOC with token overlap"
        }
    } else if lev_sim >= 0.72 {
        "close edit-distance match"
    } else if matched_q > 0 {
        "shared slug tokens"
    } else {
        "fuzzy similarity"
    };
    (base, reason.to_owned())
}

/// Determine whether a `FuzzyAliasOrMoc` finding is unambiguous enough for Tier 2 `--unsafe-fixes`.
#[must_use]
pub fn is_confident_fuzzy_autofix(finding: &BrokenLinkFinding) -> bool {
    if finding.cause != BrokenLinkCause::FuzzyAliasOrMoc {
        return false;
    }
    let Some(first) = finding.suggestions.first() else {
        return false;
    };
    if first.score < FUZZY_AUTOFIX_MIN_SCORE {
        return false;
    }
    match finding.suggestions.get(1) {
        Some(second) => (first.score - second.score) >= FUZZY_AUTOFIX_MIN_MARGIN,
        None => true,
    }
}

/// Probe whether `requested_anchor` resolves in `doc_anchors`.
/// Returns `None` when the anchor exists, or `Some(suggestions)` (top-3 closest anchors) on drift.
#[must_use]
pub fn check_anchor_drift(doc_anchors: &[Anchor], requested_anchor: &str) -> Option<Vec<String>> {
    let trimmed = requested_anchor.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(block_id) = trimmed.strip_prefix('^') {
        let mut block_ids: Vec<&str> = Vec::new();
        for a in doc_anchors {
            if let Anchor::Block { id, .. } = a {
                if id == block_id {
                    return None;
                }
                block_ids.push(id.as_str());
            }
        }
        let mut scored: Vec<(usize, String)> = block_ids
            .into_iter()
            .filter_map(|id| {
                let d = levenshtein_distance(block_id, id);
                (d <= 3).then(|| (d, format!("^{id}")))
            })
            .collect();
        scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        scored.truncate(3);
        return Some(scored.into_iter().map(|(_, s)| s).collect());
    }

    let req_slug = heading_slug(trimmed);
    let mut heading_slugs: Vec<&str> = Vec::new();
    for a in doc_anchors {
        if let Anchor::Heading { slug, text, .. } = a {
            if slug == &req_slug || text.eq_ignore_ascii_case(trimmed) {
                return None;
            }
            heading_slugs.push(slug.as_str());
        }
    }
    let req_tokens = normalize_slug_tokens(&req_slug);
    let mut scored: Vec<(f64, String)> = heading_slugs
        .into_iter()
        .filter_map(|slug| {
            let max_len = req_slug.chars().count().max(slug.chars().count());
            let lev = if max_len == 0 {
                0.0
            } else {
                1.0 - (levenshtein_distance(&req_slug, slug) as f64 / max_len as f64)
            };
            let h_tokens = normalize_slug_tokens(slug);
            let overlap = req_tokens.iter().filter(|t| h_tokens.contains(t)).count();
            let tok_sim = if req_tokens.is_empty() && h_tokens.is_empty() {
                0.0
            } else {
                overlap as f64 / (req_tokens.len().max(h_tokens.len()) as f64)
            };
            let score = 0.6 * lev + 0.4 * tok_sim;
            (score >= 0.40).then(|| (score, slug.to_owned()))
        })
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.truncate(3);
    Some(scored.into_iter().map(|(_, s)| s).collect())
}

/// Suggest closest registered schema types for an `unknown-type` frontmatter value.
#[must_use]
pub fn suggest_schema_types(
    unknown_type: &str,
    available_types: &[String],
    limit: usize,
) -> Vec<String> {
    if limit == 0 || available_types.is_empty() {
        return Vec::new();
    }
    let needle = unknown_type.trim().to_ascii_lowercase();
    let q_tokens = normalize_slug_tokens(&needle);
    let mut scored: Vec<(f64, String)> = available_types
        .iter()
        .map(|cand| {
            let cl = cand.to_ascii_lowercase();
            let max_len = needle.chars().count().max(cl.chars().count());
            let lev = if max_len == 0 {
                0.0
            } else {
                1.0 - (levenshtein_distance(&needle, &cl) as f64 / max_len as f64)
            };
            let c_tokens = normalize_slug_tokens(&cl);
            let overlap = q_tokens.iter().filter(|t| c_tokens.contains(t)).count();
            let tok_sim = if q_tokens.is_empty() {
                0.0
            } else {
                overlap as f64 / q_tokens.len() as f64
            };
            (0.65 * lev + 0.35 * tok_sim, cand.clone())
        })
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.truncate(limit);
    scored.into_iter().map(|(_, name)| name).collect()
}

/// Summary of one open `tb-govern` finding (`finding.open`) or correction (`correction.open`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GovernanceNoteItem {
    pub locator: Locator,
    /// Canonical type leaf (`"finding.open"` or `"correction.open"`).
    pub kind: String,
    /// Optional concise summary (`tldr` or `description`).
    pub summary: Option<String>,
    /// Number of `recurs` links recorded on a `correction.open` note (0 for findings).
    pub recurs_count: usize,
}

/// Summary of one open/blocked/unreconciled `TaskPacket` surfaced by `governance/open-work`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GovernanceTaskItem {
    pub task_id: String,
    pub title: String,
    pub status: String,
    pub unchecked_steps: usize,
    pub unresolved_pending_ops: usize,
}

/// Pure-domain evaluator for the `governance/open-work` doctor check (0 I/O, Miri-clean).
///
/// - `PASS` when 0 open findings, 0 open corrections, and 0 blocked/unreconciled tasks.
/// - `WARN` when open `finding.open` / `correction.open` notes (with `recurs` count) or blocked
///   tasks with `unchecked_steps` exist.
/// - `ERROR` when any `TaskPacket` has unresolved `pending_operations` (`executing`/`unknown`).
#[must_use]
pub fn evaluate_governance_check(
    open_findings: &[GovernanceNoteItem],
    open_corrections: &[GovernanceNoteItem],
    open_tasks: &[GovernanceTaskItem],
    limit: usize,
) -> DoctorCheck {
    let cap = limit.max(1);
    let mut findings: Vec<DoctorFinding> = Vec::new();
    let mut error_count = 0usize;
    let mut warn_count = 0usize;

    // 1. Unreconciled tasks (ERROR) and blocked tasks (WARN), deterministically sorted.
    let mut sorted_tasks: Vec<&GovernanceTaskItem> = open_tasks.iter().collect();
    sorted_tasks.sort_by(|a, b| {
        (b.unresolved_pending_ops > 0)
            .cmp(&(a.unresolved_pending_ops > 0))
            .then_with(|| b.unresolved_pending_ops.cmp(&a.unresolved_pending_ops))
            .then_with(|| a.task_id.cmp(&b.task_id))
    });

    let mut unreconciled_task_count = 0usize;
    let mut blocked_task_count = 0usize;
    for task in sorted_tasks {
        if task.unresolved_pending_ops > 0 {
            unreconciled_task_count += 1;
            error_count += 1;
            if findings.len() < cap {
                findings.push(DoctorFinding {
                    check_id: "governance/open-work".to_owned(),
                    category: CheckCategory::Governance,
                    severity: CheckStatus::Error,
                    locator: None,
                    line: None,
                    cause: "unreconciled-task-operations".to_owned(),
                    message: format!(
                        "task '{}' ({}) has {} unresolved pending operation(s)",
                        task.task_id, task.title, task.unresolved_pending_ops
                    ),
                    fix_safety: FixSafety::Manual,
                    suggestions: vec![format!(
                        "reconcile pending mutations and checkpoint task '{}'",
                        task.task_id
                    )],
                    fix_command: None,
                });
            }
        } else if task.status.eq_ignore_ascii_case("blocked") {
            blocked_task_count += 1;
            warn_count += 1;
            if findings.len() < cap {
                findings.push(DoctorFinding {
                    check_id: "governance/open-work".to_owned(),
                    category: CheckCategory::Governance,
                    severity: CheckStatus::Warn,
                    locator: None,
                    line: None,
                    cause: "blocked-task".to_owned(),
                    message: format!(
                        "task '{}' ({}) is blocked ({} unchecked step(s))",
                        task.task_id, task.title, task.unchecked_steps
                    ),
                    fix_safety: FixSafety::Manual,
                    suggestions: vec![format!(
                        "inspect `2brain task show <workspace> --id {}` or `tb_task_next_step`",
                        task.task_id
                    )],
                    fix_command: None,
                });
            }
        }
    }

    // 2. Open `correction.open` notes sorted by descending `recurs_count`, then Locator.
    let mut sorted_corrections: Vec<&GovernanceNoteItem> = open_corrections.iter().collect();
    sorted_corrections.sort_by(|a, b| {
        b.recurs_count
            .cmp(&a.recurs_count)
            .then_with(|| a.locator.cmp(&b.locator))
    });
    let total_recurs: usize = sorted_corrections.iter().map(|c| c.recurs_count).sum();
    for item in sorted_corrections {
        warn_count += 1;
        if findings.len() < cap {
            let detail = item
                .summary
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(|s| format!(": {s}"))
                .unwrap_or_default();
            findings.push(DoctorFinding {
                check_id: "governance/open-work".to_owned(),
                category: CheckCategory::Governance,
                severity: CheckStatus::Warn,
                locator: Some(item.locator.clone()),
                line: None,
                cause: "open-correction".to_owned(),
                message: format!(
                    "open correction '{}' (recurs={}){detail}",
                    item.locator.path, item.recurs_count
                ),
                fix_safety: FixSafety::Manual,
                suggestions: vec![
                    "review correction and transition to correction.reviewed or correction.forged"
                        .to_owned(),
                ],
                fix_command: None,
            });
        }
    }

    // 3. Open `finding.open` notes sorted deterministically by Locator.
    let mut sorted_findings: Vec<&GovernanceNoteItem> = open_findings.iter().collect();
    sorted_findings.sort_by(|a, b| a.locator.cmp(&b.locator));
    for item in sorted_findings {
        warn_count += 1;
        if findings.len() < cap {
            let detail = item
                .summary
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(|s| format!(": {s}"))
                .unwrap_or_default();
            findings.push(DoctorFinding {
                check_id: "governance/open-work".to_owned(),
                category: CheckCategory::Governance,
                severity: CheckStatus::Warn,
                locator: Some(item.locator.clone()),
                line: None,
                cause: "open-finding".to_owned(),
                message: format!("open finding '{}'{detail}", item.locator.path),
                fix_safety: FixSafety::Manual,
                suggestions: vec![
                    "repair defect and transition finding.open to finding.resolved, accepted, or dismissed"
                        .to_owned(),
                ],
                fix_command: None,
            });
        }
    }

    let issue_count = error_count + warn_count;
    let status = if error_count > 0 {
        CheckStatus::Error
    } else if warn_count > 0 {
        CheckStatus::Warn
    } else {
        CheckStatus::Pass
    };
    let summary = if issue_count == 0 {
        "Zero open governance findings, corrections, or blocked/unreconciled tasks".to_owned()
    } else {
        format!(
            "{} open finding(s), {} open correction(s) (recurs={}), {} blocked task(s), {} unreconciled task(s)",
            open_findings.len(),
            open_corrections.len(),
            total_recurs,
            blocked_task_count,
            unreconciled_task_count,
        )
    };

    DoctorCheck {
        id: "governance/open-work".to_owned(),
        category: CheckCategory::Governance,
        depends_on: vec!["config/manifests-and-ignore".to_owned()],
        status,
        summary,
        fix_safety: FixSafety::Manual,
        issue_count,
        safe_fix_count: 0,
        unsafe_fix_count: 0,
        manual_issue_count: issue_count,
        skip_reason: None,
        findings,
    }
}

/// One parsed stanza from `git worktree list --porcelain` (pure-domain, 0 I/O).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WorktreeEntry {
    pub path: String,
    pub branch: Option<String>,
    pub is_bare: bool,
    pub is_detached: bool,
    pub locked_reason: Option<String>,
    pub prunable_reason: Option<String>,
    pub path_exists: bool,
    pub is_main: bool,
}

fn parse_worktree_tokens<'a>(tokens: impl Iterator<Item = &'a str>) -> Vec<WorktreeEntry> {
    let mut entries: Vec<WorktreeEntry> = Vec::new();
    let mut current: Option<WorktreeEntry> = None;

    for token in tokens {
        if token.is_empty() {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            continue;
        }
        if let Some(path) = token.strip_prefix("worktree ") {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            current = Some(WorktreeEntry {
                path: path.to_owned(),
                branch: None,
                is_bare: false,
                is_detached: false,
                locked_reason: None,
                prunable_reason: None,
                path_exists: true,
                is_main: entries.is_empty(),
            });
            continue;
        }
        let Some(entry) = current.as_mut() else {
            continue;
        };
        if let Some(branch) = token.strip_prefix("branch ") {
            entry.branch = Some(branch.to_owned());
        } else if token == "bare" {
            entry.is_bare = true;
        } else if token == "detached" {
            entry.is_detached = true;
        } else if token == "locked" {
            entry.locked_reason = Some(String::new());
        } else if let Some(reason) = token.strip_prefix("locked ") {
            entry.locked_reason = Some(reason.to_owned());
        } else if token == "prunable" {
            entry.prunable_reason = Some(String::new());
        } else if let Some(reason) = token.strip_prefix("prunable ") {
            entry.prunable_reason = Some(reason.to_owned());
        }
    }
    if let Some(entry) = current.take() {
        entries.push(entry);
    }
    entries
}

/// Parse the newline-delimited stdout of `git worktree list --porcelain` into [`WorktreeEntry`] records.
///
/// The first stanza is marked `is_main = true`. `path_exists` defaults to `true` and should be
/// populated by the host adapter via read-only `symlink_metadata`.
#[must_use]
pub fn parse_git_worktree_porcelain(stdout: &str) -> Vec<WorktreeEntry> {
    parse_worktree_tokens(stdout.lines().map(|l| l.trim_end_matches('\r')))
}

/// Parse the NUL-delimited stdout of `git worktree list --porcelain -z` into [`WorktreeEntry`]
/// records, preserving paths containing spaces or literal newlines.
#[must_use]
pub fn parse_git_worktree_porcelain_z(stdout: &str) -> Vec<WorktreeEntry> {
    parse_worktree_tokens(stdout.split('\0'))
}

fn is_temp_linked_worktree_path(path: &str) -> bool {
    let trimmed = path.trim_end_matches('/');
    trimmed == "/tmp"
        || trimmed.starts_with("/tmp/")
        || trimmed == "/var/tmp"
        || trimmed.starts_with("/var/tmp/")
        || trimmed == "/private/tmp"
        || trimmed.starts_with("/private/tmp/")
        || trimmed == "/private/var/tmp"
        || trimmed.starts_with("/private/var/tmp/")
}

fn shell_quote_path(path: &str) -> String {
    if !path.is_empty()
        && path.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'-' | b'_' | b':' | b'@')
        })
    {
        path.to_owned()
    } else {
        format!("'{}'", path.replace('\'', "'\\''"))
    }
}

/// Evaluate parsed Git worktrees for stale, prunable, missing, or leftover `/tmp` linked worktrees
/// (`env/stale-worktrees`, pure-domain, 0 I/O, Miri-clean).
///
/// The main worktree (first stanza or matching `workspace_root`) is never flagged, even when a
/// test repository itself lives inside `/tmp/*`.
#[must_use]
pub fn evaluate_stale_worktrees_check(
    entries: &[WorktreeEntry],
    workspace_root: &str,
    limit: usize,
) -> DoctorCheck {
    let cap = limit.max(1);
    let norm_root = workspace_root.trim_end_matches('/');

    let mut linked: Vec<&WorktreeEntry> = entries
        .iter()
        .filter(|entry| !entry.is_main && entry.path.trim_end_matches('/') != norm_root)
        .collect();
    linked.sort_by(|a, b| a.path.cmp(&b.path));

    let mut findings: Vec<DoctorFinding> = Vec::new();
    let mut issue_count = 0usize;

    for entry in &linked {
        let quoted_path = shell_quote_path(&entry.path);
        if entry.prunable_reason.is_some() || !entry.path_exists {
            issue_count += 1;
            if findings.len() < cap {
                let cause = if entry.prunable_reason.is_some() {
                    "prunable-worktree"
                } else {
                    "missing-worktree-path"
                };
                let detail = match entry.prunable_reason.as_deref() {
                    Some(reason) if !reason.trim().is_empty() => format!(" ({})", reason.trim()),
                    _ if !entry.path_exists => " (directory does not exist on disk)".to_owned(),
                    _ => String::new(),
                };
                let mut suggestions = vec!["git worktree prune".to_owned()];
                let fix_command = if entry.path_exists {
                    suggestions.push(format!("git worktree remove --force {quoted_path}"));
                    Some(format!(
                        "git worktree remove --force {quoted_path} && git worktree prune"
                    ))
                } else {
                    Some("git worktree prune".to_owned())
                };
                findings.push(DoctorFinding {
                    check_id: "env/stale-worktrees".to_owned(),
                    category: CheckCategory::Env,
                    severity: CheckStatus::Warn,
                    locator: None,
                    line: None,
                    cause: cause.to_owned(),
                    message: format!("linked Git worktree '{}' is stale{detail}", entry.path),
                    fix_safety: FixSafety::Manual,
                    suggestions,
                    fix_command,
                });
            }
        } else if is_temp_linked_worktree_path(&entry.path) {
            issue_count += 1;
            if findings.len() < cap {
                let branch_suffix = entry
                    .branch
                    .as_deref()
                    .map(|b| format!(" [branch {b}]"))
                    .unwrap_or_default();
                findings.push(DoctorFinding {
                    check_id: "env/stale-worktrees".to_owned(),
                    category: CheckCategory::Env,
                    severity: CheckStatus::Warn,
                    locator: None,
                    line: None,
                    cause: "temp-linked-worktree".to_owned(),
                    message: format!(
                        "linked Git worktree '{}' resides under a temporary directory{branch_suffix}",
                        entry.path
                    ),
                    fix_safety: FixSafety::Manual,
                    suggestions: vec![
                        format!("git worktree remove {quoted_path}"),
                        "git worktree prune".to_owned(),
                    ],
                    fix_command: Some(format!("git worktree remove {quoted_path}")),
                });
            }
        }
    }

    let status = if issue_count == 0 {
        CheckStatus::Pass
    } else {
        CheckStatus::Warn
    };
    let summary = if issue_count == 0 {
        if linked.is_empty() {
            "No stale or temporary Git worktrees detected".to_owned()
        } else {
            format!(
                "No stale or temporary Git worktrees ({} linked worktree(s) clean)",
                linked.len()
            )
        }
    } else {
        format!("{issue_count} stale or temporary linked Git worktree(s) detected")
    };

    DoctorCheck {
        id: "env/stale-worktrees".to_owned(),
        category: CheckCategory::Env,
        depends_on: Vec::new(),
        status,
        summary,
        fix_safety: FixSafety::Manual,
        issue_count,
        safe_fix_count: 0,
        unsafe_fix_count: 0,
        manual_issue_count: issue_count,
        skip_reason: None,
        findings,
    }
}

/// Evaluate DAG `cascade-skip` rules across `checks` and produce a complete [`DoctorReport`].
///
/// If any dependency listed in `check.depends_on` is present in `checks` and has status
/// [`CheckStatus::Error`] or [`CheckStatus::Skip`], the dependent check transitions to
/// [`CheckStatus::Skip`] with an explicit `skip_reason`.
#[must_use]
pub fn evaluate_doctor_dag(
    mut checks: Vec<DoctorCheck>,
    strict: bool,
    scope_repo: Option<String>,
    mut broken_link_breakdown: BTreeMap<String, usize>,
    mut placeholder_directories: Vec<String>,
    mut high_demand_stubs: Vec<(String, usize)>,
) -> DoctorReport {
    // Fixed-point cascade-skip over declared DAG edges (order-independent).
    for _ in 0..checks.len().max(1) {
        let status_by_id: HashMap<String, CheckStatus> =
            checks.iter().map(|c| (c.id.clone(), c.status)).collect();
        let mut changed = false;
        for check in &mut checks {
            if check.status == CheckStatus::Skip {
                continue;
            }
            if let Some(failed_dep) = check.depends_on.iter().find(|dep| {
                matches!(
                    status_by_id.get(dep.as_str()),
                    Some(CheckStatus::Error | CheckStatus::Skip)
                )
            }) {
                let dep_name = failed_dep.clone();
                check.status = CheckStatus::Skip;
                check.skip_reason = Some(format!("skipped because dependency '{dep_name}' failed"));
                check.summary = format!("Skipped (dependency '{dep_name}' failed)");
                check.issue_count = 0;
                check.safe_fix_count = 0;
                check.unsafe_fix_count = 0;
                check.manual_issue_count = 0;
                check.fix_safety = FixSafety::Manual;
                check.findings.clear();
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    // NB2: clear top-level broken-link summaries whenever `links/broken` was skipped or excluded.
    let links_broken_active = checks
        .iter()
        .any(|c| c.id == "links/broken" && c.status != CheckStatus::Skip);
    if !links_broken_active {
        broken_link_breakdown.clear();
        placeholder_directories.clear();
        high_demand_stubs.clear();
    }

    let mut passed = 0usize;
    let mut warned = 0usize;
    let mut errored = 0usize;
    let mut skipped = 0usize;
    let mut safe_fixes_available = 0usize;
    let mut unsafe_fixes_available = 0usize;
    let mut manual_issues = 0usize;

    for check in &checks {
        match check.status {
            CheckStatus::Pass => passed += 1,
            CheckStatus::Warn => warned += 1,
            CheckStatus::Error => errored += 1,
            CheckStatus::Skip => skipped += 1,
        }
        if check.status != CheckStatus::Skip {
            let explicit_total =
                check.safe_fix_count + check.unsafe_fix_count + check.manual_issue_count;
            if explicit_total > 0 {
                safe_fixes_available += check.safe_fix_count;
                unsafe_fixes_available += check.unsafe_fix_count;
                manual_issues += check.manual_issue_count;
            } else {
                for f in &check.findings {
                    match f.fix_safety {
                        FixSafety::Safe => safe_fixes_available += 1,
                        FixSafety::Unsafe => unsafe_fixes_available += 1,
                        FixSafety::Manual => manual_issues += 1,
                    }
                }
            }
        }
    }

    let exit_code = if errored > 0 || (strict && warned > 0) {
        1
    } else {
        0
    };
    let healthy = exit_code == 0;

    DoctorReport {
        schema_version: DOCTOR_SCHEMA_VERSION.to_owned(),
        scope_repo,
        strict,
        healthy,
        summary: DoctorSummary {
            total_checks: checks.len(),
            passed,
            warned,
            errored,
            skipped,
            safe_fixes_available,
            unsafe_fixes_available,
            manual_issues,
            exit_code,
        },
        checks,
        broken_link_breakdown,
        placeholder_directories,
        high_demand_stubs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loc(path: &str) -> Locator {
        Locator::new("vault", path).expect("valid locator")
    }

    #[test]
    fn classifier_separates_all_root_causes_deterministically() {
        let targets = vec![
            LiveTargetInfo::new(
                loc("notes/agentic-architecture.md"),
                true,
                Some("moc".to_owned()),
                &[],
                42,
            ),
            LiveTargetInfo::new(
                loc("notes/Rust-Guide.md"),
                true,
                Some("note".to_owned()),
                &["rust-handbook".to_owned()],
                5,
            ),
            LiveTargetInfo::new(
                loc("notes/new-name.md"),
                true,
                Some("note".to_owned()),
                &[],
                3,
            ),
        ];
        let by_loc: HashMap<&Locator, usize> = targets
            .iter()
            .enumerate()
            .map(|(i, t)| (&t.locator, i))
            .collect();
        let mut renames: BTreeMap<(String, String), Vec<Locator>> = BTreeMap::new();
        renames.insert(
            ("vault".to_owned(), "old-name".to_owned()),
            vec![loc("notes/new-name.md")],
        );

        // 1. Template placeholder inside .claude/skills/
        let f1 = classify_broken_link(
            &loc(".claude/skills/connect/SKILL.md"),
            10,
            0,
            5,
            "[[A]]",
            "A",
            None,
            None,
            None,
            "vault",
            &targets,
            &by_loc,
            &renames,
            1,
        );
        assert_eq!(f1.cause, BrokenLinkCause::TemplatePlaceholder);
        assert_eq!(f1.fix_safety, FixSafety::Manual);

        // 2. Git rename -> Safe Tier 1 (preserves contributing :field)
        let f2 = classify_broken_link(
            &loc("inbox/doc.md"),
            5,
            0,
            20,
            "[[old-name:grounds]]",
            "old-name",
            Some("grounds"),
            None,
            None,
            "vault",
            &targets,
            &by_loc,
            &renames,
            1,
        );
        assert_eq!(f2.cause, BrokenLinkCause::GitRenamed);
        assert_eq!(f2.fix_safety, FixSafety::Safe);
        assert_eq!(f2.field.as_deref(), Some("grounds"));
        assert_eq!(f2.suggestions[0].target, "new-name");

        // 3. Case/folder drift -> Safe Tier 1
        let f3 = classify_broken_link(
            &loc("inbox/doc.md"),
            6,
            0,
            14,
            "[[rust-guide]]",
            "rust-guide",
            None,
            None,
            None,
            "vault",
            &targets,
            &by_loc,
            &renames,
            1,
        );
        assert_eq!(f3.cause, BrokenLinkCause::CaseOrFolderDrift);
        assert_eq!(f3.fix_safety, FixSafety::Safe);
        assert_eq!(f3.suggestions[0].target, "Rust-Guide");

        // 4. Exact frontmatter alias -> confident Unsafe Tier 2; looser MOC match -> Manual suggestion
        let f4_alias = classify_broken_link(
            &loc("inbox/doc.md"),
            7,
            0,
            17,
            "[[rust-handbook]]",
            "rust-handbook",
            None,
            None,
            None,
            "vault",
            &targets,
            &by_loc,
            &renames,
            1,
        );
        assert_eq!(f4_alias.cause, BrokenLinkCause::FuzzyAliasOrMoc);
        assert_eq!(f4_alias.fix_safety, FixSafety::Unsafe);
        assert_eq!(f4_alias.suggestions[0].target, "Rust-Guide");

        let f4_moc = classify_broken_link(
            &loc("inbox/doc.md"),
            7,
            0,
            10,
            "[[agents]]",
            "agents",
            None,
            None,
            None,
            "vault",
            &targets,
            &by_loc,
            &renames,
            1,
        );
        assert_eq!(f4_moc.cause, BrokenLinkCause::FuzzyAliasOrMoc);
        assert_eq!(f4_moc.fix_safety, FixSafety::Manual);
        assert_eq!(f4_moc.suggestions[0].target, "agentic-architecture");

        // 5. Missing concept with high inbound count -> Manual high-demand stub candidate
        let f5 = classify_broken_link(
            &loc("inbox/doc.md"),
            8,
            0,
            23,
            "[[pattern-two-ledgers]]",
            "pattern-two-ledgers",
            None,
            None,
            None,
            "vault",
            &targets,
            &by_loc,
            &renames,
            6,
        );
        assert_eq!(f5.cause, BrokenLinkCause::MissingConcept);
        assert_eq!(f5.fix_safety, FixSafety::Manual);
        assert!(f5.high_demand_stub_candidate);
    }

    #[test]
    fn anchor_drift_probe_detects_missing_headings_and_blocks_with_suggestions() {
        let anchors = vec![
            Anchor::Heading {
                level: 2,
                text: "Architecture Overview".to_owned(),
                slug: "architecture-overview".to_owned(),
                byte_start: 0,
                byte_end: 24,
                line: 1,
            },
            Anchor::Block {
                id: "claim-1".to_owned(),
                byte_start: 30,
                byte_end: 40,
                line: 3,
            },
        ];
        assert_eq!(check_anchor_drift(&anchors, "architecture-overview"), None);
        assert_eq!(check_anchor_drift(&anchors, "^claim-1"), None);

        let missing_h = check_anchor_drift(&anchors, "architecture-overviews").expect("drift");
        assert_eq!(missing_h, vec!["architecture-overview".to_owned()]);

        let missing_b = check_anchor_drift(&anchors, "^claim-2").expect("drift");
        assert_eq!(missing_b, vec!["^claim-1".to_owned()]);
    }

    #[test]
    fn dag_evaluator_cascades_skips_and_honors_strict_exit_codes() {
        let checks = vec![
            DoctorCheck {
                id: "links/broken".to_owned(),
                category: CheckCategory::Links,
                depends_on: vec!["config/manifests-and-ignore".to_owned()],
                status: CheckStatus::Pass,
                summary: "ok".to_owned(),
                fix_safety: FixSafety::Manual,
                issue_count: 0,
                safe_fix_count: 0,
                unsafe_fix_count: 0,
                manual_issue_count: 0,
                skip_reason: None,
                findings: Vec::new(),
            },
            DoctorCheck {
                id: "config/manifests-and-ignore".to_owned(),
                category: CheckCategory::Config,
                depends_on: Vec::new(),
                status: CheckStatus::Error,
                summary: "bad manifest".to_owned(),
                fix_safety: FixSafety::Manual,
                issue_count: 1,
                safe_fix_count: 0,
                unsafe_fix_count: 0,
                manual_issue_count: 1,
                skip_reason: None,
                findings: vec![DoctorFinding {
                    check_id: "config/manifests-and-ignore".to_owned(),
                    category: CheckCategory::Config,
                    severity: CheckStatus::Error,
                    locator: None,
                    line: None,
                    cause: "invalid-workspace-manifest".to_owned(),
                    message: "broken yaml".to_owned(),
                    fix_safety: FixSafety::Manual,
                    suggestions: Vec::new(),
                    fix_command: None,
                }],
            },
            DoctorCheck {
                id: "graph/connectivity-and-fragility".to_owned(),
                category: CheckCategory::Graph,
                depends_on: vec!["links/broken".to_owned()],
                status: CheckStatus::Warn,
                summary: "warn".to_owned(),
                fix_safety: FixSafety::Manual,
                issue_count: 1,
                safe_fix_count: 0,
                unsafe_fix_count: 0,
                manual_issue_count: 1,
                skip_reason: None,
                findings: Vec::new(),
            },
        ];
        let report =
            evaluate_doctor_dag(checks, false, None, BTreeMap::new(), Vec::new(), Vec::new());
        assert_eq!(report.summary.errored, 1);
        assert_eq!(report.summary.skipped, 2);
        assert_eq!(report.summary.exit_code, 1);
        assert!(!report.healthy);
        assert_eq!(report.checks[0].status, CheckStatus::Skip);
        assert_eq!(report.checks[2].status, CheckStatus::Skip);

        // Strict mode promotes warnings to exit code 1.
        let warn_only = vec![DoctorCheck {
            id: "content/descriptions-and-claims".to_owned(),
            category: CheckCategory::Content,
            depends_on: Vec::new(),
            status: CheckStatus::Warn,
            summary: "1 missing description".to_owned(),
            fix_safety: FixSafety::Manual,
            issue_count: 1,
            safe_fix_count: 0,
            unsafe_fix_count: 0,
            manual_issue_count: 1,
            skip_reason: None,
            findings: Vec::new(),
        }];
        let non_strict = evaluate_doctor_dag(
            warn_only.clone(),
            false,
            None,
            BTreeMap::new(),
            Vec::new(),
            Vec::new(),
        );
        assert_eq!(non_strict.summary.exit_code, 0);
        let strict_rep = evaluate_doctor_dag(
            warn_only,
            true,
            None,
            BTreeMap::new(),
            Vec::new(),
            Vec::new(),
        );
        assert_eq!(strict_rep.summary.exit_code, 1);
    }

    #[test]
    fn governance_check_reports_pass_warn_error_with_recurrence_counts() {
        // 1. Clean input -> PASS
        let clean = evaluate_governance_check(&[], &[], &[], 50);
        assert_eq!(clean.id, "governance/open-work");
        assert_eq!(clean.category, CheckCategory::Governance);
        assert_eq!(clean.status, CheckStatus::Pass);
        assert_eq!(clean.issue_count, 0);

        // Ordinary non-blocked task with 0 pending ops still PASSes.
        let open_ok = evaluate_governance_check(
            &[],
            &[],
            &[GovernanceTaskItem {
                task_id: "t-open".to_owned(),
                title: "In progress".to_owned(),
                status: "open".to_owned(),
                unchecked_steps: 2,
                unresolved_pending_ops: 0,
            }],
            50,
        );
        assert_eq!(open_ok.status, CheckStatus::Pass);

        // 2. Open findings + corrections (with recurs count) + blocked task -> WARN
        let finding = GovernanceNoteItem {
            locator: loc("gov/f1.md"),
            kind: "finding.open".to_owned(),
            summary: Some("Broken doctrine link".to_owned()),
            recurs_count: 0,
        };
        let correction = GovernanceNoteItem {
            locator: loc("gov/c1.md"),
            kind: "correction.open".to_owned(),
            summary: Some("Re-read after fmt".to_owned()),
            recurs_count: 3,
        };
        let blocked = GovernanceTaskItem {
            task_id: "t-blocked".to_owned(),
            title: "Blocked task".to_owned(),
            status: "blocked".to_owned(),
            unchecked_steps: 2,
            unresolved_pending_ops: 0,
        };
        let warn = evaluate_governance_check(
            std::slice::from_ref(&finding),
            std::slice::from_ref(&correction),
            &[blocked],
            50,
        );
        assert_eq!(warn.status, CheckStatus::Warn);
        assert_eq!(warn.issue_count, 3);
        assert!(warn.summary.contains("recurs=3"));
        assert!(warn.findings.iter().any(|f| f.cause == "open-finding"));
        assert!(
            warn.findings
                .iter()
                .any(|f| f.cause == "open-correction" && f.message.contains("recurs=3"))
        );
        assert!(warn.findings.iter().any(|f| f.cause == "blocked-task"));

        // 3. Unresolved pending_operations -> ERROR
        let pending_task = GovernanceTaskItem {
            task_id: "t-pending".to_owned(),
            title: "Crash mid-mutation".to_owned(),
            status: "open".to_owned(),
            unchecked_steps: 1,
            unresolved_pending_ops: 2,
        };
        let err = evaluate_governance_check(&[finding], &[correction], &[pending_task], 50);
        assert_eq!(err.status, CheckStatus::Error);
        assert_eq!(err.findings[0].severity, CheckStatus::Error);
        assert_eq!(err.findings[0].cause, "unreconciled-task-operations");
    }

    #[test]
    fn stale_worktrees_porcelain_parser_and_evaluator_enforce_main_exempt_and_limit() {
        let porcelain = "\
worktree /tmp/my-test-vault
HEAD 1111111111111111111111111111111111111111
branch refs/heads/main

worktree /srv/worktrees/feature with spaces
HEAD 2222222222222222222222222222222222222222
branch refs/heads/feat-clean

worktree /tmp/leftover-wt-b
HEAD 3333333333333333333333333333333333333333
detached

worktree /var/tmp/leftover-wt-a
HEAD 4444444444444444444444444444444444444444
locked working on release

worktree /srv/worktrees/gone
HEAD 5555555555555555555555555555555555555555
branch refs/heads/old
prunable gitdir file points to non-existent location";

        let mut parsed = parse_git_worktree_porcelain(porcelain);
        assert_eq!(parsed.len(), 5);
        assert!(parsed[0].is_main);
        assert_eq!(parsed[0].path, "/tmp/my-test-vault");
        assert!(!parsed[1].is_main);
        assert_eq!(parsed[1].path, "/srv/worktrees/feature with spaces");
        assert!(parsed[2].is_detached);
        assert_eq!(
            parsed[3].locked_reason.as_deref(),
            Some("working on release")
        );
        assert_eq!(
            parsed[4].prunable_reason.as_deref(),
            Some("gitdir file points to non-existent location")
        );

        // 1. Clean main in /tmp/* + clean non-/tmp linked -> PASS (no false positive on main in /tmp).
        let clean = evaluate_stale_worktrees_check(&parsed[..2], "/tmp/my-test-vault", 50);
        assert_eq!(clean.id, "env/stale-worktrees");
        assert_eq!(clean.category, CheckCategory::Env);
        assert_eq!(clean.status, CheckStatus::Pass);
        assert_eq!(clean.issue_count, 0);
        assert!(clean.findings.is_empty());

        // 2. Missing path without prunable flag -> WARN with `missing-worktree-path`.
        let mut missing_only = vec![parsed[0].clone(), parsed[1].clone()];
        missing_only[1].path_exists = false;
        let missing_res = evaluate_stale_worktrees_check(&missing_only, "/tmp/my-test-vault", 50);
        assert_eq!(missing_res.status, CheckStatus::Warn);
        assert_eq!(missing_res.issue_count, 1);
        assert_eq!(missing_res.findings[0].cause, "missing-worktree-path");

        // 3. Prunable + /tmp/* + /var/tmp/* linked worktrees -> WARN with deterministic sort and exact issue_count under limit=2.
        parsed[4].path_exists = false;
        let capped = evaluate_stale_worktrees_check(&parsed, "/tmp/my-test-vault", 2);
        assert_eq!(capped.status, CheckStatus::Warn);
        assert_eq!(capped.issue_count, 3);
        assert_eq!(capped.manual_issue_count, 3);
        assert_eq!(capped.findings.len(), 2);
        // Sorted by path: `/srv/worktrees/gone` < `/tmp/leftover-wt-b` < `/var/tmp/leftover-wt-a`
        assert_eq!(capped.findings[0].cause, "prunable-worktree");
        assert_eq!(capped.findings[1].cause, "temp-linked-worktree");
        assert!(capped.findings[1].message.contains("/tmp/leftover-wt-b"));

        let uncapped = evaluate_stale_worktrees_check(&parsed, "/tmp/my-test-vault", 50);
        assert_eq!(uncapped.findings.len(), 3);
        assert_eq!(uncapped.findings[2].cause, "temp-linked-worktree");
        assert!(
            uncapped.findings[2]
                .message
                .contains("/var/tmp/leftover-wt-a")
        );

        // NB2: NUL-delimited `--porcelain -z` handles newlines & spaces, `/private/tmp/*` &
        // `/private/var/tmp/*` are detected, and paths with spaces are shell-quoted in fix_command.
        let porcelain_z = concat!(
            "worktree /srv/main\0HEAD 1111\0branch refs/heads/main\0\0",
            "worktree /private/tmp/wt with spaces\0HEAD 2222\0detached\0\0",
            "worktree /private/var/tmp/wt\nnewline\0HEAD 3333\0detached\0\0"
        );
        let parsed_z = parse_git_worktree_porcelain_z(porcelain_z);
        assert_eq!(parsed_z.len(), 3);
        assert_eq!(parsed_z[1].path, "/private/tmp/wt with spaces");
        assert_eq!(parsed_z[2].path, "/private/var/tmp/wt\nnewline");
        let z_check = evaluate_stale_worktrees_check(&parsed_z, "/srv/main", 50);
        assert_eq!(z_check.status, CheckStatus::Warn);
        assert_eq!(z_check.issue_count, 2);
        assert_eq!(
            z_check.findings[0].fix_command.as_deref(),
            Some("git worktree remove '/private/tmp/wt with spaces'")
        );
        assert_eq!(z_check.findings[1].cause, "temp-linked-worktree");
    }
}
