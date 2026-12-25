//! Pure-domain structural `delta_merge` with anti-collapse guards (`ADR-0015` / `spec/04` C3).
//!
//! Applies [`SleepDeltaOp`] mutations structurally without regenerating untouched prose,
//! preserving `Related` bullets, `^block-id` anchors, untouched YAML frontmatter keys,
//! and CRLF/LF line endings verbatim; enforces DLP, CAS, `MEMORY.md` caps, and anti-collapse
//! shrink/link guards. Strictly `0` I/O, `#![forbid(unsafe_code)]`, and Miri-clean.

use std::collections::{BTreeMap, BTreeSet};

use tb_contracts::{Locator, RevisionDigest};
use tb_syntax::{FrontmatterValue, parse_document};
use thiserror::Error;

use crate::dlp::{ClassifiedNote, DlpEngine};
use crate::sleep_delta::{SleepDeltaOp, SleepDeltaOpKind};
use crate::sleep_policy::{
    DEFAULT_MAX_INDEX_BYTES, DEFAULT_MAX_INDEX_LINES, DEFAULT_MAX_REMOVED_LINKS,
    DEFAULT_MAX_SHRINK_RATIO, SleepPolicy, validate_memory_index_caps,
};

/// Maximum permitted note size in bytes (`8 MiB`, aligned with `tb-fs-git` / `tb-syntax`).
pub const MAX_SLEEP_NOTE_BYTES: usize = 8 * 1024 * 1024;

/// Configuration for [`delta_merge`] anti-collapse and index cap enforcement.
#[derive(Clone, Debug, PartialEq)]
pub struct DeltaMergeOptions {
    pub max_shrink_ratio: f64,
    pub max_removed_links: usize,
    pub allow_large_shrink: bool,
    pub max_index_lines: usize,
    pub max_index_bytes: usize,
}

impl Default for DeltaMergeOptions {
    fn default() -> Self {
        Self {
            max_shrink_ratio: DEFAULT_MAX_SHRINK_RATIO,
            max_removed_links: DEFAULT_MAX_REMOVED_LINKS,
            allow_large_shrink: false,
            max_index_lines: DEFAULT_MAX_INDEX_LINES,
            max_index_bytes: DEFAULT_MAX_INDEX_BYTES,
        }
    }
}

impl DeltaMergeOptions {
    #[must_use]
    pub const fn from_policy(policy: &SleepPolicy, allow_large_shrink: bool) -> Self {
        Self {
            max_shrink_ratio: policy.max_shrink_ratio,
            max_removed_links: policy.max_removed_links,
            allow_large_shrink,
            max_index_lines: policy.max_index_lines,
            max_index_bytes: policy.max_index_bytes,
        }
    }
}

/// Output of a successful [`delta_merge`].
#[derive(Clone, Debug, PartialEq)]
pub struct DeltaMergeResult {
    pub merged_content: String,
    pub replacement_content: Option<String>,
    pub shrink_ratio: f64,
    pub removed_links: usize,
}

/// Fail-closed error returned by [`delta_merge`].
#[derive(Clone, Debug, PartialEq, Error)]
pub enum DeltaMergeError {
    #[error("invalid locator '{0}': {1}")]
    InvalidLocator(String, String),
    #[error("merged note '{0}' exceeds MAX_SLEEP_NOTE_BYTES ({MAX_SLEEP_NOTE_BYTES})")]
    NoteTooLarge(String),
    #[error("expected_sha256 is required for non-create delta op '{0}'")]
    MissingExpectedSha(String),
    #[error("expected_sha256 must be absent for CreateNote op '{0}'")]
    UnexpectedExpectedSha(String),
    #[error("CAS mismatch on '{path}': expected {expected}, actual {actual}")]
    ExpectedShaMismatch {
        path: String,
        expected: String,
        actual: String,
    },
    #[error("target note '{0}' must exist for edit op")]
    TargetMissing(String),
    #[error("target note '{0}' already exists for CreateNote")]
    TargetAlreadyExists(String),
    #[error("invalid or unsafe YAML frontmatter in '{0}': {1}")]
    InvalidFrontmatter(String, String),
    #[error("playbook/note item '[{0}]' not found")]
    ItemNotFound(String),
    #[error("playbook/note item '[{0}]' already exists")]
    DuplicateItem(String),
    #[error("anti-collapse shrink limit exceeded ({shrink_ratio:.2} > {max_shrink_ratio:.2})")]
    ShrinkLimitExceeded {
        shrink_ratio: f64,
        max_shrink_ratio: f64,
    },
    #[error("anti-collapse removed-links limit exceeded ({removed} > {max_removed_links})")]
    RemovedLinksLimitExceeded {
        removed: usize,
        max_removed_links: usize,
    },
    #[error("MEMORY.md cap exceeded: {0}")]
    IndexCapExceeded(String),
    #[error("DLP Tier-1 hard-blocked content for '{0}'")]
    DlpHardBlocked(String),
    #[error("invalid delta op: {0}")]
    InvalidOp(String),
}

#[derive(Clone, Copy)]
struct DocText<'a>(&'a str);

impl<'a> DocText<'a> {
    fn as_str(self) -> &'a str {
        self.0
    }

    fn detect_nl(self) -> &'static str {
        if self.0.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        }
    }

    fn count_non_empty_lines(self) -> usize {
        self.0.lines().filter(|l| !l.trim().is_empty()).count()
    }

    fn extract_wikilink_targets(self) -> BTreeSet<String> {
        let Ok(doc) = parse_document(self.0.as_bytes()) else {
            return BTreeSet::new();
        };
        doc.wikilinks
            .into_iter()
            .map(|w| w.target.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect()
    }

    fn parse_valid(self, loc: &Locator) -> Result<tb_syntax::ParsedDocument, DeltaMergeError> {
        if self.0.len() > MAX_SLEEP_NOTE_BYTES {
            return Err(DeltaMergeError::NoteTooLarge(loc.path.clone()));
        }
        let doc = parse_document(self.0.as_bytes())
            .map_err(|e| DeltaMergeError::InvalidFrontmatter(loc.path.clone(), e.to_string()))?;
        if let Some(ref err) = doc.frontmatter_error {
            return Err(DeltaMergeError::InvalidFrontmatter(
                loc.path.clone(),
                err.clone(),
            ));
        }
        Ok(doc)
    }

    fn frontmatter_str(self, key: FmKey) -> Option<String> {
        let doc = parse_document(self.0.as_bytes()).ok()?;
        match doc.frontmatter?.get(key.as_str())? {
            FrontmatterValue::String(s) => Some(s.trim().to_ascii_lowercase()),
            _ => None,
        }
    }

    fn has_tagged_item(self, item_id: &str) -> bool {
        let tag = format!("[{item_id}]");
        let lines: Vec<&str> = self.0.split_inclusive('\n').collect();
        let flags = structural_body_flags(&lines);
        lines
            .iter()
            .enumerate()
            .any(|(i, l)| flags[i] && matches_tagged_bullet(l, &tag).is_some())
    }

    fn check_dlp(self, dlp: &DlpEngine, loc: &Locator) -> Result<(), DeltaMergeError> {
        if matches!(
            dlp.classify(&loc.path, self.0),
            ClassifiedNote::HardBlocked { .. }
        ) {
            return Err(DeltaMergeError::DlpHardBlocked(loc.path.clone()));
        }
        Ok(())
    }

    fn check_memory_index_cap(
        self,
        loc: &Locator,
        opts: &DeltaMergeOptions,
    ) -> Result<(), DeltaMergeError> {
        if !loc.path.eq_ignore_ascii_case("MEMORY.md") {
            return Ok(());
        }
        let cap_policy = SleepPolicy {
            max_index_lines: opts.max_index_lines,
            max_index_bytes: opts.max_index_bytes,
            ..SleepPolicy::default()
        };
        validate_memory_index_caps(&cap_policy, self.0).map_err(DeltaMergeError::IndexCapExceeded)
    }

    fn sha_matches_expected(self, expected: &str) -> Result<(), String> {
        let actual = RevisionDigest::of_bytes(self.0.as_bytes()).to_hex();
        let norm = expected.strip_prefix("sha256:").unwrap_or(expected).trim();
        let valid_hex = norm.len() == 64 && norm.bytes().all(|b| b.is_ascii_hexdigit());
        if valid_hex && actual.eq_ignore_ascii_case(norm) {
            Ok(())
        } else {
            Err(actual)
        }
    }

    fn upsert_frontmatter_scalars(
        self,
        updates: &[(&str, String)],
        loc: &Locator,
    ) -> Result<String, DeltaMergeError> {
        let orig_doc = self.parse_valid(loc)?;
        let orig_body = self.0.get(orig_doc.body_offset..).unwrap_or("");
        let nl = self.detect_nl();
        let lines: Vec<&str> = self.0.split_inclusive('\n').collect();
        let starts_with_fm = lines
            .first()
            .is_some_and(|l| l.trim_end_matches(['\r', '\n']) == "---");

        let out = if !starts_with_fm {
            let mut s = format!("---{nl}");
            for (k, v) in updates {
                s.push_str(&format!("{k}: {v}{nl}"));
            }
            s.push_str(&format!("---{nl}"));
            s.push_str(self.0);
            s
        } else {
            let bounds = locate_fm_bounds(&lines).ok_or_else(|| {
                DeltaMergeError::InvalidFrontmatter(
                    loc.path.clone(),
                    "unclosed, flow-root, or malformed YAML frontmatter".to_owned(),
                )
            })?;
            rewrite_existing_fm(&lines, bounds, nl, updates).ok_or_else(|| {
                DeltaMergeError::InvalidFrontmatter(
                    loc.path.clone(),
                    "cannot safely replace multiline or complex YAML scalar".to_owned(),
                )
            })?
        };

        let reparsed = DocText(&out).parse_valid(loc)?;
        let new_body = out.get(reparsed.body_offset..).unwrap_or("");
        let updated_keys: BTreeSet<&str> = updates.iter().map(|(k, _)| *k).collect();
        let fm_ok = reparsed
            .frontmatter
            .as_ref()
            .is_some_and(|fm| untouched_fm_equal(orig_doc.frontmatter.as_ref(), fm, &updated_keys));
        if new_body != orig_body || !fm_ok {
            return Err(DeltaMergeError::InvalidFrontmatter(
                loc.path.clone(),
                "frontmatter splice failed Rule #39 round-trip preservation check".to_owned(),
            ));
        }
        Ok(out)
    }
}

#[derive(Clone, Copy)]
enum FmKey {
    Freshness,
    Status,
}

impl FmKey {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Freshness => "freshness",
            Self::Status => "status",
        }
    }
}

struct MergeCtx<'a> {
    op: &'a SleepDeltaOp,
    existing: Option<DocText<'a>>,
    dlp: &'a DlpEngine,
}

#[derive(Clone, Copy)]
enum ScalarField {
    ObservedAt,
    ReplacementLocator,
    Label,
    Section,
    Target,
    EntryLine,
    Freshness,
    CodeRef,
    Detail,
    ItemId,
    Text,
    Reason,
}

impl ScalarField {
    const fn as_str(self) -> &'static str {
        match self {
            Self::ObservedAt => "observed_at",
            Self::ReplacementLocator => "replacement_locator",
            Self::Label => "label",
            Self::Section => "section",
            Self::Target => "target",
            Self::EntryLine => "entry_line",
            Self::Freshness => "freshness",
            Self::CodeRef => "code_ref",
            Self::Detail => "detail",
            Self::ItemId => "item_id",
            Self::Text => "text",
            Self::Reason => "reason",
        }
    }
}

fn validate_clean_scalar(field: ScalarField, raw: &str) -> Result<String, DeltaMergeError> {
    let label = field.as_str();
    if raw.bytes().any(|b| b.is_ascii_control()) {
        return Err(DeltaMergeError::InvalidOp(format!(
            "{label} must not contain ASCII control characters"
        )));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(DeltaMergeError::InvalidOp(format!(
            "{label} must not be empty"
        )));
    }
    Ok(trimmed.to_owned())
}

fn validate_iso_date(raw: &str) -> Result<String, DeltaMergeError> {
    let t = validate_clean_scalar(ScalarField::ObservedAt, raw)?;
    if tb_cognition::parse_iso_date_prefix(&t) != Some(t.as_str()) || t.len() != 10 {
        return Err(DeltaMergeError::InvalidOp(format!(
            "observed_at '{t}' must be calendar YYYY-MM-DD"
        )));
    }
    Ok(t)
}

fn check_op_metadata_dlp(op: &SleepDeltaOp, dlp: &DlpEngine) -> Result<(), DeltaMergeError> {
    DocText(&op.op_id).check_dlp(dlp, &op.target)?;
    DocText(&op.rationale).check_dlp(dlp, &op.target)?;
    for ev in &op.evidence {
        DocText(&ev.ref_id).check_dlp(dlp, &op.target)?;
    }
    Ok(())
}

fn strip_quotes(k: &str) -> &str {
    k.strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| k.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        .unwrap_or(k)
}

fn extract_top_level_key(line: &str) -> Option<(&str, &str)> {
    if line.starts_with([' ', '\t', '#']) {
        return None;
    }
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let (raw_key, rest) = trimmed.split_once(':')?;
    if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
        return None;
    }
    Some((strip_quotes(raw_key.trim()), rest.trim_start()))
}

fn is_unsafe_scalar(lines: &[&str], idx: usize, rest: &str) -> bool {
    if rest.starts_with(['|', '>', '[', '{']) {
        return true;
    }
    lines[idx + 1..]
        .iter()
        .map(|l| l.trim_end_matches(['\r', '\n']))
        .find(|l| !l.trim().is_empty())
        .is_some_and(|l| l.starts_with([' ', '\t']))
}

struct FmBounds {
    insert_before_idx: usize,
}

enum FmScanStep {
    Close(usize),
    Continue,
    DocEnd(usize),
    Content,
    Invalid,
}

fn classify_fm_line(line: &str, idx: usize, saw_content: bool, has_doc_end: bool) -> FmScanStep {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    if trimmed == "---" {
        return FmScanStep::Close(idx);
    }
    let t = trimmed.trim();
    if t.is_empty() || t.starts_with('#') {
        return FmScanStep::Continue;
    }
    if has_doc_end {
        return FmScanStep::Invalid;
    }
    if t == "..." {
        return FmScanStep::DocEnd(idx);
    }
    if !saw_content && t.starts_with(['{', '[']) {
        return FmScanStep::Invalid;
    }
    FmScanStep::Content
}

fn locate_fm_bounds(lines: &[&str]) -> Option<FmBounds> {
    let mut saw_content = false;
    let mut doc_end: Option<usize> = None;
    for (offset, line) in lines[1..].iter().enumerate() {
        let idx = 1 + offset;
        match classify_fm_line(line, idx, saw_content, doc_end.is_some()) {
            FmScanStep::Close(c) => {
                return Some(FmBounds {
                    insert_before_idx: doc_end.unwrap_or(c),
                });
            }
            FmScanStep::Continue => {}
            FmScanStep::DocEnd(d) => doc_end = Some(d),
            FmScanStep::Content => saw_content = true,
            FmScanStep::Invalid => return None,
        }
    }
    None
}

fn untouched_fm_equal(
    orig_fm: Option<&BTreeMap<String, FrontmatterValue>>,
    new_fm: &BTreeMap<String, FrontmatterValue>,
    updated_keys: &BTreeSet<&str>,
) -> bool {
    let no_extra = new_fm.iter().all(|(k, v)| {
        updated_keys.contains(k.as_str()) || orig_fm.and_then(|m| m.get(k)) == Some(v)
    });
    let no_dropped = orig_fm.is_none_or(|old| {
        old.iter()
            .all(|(k, v)| updated_keys.contains(k.as_str()) || new_fm.get(k) == Some(v))
    });
    no_extra && no_dropped
}

struct FmRewriteState<'a> {
    nl: &'a str,
    updates: &'a [(&'a str, String)],
    replaced: Vec<bool>,
    out: String,
}

impl FmRewriteState<'_> {
    fn push_fm_line(&mut self, fm_slice: &[&str], idx: usize) -> Option<()> {
        let line = fm_slice[idx];
        let Some((k, rest)) = extract_top_level_key(line) else {
            self.out.push_str(line);
            return Some(());
        };
        let Some(pos) = self.updates.iter().position(|(uk, _)| *uk == k) else {
            self.out.push_str(line);
            return Some(());
        };
        if is_unsafe_scalar(fm_slice, idx, rest) {
            return None;
        }
        if !self.replaced[pos] {
            self.out
                .push_str(&format!("{k}: {}{}", self.updates[pos].1, self.nl));
            self.replaced[pos] = true;
        }
        Some(())
    }
}

fn rewrite_existing_fm(
    lines: &[&str],
    bounds: FmBounds,
    nl: &str,
    updates: &[(&str, String)],
) -> Option<String> {
    let fm_slice = &lines[..bounds.insert_before_idx];
    let mut state = FmRewriteState {
        nl,
        updates,
        replaced: vec![false; updates.len()],
        out: String::with_capacity(lines.iter().map(|l| l.len()).sum::<usize>() + 64),
    };
    state.out.push_str(lines[0]);
    for idx in 1..bounds.insert_before_idx {
        state.push_fm_line(fm_slice, idx)?;
    }
    for (pos, (k, v)) in updates.iter().enumerate() {
        if !state.replaced[pos] {
            state.out.push_str(&format!("{k}: {v}{nl}"));
        }
    }
    for &line in &lines[bounds.insert_before_idx..] {
        state.out.push_str(line);
    }
    Some(state.out)
}

fn code_fence_marker(line: &str) -> Option<char> {
    let trimmed = line.trim_end_matches(['\r', '\n']).trim_start();
    if trimmed.starts_with("```") {
        Some('`')
    } else if trimmed.starts_with("~~~") {
        Some('~')
    } else {
        None
    }
}

fn frontmatter_line_count(lines: &[&str]) -> usize {
    let opens = lines
        .first()
        .is_some_and(|l| l.trim_end_matches(['\r', '\n']) == "---");
    if !opens {
        return 0;
    }
    lines[1..]
        .iter()
        .position(|l| l.trim_end_matches(['\r', '\n']) == "---")
        .map_or(0, |close| close + 2)
}

fn structural_body_flags(lines: &[&str]) -> Vec<bool> {
    let mut flags = vec![true; lines.len()];
    let start = frontmatter_line_count(lines);
    flags[..start].fill(false);
    let mut fence: Option<char> = None;
    for idx in start..lines.len() {
        let marker = code_fence_marker(lines[idx]);
        match (fence, marker) {
            (None, Some(m)) => {
                fence = Some(m);
                flags[idx] = false;
            }
            (Some(open), Some(m)) if open == m => {
                fence = None;
                flags[idx] = false;
            }
            (Some(_), _) => flags[idx] = false,
            (None, None) => {}
        }
    }
    flags
}

fn heading_title(line: &str) -> Option<(usize, &str)> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let level = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&level) || !trimmed[level..].starts_with(' ') {
        return None;
    }
    Some((level, trimmed[level..].trim()))
}

fn find_section_bounds(lines: &[&str], flags: &[bool], target: &str) -> Option<(usize, usize)> {
    let (start, level) = lines.iter().enumerate().find_map(|(i, line)| {
        let (lvl, title) = heading_title(line)?;
        (flags[i] && title.eq_ignore_ascii_case(target)).then_some((i, lvl))
    })?;
    let end = (start + 1..lines.len())
        .find(|&i| flags[i] && heading_title(lines[i]).is_some_and(|(l, _)| l <= level))
        .unwrap_or(lines.len());
    Some((start, end))
}

fn splice_lines_at(lines: &[&str], idx: usize, insert: &str, nl: &str) -> String {
    let mut out =
        String::with_capacity(lines.iter().map(|l| l.len()).sum::<usize>() + insert.len() + 8);
    for &l in &lines[..idx] {
        out.push_str(l);
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push_str(nl);
    }
    out.push_str(insert);
    for &l in &lines[idx..] {
        out.push_str(l);
    }
    out
}

struct SectionAppend<'a> {
    raw: &'a str,
    section: &'a str,
    bullet: &'a str,
}

impl SectionAppend<'_> {
    fn apply(&self) -> String {
        let nl = DocText(self.raw).detect_nl();
        let lines: Vec<&str> = self.raw.split_inclusive('\n').collect();
        let flags = structural_body_flags(&lines);
        if let Some((_, end)) = find_section_bounds(&lines, &flags, self.section) {
            let mut insert_at = end;
            while insert_at > 0 && lines[insert_at - 1].trim().is_empty() {
                insert_at -= 1;
            }
            return splice_lines_at(&lines, insert_at, &format!("{}{nl}", self.bullet), nl);
        }
        let insert_before =
            find_section_bounds(&lines, &flags, "Related").map_or(lines.len(), |(start, _)| start);
        let prefix_blank = if insert_before > 0 && !lines[insert_before - 1].trim().is_empty() {
            nl
        } else {
            ""
        };
        let suffix_blank = if insert_before < lines.len() { nl } else { "" };
        let block = format!(
            "{prefix_blank}## {}{nl}{}{nl}{suffix_blank}",
            self.section, self.bullet
        );
        splice_lines_at(&lines, insert_before, &block, nl)
    }
}

fn split_trailing_block_id(line_no_nl: &str) -> (&str, Option<&str>) {
    let trimmed = line_no_nl.trim_end();
    if let Some(pos) = trimmed.rfind(" ^") {
        let anchor = &trimmed[pos + 1..];
        let valid = anchor.len() > 1
            && anchor[1..]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
        if valid {
            return (&trimmed[..pos], Some(anchor));
        }
    }
    (trimmed, None)
}

fn matches_tagged_bullet<'a>(line: &'a str, tag: &str) -> Option<(usize, &'a str)> {
    let content = line.trim_end_matches(['\r', '\n']);
    let trimmed = content.trim_start();
    let after_bullet = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))?;
    let rest = after_bullet.strip_prefix(tag)?;
    Some((content.len() - trimmed.len(), rest))
}

#[derive(Clone, Copy)]
enum RewriteMode<'a> {
    Patch(&'a str),
    Deactivate(&'a str),
}

struct TaggedRewrite<'a> {
    raw: DocText<'a>,
    item_id: &'a str,
    mode: RewriteMode<'a>,
}

impl TaggedRewrite<'_> {
    fn apply(&self) -> Result<String, DeltaMergeError> {
        let nl = self.raw.detect_nl();
        let tag = format!("[{}]", self.item_id);
        let lines: Vec<&str> = self.raw.as_str().split_inclusive('\n').collect();
        let flags = structural_body_flags(&lines);
        let mut found = false;
        let mut out = String::with_capacity(self.raw.as_str().len() + 64);
        for (i, &line) in lines.iter().enumerate() {
            let Some((indent_len, rest)) = flags[i]
                .then(|| matches_tagged_bullet(line, &tag))
                .flatten()
                .filter(|_| !found)
            else {
                out.push_str(line);
                continue;
            };
            found = true;
            let indent = &line[..indent_len];
            let (body_part, block_id) = split_trailing_block_id(rest);
            let edit = ItemEdit {
                indent,
                tag: &tag,
                body_part,
                mode: self.mode,
            };
            out.push_str(&edit.render());
            if let Some(anchor) = block_id {
                out.push(' ');
                out.push_str(anchor);
            }
            out.push_str(nl);
        }
        if !found {
            return Err(DeltaMergeError::ItemNotFound(self.item_id.to_owned()));
        }
        Ok(out)
    }
}

struct ItemEdit<'a> {
    indent: &'a str,
    tag: &'a str,
    body_part: &'a str,
    mode: RewriteMode<'a>,
}

impl ItemEdit<'_> {
    fn render(&self) -> String {
        match self.mode {
            RewriteMode::Patch(text) => format!("{}- {} {text}", self.indent, self.tag),
            RewriteMode::Deactivate(reason) => {
                let trimmed = self.body_part.trim();
                if trimmed.starts_with("~~") && trimmed.contains("(deactivated:") {
                    format!("{}- {} {trimmed}", self.indent, self.tag)
                } else {
                    format!(
                        "{}- {} ~~{trimmed}~~ (deactivated: {reason})",
                        self.indent, self.tag
                    )
                }
            }
        }
    }
}

fn validate_cas_for_op(
    op: &SleepDeltaOp,
    existing: Option<DocText<'_>>,
) -> Result<(), DeltaMergeError> {
    if matches!(op.kind, SleepDeltaOpKind::CreateNote { .. }) {
        if op.expected_sha256.is_some() {
            return Err(DeltaMergeError::UnexpectedExpectedSha(op.op_id.clone()));
        }
        return match existing {
            Some(_) => Err(DeltaMergeError::TargetAlreadyExists(op.target.path.clone())),
            None => Ok(()),
        };
    }
    let expected = op
        .expected_sha256
        .as_deref()
        .ok_or_else(|| DeltaMergeError::MissingExpectedSha(op.op_id.clone()))?;
    let curr = existing.ok_or_else(|| DeltaMergeError::TargetMissing(op.target.path.clone()))?;
    curr.sha_matches_expected(expected)
        .map_err(|actual| DeltaMergeError::ExpectedShaMismatch {
            path: op.target.path.clone(),
            expected: expected.to_owned(),
            actual,
        })
}

fn has_unsafe_wikilink_syntax(s: &str) -> bool {
    s.contains("[[") || s.contains("]]") || s.contains('|')
}

fn format_safe_superseded_by(stem: &str) -> Result<String, DeltaMergeError> {
    let clean = validate_clean_scalar(ScalarField::ReplacementLocator, stem)?;
    if clean.contains(['"', '\\']) || has_unsafe_wikilink_syntax(&clean) {
        return Err(DeltaMergeError::InvalidOp(format!(
            "unsafe superseded_by target '{clean}'"
        )));
    }
    Ok(format!("\"[[{clean}]]\""))
}

struct WikilinkOpArgs<'a> {
    curr: DocText<'a>,
    section: &'a str,
    target: &'a str,
    label: Option<&'a str>,
}

impl WikilinkOpArgs<'_> {
    fn format_token(&self, tgt: &str) -> Result<String, DeltaMergeError> {
        let Some(raw_l) = self.label.filter(|s| !s.trim().is_empty()) else {
            return Ok(format!("[[{tgt}]]"));
        };
        let clean_l = validate_clean_scalar(ScalarField::Label, raw_l)?;
        if has_unsafe_wikilink_syntax(&clean_l) {
            return Err(DeltaMergeError::InvalidOp(format!(
                "unsafe wikilink label '{clean_l}'"
            )));
        }
        Ok(format!("[[{tgt}|{clean_l}]]"))
    }

    fn apply(&self) -> Result<String, DeltaMergeError> {
        let sec = validate_clean_scalar(ScalarField::Section, self.section)?;
        let tgt = validate_clean_scalar(ScalarField::Target, self.target)?;
        if has_unsafe_wikilink_syntax(&tgt) {
            return Err(DeltaMergeError::InvalidOp(format!(
                "unsafe wikilink target '{tgt}'"
            )));
        }
        let existing_links = self.curr.extract_wikilink_targets();
        let canonical_tgt = tgt
            .split('#')
            .next()
            .unwrap_or(&tgt)
            .trim()
            .to_ascii_lowercase();
        if existing_links.contains(&canonical_tgt) {
            return Ok(self.curr.as_str().to_owned());
        }
        let link = self.format_token(&tgt)?;
        let bullet = format!("- {link}");
        Ok(SectionAppend {
            raw: self.curr.as_str(),
            section: &sec,
            bullet: &bullet,
        }
        .apply())
    }
}

struct IndexOpArgs<'a> {
    loc: &'a Locator,
    curr: DocText<'a>,
    entry_line: &'a str,
    section: Option<&'a str>,
}

impl IndexOpArgs<'_> {
    fn apply(&self) -> Result<String, DeltaMergeError> {
        if !self.loc.path.eq_ignore_ascii_case("MEMORY.md") {
            return Err(DeltaMergeError::InvalidOp(format!(
                "UpdateIndex may only target MEMORY.md (got '{}')",
                self.loc.path
            )));
        }
        let entry = validate_clean_scalar(ScalarField::EntryLine, self.entry_line)?;
        if self.curr.as_str().contains(&entry) {
            return Ok(self.curr.as_str().to_owned());
        }
        if let Some(sec) = self.section.filter(|s| !s.trim().is_empty()) {
            let clean_sec = validate_clean_scalar(ScalarField::Section, sec)?;
            return Ok(SectionAppend {
                raw: self.curr.as_str(),
                section: &clean_sec,
                bullet: &entry,
            }
            .apply());
        }
        let nl = self.curr.detect_nl();
        let mut out = self.curr.as_str().to_owned();
        if !out.is_empty() && !out.ends_with('\n') {
            out.push_str(nl);
        }
        out.push_str(&entry);
        out.push_str(nl);
        Ok(out)
    }
}

impl MergeCtx<'_> {
    fn curr(&self) -> DocText<'_> {
        self.existing.unwrap_or(DocText(""))
    }

    fn apply_freshness(
        &self,
        freshness: &str,
        observed_at: Option<&str>,
    ) -> Result<String, DeltaMergeError> {
        let f = validate_clean_scalar(ScalarField::Freshness, freshness)?;
        if !matches!(f.as_str(), "fresh" | "aging" | "stale") {
            return Err(DeltaMergeError::InvalidOp(format!(
                "freshness '{f}' must be fresh|aging|stale"
            )));
        }
        let mut updates = vec![("freshness", f)];
        if let Some(obs) = observed_at {
            updates.push(("observed_at", validate_iso_date(obs)?));
        }
        self.curr()
            .upsert_frontmatter_scalars(&updates, &self.op.target)
    }

    fn apply_code_drift(&self, detail: &str, code_ref: &str) -> Result<String, DeltaMergeError> {
        let clean_ref = validate_clean_scalar(ScalarField::CodeRef, code_ref)?;
        let clean_detail = validate_clean_scalar(ScalarField::Detail, detail)?;
        let with_fm = if self.curr().frontmatter_str(FmKey::Freshness).as_deref() == Some("stale") {
            self.curr().as_str().to_owned()
        } else {
            self.curr()
                .upsert_frontmatter_scalars(&[("freshness", "aging".to_owned())], &self.op.target)?
        };
        let bullet = format!("- `{clean_ref}`: {clean_detail}");
        if with_fm.contains(&bullet) {
            Ok(with_fm)
        } else {
            Ok(SectionAppend {
                raw: &with_fm,
                section: "Code Drift",
                bullet: &bullet,
            }
            .apply())
        }
    }

    fn apply_add_item(
        &self,
        section: &str,
        item_id: &str,
        text: &str,
    ) -> Result<String, DeltaMergeError> {
        let sec = validate_clean_scalar(ScalarField::Section, section)?;
        let id = validate_clean_scalar(ScalarField::ItemId, item_id)?;
        if id.contains(['[', ']']) {
            return Err(DeltaMergeError::InvalidOp(
                "item_id must not contain '[' or ']'".to_owned(),
            ));
        }
        let body = validate_clean_scalar(ScalarField::Text, text)?;
        if self.curr().has_tagged_item(&id) {
            return Err(DeltaMergeError::DuplicateItem(id));
        }
        let bullet = format!("- [{id}] {body}");
        Ok(SectionAppend {
            raw: self.curr().as_str(),
            section: &sec,
            bullet: &bullet,
        }
        .apply())
    }

    fn apply_tagged_rewrite(
        &self,
        item_id: &str,
        mode: RewriteMode<'_>,
    ) -> Result<String, DeltaMergeError> {
        let id = validate_clean_scalar(ScalarField::ItemId, item_id)?;
        match mode {
            RewriteMode::Patch(text) => {
                let body = validate_clean_scalar(ScalarField::Text, text)?;
                TaggedRewrite {
                    raw: self.curr(),
                    item_id: &id,
                    mode: RewriteMode::Patch(&body),
                }
                .apply()
            }
            RewriteMode::Deactivate(reason) => {
                let why = validate_clean_scalar(ScalarField::Reason, reason)?;
                TaggedRewrite {
                    raw: self.curr(),
                    item_id: &id,
                    mode: RewriteMode::Deactivate(&why),
                }
                .apply()
            }
        }
    }

    fn apply_supersede(
        &self,
        replacement_locator: &Locator,
        replacement_content: DocText<'_>,
    ) -> Result<(String, Option<String>), DeltaMergeError> {
        Locator::new(&replacement_locator.repo, &replacement_locator.path).map_err(|e| {
            DeltaMergeError::InvalidLocator(replacement_locator.path.clone(), e.to_string())
        })?;
        if replacement_locator.repo != self.op.target.repo {
            return Err(DeltaMergeError::InvalidOp(format!(
                "SupersedeNote replacement repo '{}' must match target repo '{}'",
                replacement_locator.repo, self.op.target.repo
            )));
        }
        if replacement_locator.path == self.op.target.path {
            return Err(DeltaMergeError::InvalidOp(format!(
                "SupersedeNote cannot supersede '{}' with itself",
                self.op.target.path
            )));
        }
        if self.curr().frontmatter_str(FmKey::Status).as_deref() == Some("superseded") {
            return Err(DeltaMergeError::InvalidOp(format!(
                "target '{}' is already superseded",
                self.op.target.path
            )));
        }
        replacement_content.parse_valid(replacement_locator)?;
        replacement_content.check_dlp(self.dlp, replacement_locator)?;
        let stem = replacement_locator
            .path
            .strip_suffix(".md")
            .unwrap_or(&replacement_locator.path);
        let superseded_by = format_safe_superseded_by(stem)?;
        let merged = self.curr().upsert_frontmatter_scalars(
            &[
                ("status", "superseded".to_owned()),
                ("superseded_by", superseded_by),
            ],
            &self.op.target,
        )?;
        Ok((merged, Some(replacement_content.as_str().to_owned())))
    }

    fn apply_op_kind(&self) -> Result<(String, Option<String>), DeltaMergeError> {
        match &self.op.kind {
            SleepDeltaOpKind::CreateNote { content, .. } => {
                let doc = DocText(content);
                doc.parse_valid(&self.op.target)?;
                doc.check_dlp(self.dlp, &self.op.target)?;
                Ok((content.clone(), None))
            }
            SleepDeltaOpKind::UpdateFreshness {
                freshness,
                observed_at,
            } => Ok((
                self.apply_freshness(freshness, observed_at.as_deref())?,
                None,
            )),
            SleepDeltaOpKind::FlagCodeDrift { detail, code_ref } => {
                Ok((self.apply_code_drift(detail, code_ref)?, None))
            }
            SleepDeltaOpKind::AddItem {
                section,
                item_id,
                text,
            } => Ok((self.apply_add_item(section, item_id, text)?, None)),
            SleepDeltaOpKind::PatchItem { item_id, text } => Ok((
                self.apply_tagged_rewrite(item_id, RewriteMode::Patch(text))?,
                None,
            )),
            SleepDeltaOpKind::DeactivateItem { item_id, reason } => Ok((
                self.apply_tagged_rewrite(item_id, RewriteMode::Deactivate(reason))?,
                None,
            )),
            SleepDeltaOpKind::SupersedeNote {
                replacement_locator,
                replacement_content,
                ..
            } => self.apply_supersede(replacement_locator, DocText(replacement_content)),
            SleepDeltaOpKind::AddWikilink {
                section,
                target,
                label,
            } => Ok((
                WikilinkOpArgs {
                    curr: self.curr(),
                    section,
                    target,
                    label: label.as_deref(),
                }
                .apply()?,
                None,
            )),
            SleepDeltaOpKind::UpdateIndex {
                entry_line,
                section,
            } => Ok((
                IndexOpArgs {
                    loc: &self.op.target,
                    curr: self.curr(),
                    entry_line,
                    section: section.as_deref(),
                }
                .apply()?,
                None,
            )),
        }
    }
}

fn check_anti_collapse(
    existing: Option<DocText<'_>>,
    merged: DocText<'_>,
    opts: &DeltaMergeOptions,
) -> Result<(f64, usize), DeltaMergeError> {
    let Some(orig) = existing else {
        return Ok((0.0, 0));
    };
    let orig_lines = orig.count_non_empty_lines();
    let merged_lines = merged.count_non_empty_lines();
    let shrink_ratio = if orig_lines == 0 || merged_lines >= orig_lines {
        0.0
    } else {
        (orig_lines - merged_lines) as f64 / orig_lines as f64
    };
    let orig_links = orig.extract_wikilink_targets();
    let merged_links = merged.extract_wikilink_targets();
    let removed_links = orig_links.difference(&merged_links).count();
    let shrink_exceeded =
        !opts.max_shrink_ratio.is_finite() || shrink_ratio > opts.max_shrink_ratio;
    if !opts.allow_large_shrink && shrink_exceeded {
        return Err(DeltaMergeError::ShrinkLimitExceeded {
            shrink_ratio,
            max_shrink_ratio: opts.max_shrink_ratio,
        });
    }
    if !opts.allow_large_shrink && removed_links > opts.max_removed_links {
        return Err(DeltaMergeError::RemovedLinksLimitExceeded {
            removed: removed_links,
            max_removed_links: opts.max_removed_links,
        });
    }
    Ok((shrink_ratio, removed_links))
}

/// Apply one structured [`SleepDeltaOp`] structurally with CAS, DLP, YAML, cap, and anti-collapse gates.
pub fn delta_merge(
    op: &SleepDeltaOp,
    existing_content: Option<&str>,
    opts: &DeltaMergeOptions,
    dlp: &DlpEngine,
) -> Result<DeltaMergeResult, DeltaMergeError> {
    Locator::new(&op.target.repo, &op.target.path)
        .map_err(|e| DeltaMergeError::InvalidLocator(op.target.path.clone(), e.to_string()))?;
    check_op_metadata_dlp(op, dlp)?;
    let existing = existing_content.map(DocText);
    validate_cas_for_op(op, existing)?;
    let ctx = MergeCtx { op, existing, dlp };
    let (merged_content, replacement_content) = ctx.apply_op_kind()?;
    let merged_doc = DocText(&merged_content);
    merged_doc.parse_valid(&op.target)?;
    merged_doc.check_dlp(dlp, &op.target)?;
    merged_doc.check_memory_index_cap(&op.target, opts)?;
    if let (
        SleepDeltaOpKind::SupersedeNote {
            replacement_locator,
            ..
        },
        Some(rep),
    ) = (&op.kind, replacement_content.as_deref())
    {
        DocText(rep).check_memory_index_cap(replacement_locator, opts)?;
    }
    let (shrink_ratio, removed_links) = check_anti_collapse(existing, merged_doc, opts)?;
    Ok(DeltaMergeResult {
        merged_content,
        replacement_content,
        shrink_ratio,
        removed_links,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{DlpPolicy, EntropyPolicy};
    use crate::sleep_delta::{EvidenceCitation, EvidenceKind, SleepRiskClass};

    fn test_dlp() -> DlpEngine {
        DlpEngine::compile(&DlpPolicy {
            tier1_phrases: vec!["TOP_SECRET_KEY".to_owned()],
            tier1_regexes: Vec::new(),
            tier2_phrases: Vec::new(),
            tier2_regexes: Vec::new(),
            tier2_path_patterns: Vec::new(),
            redact_regexes: Vec::new(),
            entropy: EntropyPolicy {
                threshold: 8.0,
                min_len: 128,
            },
            allow_multimodal_cloud_egress: false,
            max_media_bytes: 1024,
            allowed_media_mimes: vec!["image/png".to_owned()],
        })
        .unwrap()
    }

    fn mk_op(path: &str, existing: Option<&str>, kind: SleepDeltaOpKind) -> SleepDeltaOp {
        SleepDeltaOp {
            op_id: "op-test".to_owned(),
            target: Locator::new("svc", path).unwrap(),
            expected_sha256: existing.map(|s| RevisionDigest::of_bytes(s.as_bytes()).to_hex()),
            risk_class: SleepRiskClass::SafeAuto,
            evidence: vec![EvidenceCitation {
                kind: EvidenceKind::VaultNote,
                ref_id: path.to_owned(),
                quote_sha256: None,
            }],
            rationale: "test".to_owned(),
            kind,
        }
    }

    #[test]
    fn add_patch_deactivate_preserve_related_block_ids_and_skip_code_fences() {
        let orig = "---\ntype: playbook\ndescription: Auth\n---\n# Auth\n\n```md\n- [pb-1] code example\n```\n\n## Rules\n- [pb-1] Check token ^b1\n\n## Related\n- [[facts/auth]]\n";
        let dlp = test_dlp();
        let opts = DeltaMergeOptions::default();

        let patch = mk_op(
            "playbooks/auth.md",
            Some(orig),
            SleepDeltaOpKind::PatchItem {
                item_id: "pb-1".to_owned(),
                text: "Check JWT signature".to_owned(),
            },
        );
        let r1 = delta_merge(&patch, Some(orig), &opts, &dlp).unwrap();
        assert!(
            r1.merged_content
                .contains("```md\n- [pb-1] code example\n```")
        );
        assert!(
            r1.merged_content
                .contains("- [pb-1] Check JWT signature ^b1")
        );

        let deact = mk_op(
            "playbooks/auth.md",
            Some(&r1.merged_content),
            SleepDeltaOpKind::DeactivateItem {
                item_id: "pb-1".to_owned(),
                reason: "superseded".to_owned(),
            },
        );
        let r2 = delta_merge(&deact, Some(&r1.merged_content), &opts, &dlp).unwrap();
        assert!(
            r2.merged_content
                .contains("- [pb-1] ~~Check JWT signature~~ (deactivated: superseded) ^b1")
        );
    }

    #[test]
    fn enforces_fm_fail_closed_stale_preservation_and_memory_caps() {
        let dlp = test_dlp();
        let opts = DeltaMergeOptions {
            max_index_lines: 3,
            ..DeltaMergeOptions::default()
        };
        // Flow-root frontmatter fails closed instead of prepending a duplicate --- block.
        let flow = "---\n{type: fact, description: flow}\n---\n# Body\n";
        let op = mk_op(
            "facts/flow.md",
            Some(flow),
            SleepDeltaOpKind::UpdateFreshness {
                freshness: "aging".to_owned(),
                observed_at: None,
            },
        );
        assert!(matches!(
            delta_merge(&op, Some(flow), &opts, &dlp),
            Err(DeltaMergeError::InvalidFrontmatter(_, _))
        ));

        // FlagCodeDrift never downgrades freshness: stale back to aging.
        let stale_note = "---\ntype: fact\ndescription: Old\nfreshness: stale\n---\n# Old\n";
        let drift = mk_op(
            "facts/old.md",
            Some(stale_note),
            SleepDeltaOpKind::FlagCodeDrift {
                detail: "missing".to_owned(),
                code_ref: "src/old.rs".to_owned(),
            },
        );
        let drifted = delta_merge(
            &drift,
            Some(stale_note),
            &DeltaMergeOptions::default(),
            &dlp,
        )
        .unwrap();
        assert!(drifted.merged_content.contains("freshness: stale"));
        assert!(!drifted.merged_content.contains("freshness: aging"));

        // AddWikilink on MEMORY.md enforces max_index_lines too.
        let mem = "# Memory\n- [[a]]\n- [[b]]\n";
        let link_op = mk_op(
            "MEMORY.md",
            Some(mem),
            SleepDeltaOpKind::AddWikilink {
                section: "Links".to_owned(),
                target: "c".to_owned(),
                label: None,
            },
        );
        assert!(matches!(
            delta_merge(&link_op, Some(mem), &opts, &dlp),
            Err(DeltaMergeError::IndexCapExceeded(_))
        ));
    }

    #[test]
    fn anti_collapse_blocks_nan_shrink_and_removed_links_unless_overridden() {
        let orig = "# T\nL1 [[a]] [[b]]\nL2 [[c]] [[d]]\nL3\nL4\n";
        let shrunk = "# T\nL1\n";
        let nan_opts = DeltaMergeOptions {
            max_shrink_ratio: f64::NAN,
            ..DeltaMergeOptions::default()
        };
        assert!(matches!(
            check_anti_collapse(Some(DocText(orig)), DocText(shrunk), &nan_opts),
            Err(DeltaMergeError::ShrinkLimitExceeded { .. })
        ));
        let allow_opts = DeltaMergeOptions {
            allow_large_shrink: true,
            ..DeltaMergeOptions::default()
        };
        let (ratio, removed) =
            check_anti_collapse(Some(DocText(orig)), DocText(shrunk), &allow_opts).unwrap();
        assert!(ratio > 0.5);
        assert_eq!(removed, 4);
    }
}
