//! Pure-domain AGY transcript 6-detector correction extractor & `correction.open::tb-govern`
//! Markdown renderer (`Wave 45B`, `0` I/O, Miri-clean).

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

pub const TRANSCRIPT_CORRECTIONS_SCHEMA_VERSION: &str = "2brain.extract-transcript-corrections/v1";

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct TranscriptDetectorSpec {
    pub slug: &'static str,
    pub tldr: &'static str,
    pub description: &'static str,
    pub what_i_did: &'static str,
    pub what_they_wanted: &'static str,
}

const TRANSCRIPT_DETECTORS: &[TranscriptDetectorSpec] = &[
    TranscriptDetectorSpec {
        slug: "cli-json-schema-mismatch",
        tldr: "Inspect `2brain schema <cmd>` before parsing `--json` output with Python or jq",
        description: "KeyError or jq null mismatch when scripting against `2brain ... --json` output without checking the declared CLI schema.",
        what_i_did: "Guessed nested JSON keys when parsing `2brain ... --json` output in shell/Python scripts, hitting `KeyError` or `jq` null mismatches.",
        what_they_wanted: "Query `2brain schema <command>` first to verify exact top-level keys and nested key paths before scripting against `--json` payloads.",
    },
    TranscriptDetectorSpec {
        slug: "cli-unknown-flag",
        tldr: "Verify CLI subcommand flags with `--help` or `2brain schema` before invoking",
        description: "Repeated clap exit-2 unknown argument errors (such as unexpected `--json`) on `2brain` CLI subcommands.",
        what_i_did: "Passed unsupported flags (such as `unexpected argument '--json'`) to `2brain` CLI commands, failing with clap exit code 2.",
        what_they_wanted: "Check command flags via `--help` or `2brain schema` before running automated CLI commands.",
    },
    TranscriptDetectorSpec {
        slug: "clippy-burst",
        tldr: "Batch crate-scoped clippy fixes instead of repeated single-error clippy bursts",
        description: "Consecutive cargo clippy or just gate failure bursts without fixing all reported diagnostics in one pass.",
        what_i_did: "Ran consecutive `cargo clippy` / `just gate` invocations that failed repeatedly in bursts instead of resolving diagnostics cleanly in one batch.",
        what_they_wanted: "Run fast crate-scoped `cargo clippy -p <crate>` in the inner loop, fix all reported warnings together, and reserve `just gate` for milestone boundaries.",
    },
    TranscriptDetectorSpec {
        slug: "post-fmt-edit-miss",
        tldr: "Re-read formatted files after cargo fmt before calling edit_file",
        description: "Recurring edit_file target-not-found failure immediately after cargo fmt or rustfmt reformatted the file.",
        what_i_did: "Ran `cargo fmt` / `rustfmt` and then called `edit_file` using stale pre-format context lines, triggering target-not-found misses.",
        what_they_wanted: "Always re-read the affected line span after `cargo fmt` / `rustfmt` before issuing `edit_file` replacements.",
    },
    TranscriptDetectorSpec {
        slug: "premature-task-poll",
        tldr: "Rely on reactive wakeup notifications instead of polling manage_task(status)",
        description: "Repeated `manage_task(status)` polling loop before a background task or subagent completed.",
        what_i_did: "Polled `manage_task(status)` repeatedly in a loop while waiting for a background command or subagent.",
        what_they_wanted: "Set `NotificationTimeoutSeconds` and end the turn to wait for reactive wakeup instead of polling `manage_task(status)`.",
    },
    TranscriptDetectorSpec {
        slug: "worktree-or-cargo-lock-leak",
        tldr: "Isolate per-worktree Cargo target directories and clean temporary `/tmp` worktrees",
        description: "Uncleaned temporary git worktrees under `/tmp` or concurrent Cargo `.cargo-lock` contention on a shared target directory.",
        what_i_did: "Left temporary `/tmp` git worktrees uncleaned or triggered Cargo target-dir lock contention across concurrent sessions.",
        what_they_wanted: "Use isolated per-worktree target directories and always clean up temporary `/tmp` worktrees before finishing.",
    },
];

/// Return all 6 built-in AGY transcript correction detector specs in sorted slug order.
#[must_use]
pub fn transcript_detector_specs() -> &'static [TranscriptDetectorSpec] {
    TRANSCRIPT_DETECTORS
}

/// Normalized single transcript JSONL step passed to [`scan_transcript_steps`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TranscriptStepInput {
    pub step_index: usize,
    pub status: String,
    pub text: String,
    pub tool_names: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TranscriptDetectionHit {
    pub detector: String,
    pub transcript: String,
    pub step_index: usize,
    pub evidence: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AggregatedTranscriptCorrection {
    pub spec: TranscriptDetectorSpec,
    pub hits: Vec<TranscriptDetectionHit>,
    pub recurs_slugs: Vec<String>,
}

struct StepView<'a> {
    label: &'a str,
    step: &'a TranscriptStepInput,
    lower: String,
}

impl<'a> StepView<'a> {
    fn new(label: &'a str, step: &'a TranscriptStepInput) -> Self {
        Self {
            label,
            step,
            lower: step.text.to_ascii_lowercase(),
        }
    }

    fn has_tool(&self, name: &str) -> bool {
        self.step.tool_names.iter().any(|t| t == name) || self.lower.contains(name)
    }

    fn hit(&self, detector: &str, evidence: String) -> TranscriptDetectionHit {
        TranscriptDetectionHit {
            detector: detector.to_owned(),
            transcript: self.label.to_owned(),
            step_index: self.step.step_index,
            evidence,
        }
    }

    fn is_error(&self) -> bool {
        const ERR_MARKERS: &[&str] = &[
            "exited with code 1",
            "exited with code 2",
            "exited with code 101",
            "error[",
            "target not found",
            "target string not found",
            "keyerror:",
            "unexpected argument",
        ];
        let status_err = matches!(
            self.step.status.trim().to_ascii_lowercase().as_str(),
            "error" | "failed" | "failure"
        );
        status_err || contains_any(&self.lower, ERR_MARKERS)
    }

    fn check_post_fmt_miss(&self, state: &mut ScanState) -> Option<TranscriptDetectionHit> {
        const MISS_MARKERS: &[&str] = &[
            "target not found",
            "target string not found",
            "could not find target",
            "not found in file",
        ];
        let idx = self.step.step_index;
        if contains_any(&self.lower, &["cargo fmt", "rustfmt"]) {
            state.last_fmt_step = Some(idx);
        }
        let fmt_step = state.last_fmt_step?;
        if idx < fmt_step || idx - fmt_step > 5 {
            return None;
        }
        if self.has_tool("edit_file") && contains_any(&self.lower, MISS_MARKERS) {
            state.last_fmt_step = None;
            return Some(self.hit(
                "post-fmt-edit-miss",
                format!("edit_file target miss at step {idx} after fmt at step {fmt_step}"),
            ));
        }
        None
    }

    fn check_clippy_burst(&self, state: &mut ScanState) -> Option<TranscriptDetectionHit> {
        let is_clippy = contains_any(&self.lower, &["cargo clippy", "just gate"]);
        if is_clippy && self.is_error() {
            state.consecutive_clippy_errors += 1;
            if state.consecutive_clippy_errors == 2 {
                return Some(self.hit(
                    "clippy-burst",
                    format!(
                        "consecutive clippy/gate error burst ending at step {}",
                        self.step.step_index
                    ),
                ));
            }
            return None;
        }
        let edited = self
            .step
            .tool_names
            .iter()
            .any(|t| t == "edit_file" || t == "write_file");
        if is_clippy || edited {
            state.consecutive_clippy_errors = 0;
        }
        None
    }

    fn check_task_poll(&self, state: &mut ScanState) -> Option<TranscriptDetectionHit> {
        const STATUS_MARKERS: &[&str] = &[
            "\"status\"",
            "'status'",
            "action: status",
            "action\":\"status",
        ];
        if self.has_tool("manage_task") && contains_any(&self.lower, STATUS_MARKERS) {
            state.consecutive_task_polls += 1;
            if state.consecutive_task_polls == 2 {
                return Some(self.hit(
                    "premature-task-poll",
                    format!(
                        "repeated manage_task(status) polling loop at step {}",
                        self.step.step_index
                    ),
                ));
            }
            return None;
        }
        if !self.step.tool_names.is_empty() {
            state.consecutive_task_polls = 0;
        }
        None
    }

    fn check_cli_schema_mismatch(&self) -> Option<TranscriptDetectionHit> {
        const MISMATCH_MARKERS: &[&str] = &[
            "keyerror:",
            "jq: error",
            "cannot index",
            "null mismatch",
            "missing expected json key",
        ];
        let ok = self.lower.contains("2brain")
            && self.lower.contains("--json")
            && contains_any(&self.lower, MISMATCH_MARKERS);
        ok.then(|| {
            self.hit(
                "cli-json-schema-mismatch",
                format!(
                    "JSON schema mismatch parsing `2brain --json` at step {}",
                    self.step.step_index
                ),
            )
        })
    }

    fn check_cli_unknown_flag(&self) -> Option<TranscriptDetectionHit> {
        const FLAG_MARKERS: &[&str] = &[
            "unexpected argument",
            "unrecognized subcommand",
            "wasn't expected",
        ];
        let ok = self.lower.contains("2brain") && contains_any(&self.lower, FLAG_MARKERS);
        ok.then(|| {
            self.hit(
                "cli-unknown-flag",
                format!(
                    "CLI unknown flag / clap exit-2 error at step {}",
                    self.step.step_index
                ),
            )
        })
    }

    fn check_worktree_lock_leak(&self) -> Option<TranscriptDetectionHit> {
        const LOCK_MARKERS: &[&str] = &[
            "blocking waiting for file lock on build directory",
            "blocking waiting for file lock on package cache",
            ".cargo-lock",
        ];
        const WT_MARKERS: &[&str] = &["left behind", "uncleaned", "already checked out", "stale"];
        let wt_leak = self.lower.contains("worktree")
            && self.lower.contains("/tmp/")
            && contains_any(&self.lower, WT_MARKERS);
        let ok = wt_leak || contains_any(&self.lower, LOCK_MARKERS);
        ok.then(|| {
            self.hit(
                "worktree-or-cargo-lock-leak",
                format!(
                    "worktree leak or cargo target-dir lock contention at step {}",
                    self.step.step_index
                ),
            )
        })
    }
}

#[derive(Default)]
struct ScanState {
    last_fmt_step: Option<usize>,
    consecutive_clippy_errors: usize,
    consecutive_task_polls: usize,
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack.contains(n))
}

/// Scan normalized transcript steps for all 6 recurring failure signatures.
#[must_use]
pub fn scan_transcript_steps(
    transcript_label: &str,
    steps: &[TranscriptStepInput],
) -> Vec<TranscriptDetectionHit> {
    let mut state = ScanState::default();
    let mut hits = Vec::new();
    for step in steps {
        let view = StepView::new(transcript_label, step);
        hits.extend(view.check_post_fmt_miss(&mut state));
        hits.extend(view.check_clippy_burst(&mut state));
        hits.extend(view.check_task_poll(&mut state));
        hits.extend(view.check_cli_schema_mismatch());
        hits.extend(view.check_cli_unknown_flag());
        hits.extend(view.check_worktree_lock_leak());
    }
    hits
}

/// Group hits by detector slug, apply `min_occurrences`, and chain `recurs` against `(stem, body)`.
#[must_use]
pub fn aggregate_transcript_hits(
    hits: Vec<TranscriptDetectionHit>,
    min_occurrences: usize,
    existing_notes: &[(String, String)],
) -> Vec<AggregatedTranscriptCorrection> {
    let mut by_slug: BTreeMap<String, Vec<TranscriptDetectionHit>> = BTreeMap::new();
    for hit in hits {
        by_slug.entry(hit.detector.clone()).or_default().push(hit);
    }
    let mut out = Vec::new();
    for &spec in TRANSCRIPT_DETECTORS {
        let Some(mut group) = by_slug.remove(spec.slug) else {
            continue;
        };
        if group.len() < min_occurrences {
            continue;
        }
        group.sort_by(|a, b| {
            a.transcript
                .cmp(&b.transcript)
                .then_with(|| a.step_index.cmp(&b.step_index))
        });
        let recurs_slugs = match_recurs_slugs(existing_notes, spec.slug);
        out.push(AggregatedTranscriptCorrection {
            spec,
            hits: group,
            recurs_slugs,
        });
    }
    out
}

fn match_recurs_slugs(existing_notes: &[(String, String)], slug: &str) -> Vec<String> {
    let needle = slug.to_ascii_lowercase();
    let mut matched: Vec<String> = existing_notes
        .iter()
        .filter(|(stem, body)| {
            stem.to_ascii_lowercase().contains(&needle)
                || body.to_ascii_lowercase().contains(&needle)
        })
        .map(|(stem, _)| stem.clone())
        .collect();
    matched.sort();
    matched.dedup();
    matched
}

fn yaml_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') => {
                let _ = write!(out, "\\u{:04X}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Extracted rejected architectural approach from a transcript step (`Issue #12`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RejectedApproachCandidate {
    pub title: String,
    pub approach: String,
    pub rationale: String,
    pub citation: String,
    pub transcript: String,
    pub step_index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
}

const VALIDATION_PROSE_FALSE_POSITIVES: &[&str] = &[
    "invalid paths are rejected",
    "invalid path is rejected",
    "paths are rejected",
    "rejects corrupt",
    "rejected corrupt",
    "malformed",
    "http 400",
    "http 401",
    "http 403",
    "http 404",
    "exit code 2",
    "exit 2",
    "fail closed",
    "fails closed",
    "failed closed",
    "validation rejects",
    "schema rejects",
    "parser rejects",
    "must be rejected",
    "should be rejected",
    "is rejected when",
    "are rejected when",
    "input is rejected",
    "inputs are rejected",
    "symlinks are rejected",
    "symlink is rejected",
    "refuses symlink",
    "permission denied",
    "assert!",
    "expect_err",
    "test rejects",
    "unit test",
];

const EXPLICIT_REJECTED_HEADERS: &[&str] = &[
    "rejected approach:",
    "rejected alternative:",
    "rejected option:",
    "do not retry:",
    "abandoned approach:",
    "отклонили подход",
];

const NARRATIVE_REJECTED_VERBS: &[&str] = &[
    "we rejected ",
    "decided against ",
    "ruled out ",
    "dropped approach ",
    "отказались от ",
];

const NEGATION_BEFORE_VERB: &[&str] = &[
    "never ",
    "not ",
    "didn't ",
    "did not ",
    "haven't ",
    "have not ",
    "don't ",
    "do not ",
    "не ",
];

const VALIDATION_OBJECT_CUES: &[&str] = &[
    "invalid path",
    "invalid input",
    "malformed",
    "corrupt",
    "symlink",
    "http 400",
    "http 401",
    "http 403",
    "http 404",
    "bad header",
    "unknown flag",
    "bad request",
];

fn match_ci_at(src: &[(usize, char)], start: usize, pat_chars: &[char]) -> Option<usize> {
    let mut s_idx = start;
    let mut p_idx = 0usize;
    while p_idx < pat_chars.len() {
        let &(_, ch) = src.get(s_idx)?;
        for lc in ch.to_lowercase() {
            if pat_chars.get(p_idx).copied() != Some(lc) {
                return None;
            }
            p_idx += 1;
        }
        s_idx += 1;
    }
    Some(s_idx)
}

#[derive(Copy, Clone)]
struct LineSlice<'a>(&'a str);

impl<'a> LineSlice<'a> {
    fn ci_span(self, prefix_lower: &[char]) -> Option<(usize, usize)> {
        if prefix_lower.is_empty() {
            return None;
        }
        let src: Vec<(usize, char)> = self.0.char_indices().collect();
        for i in 0..src.len() {
            if let Some(end_idx) = match_ci_at(&src, i, prefix_lower) {
                let start_byte = src[i].0;
                let end_byte = src.get(end_idx).map_or(self.0.len(), |&(b, _)| b);
                return Some((start_byte, end_byte));
            }
        }
        None
    }

    fn contains_any_ci(self, pats: &[&str]) -> bool {
        pats.iter().any(|p| {
            let chars: Vec<char> = p.chars().collect();
            self.ci_span(&chars).is_some()
        })
    }

    fn rejected_tail(self) -> Option<(bool, &'a str)> {
        if let Some((_, end)) = EXPLICIT_REJECTED_HEADERS.iter().find_map(|hdr| {
            let chars: Vec<char> = hdr.chars().collect();
            self.ci_span(&chars)
        }) {
            return Some((true, self.0[end..].trim().trim_start_matches(':').trim()));
        }
        let (start, end) = NARRATIVE_REJECTED_VERBS.iter().find_map(|verb| {
            let chars: Vec<char> = verb.chars().collect();
            self.ci_span(&chars)
        })?;
        let before_lower = self.0[..start].to_lowercase();
        if NEGATION_BEFORE_VERB
            .iter()
            .any(|neg| before_lower.ends_with(neg))
        {
            return None;
        }
        Some((false, self.0[end..].trim().trim_start_matches(':').trim()))
    }
}

/// Return `true` when `line` describes test/input/protocol validation prose (e.g.,
/// `"invalid paths are rejected"`) rather than an evaluated architectural dead end.
#[must_use]
pub fn is_validation_prose_false_positive(line: &str) -> bool {
    let view = LineSlice(line);
    if view.contains_any_ci(EXPLICIT_REJECTED_HEADERS) {
        return false;
    }
    let lower = line.to_lowercase();
    if VALIDATION_PROSE_FALSE_POSITIVES
        .iter()
        .any(|pat| lower.contains(pat))
    {
        return true;
    }
    let has_passive_reject = lower.contains(" are rejected") || lower.contains(" is rejected");
    has_passive_reject && !view.contains_any_ci(NARRATIVE_REJECTED_VERBS)
}

fn split_approach_and_rationale(view: LineSlice<'_>) -> (String, String) {
    let trimmed = view.0.trim();
    for sep in [" because ", " — ", " -- ", " - ", " (", "; "] {
        if let Some((head, tail)) = trimmed.split_once(sep) {
            let a = head.trim().trim_end_matches(['.', ':', ';']);
            let r = tail.trim().trim_end_matches(')').trim();
            if !a.is_empty() && !r.is_empty() {
                return (a.to_owned(), r.to_owned());
            }
        }
    }
    (
        trimmed.trim_end_matches('.').to_owned(),
        "Explicitly rejected during engineering session; do not re-propose.".to_owned(),
    )
}

fn truncate_chars_clean(view: LineSlice<'_>, max_chars: usize) -> String {
    let collapsed: String = view.0.split_whitespace().collect::<Vec<_>>().join(" ");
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

fn parse_rejected_approach_line(
    step: &TranscriptStepInput,
    raw_line: LineSlice<'_>,
    label: LineSlice<'_>,
    seen: &mut std::collections::BTreeSet<String>,
) -> Option<RejectedApproachCandidate> {
    let clean = raw_line
        .0
        .trim()
        .trim_start_matches(['-', '*', '>', ' '])
        .trim();
    if clean.len() < 12 {
        return None;
    }
    let (is_explicit_header, rest) = LineSlice(clean).rejected_tail()?;
    if rest.chars().count() < 4 {
        return None;
    }
    let (approach, rationale) = split_approach_and_rationale(LineSlice(rest));
    let approach_lower = approach.to_lowercase();
    if !is_explicit_header
        && VALIDATION_OBJECT_CUES
            .iter()
            .any(|cue| approach_lower.contains(cue))
    {
        return None;
    }
    if !seen.insert(approach_lower) {
        return None;
    }
    Some(RejectedApproachCandidate {
        title: truncate_chars_clean(LineSlice(&approach), 80),
        approach: truncate_chars_clean(LineSlice(&approach), 240),
        rationale: truncate_chars_clean(LineSlice(&rationale), 400),
        citation: format!("{}:{}", label.0, step.step_index),
        transcript: label.0.to_owned(),
        step_index: step.step_index,
        timestamp: None,
    })
}

/// Extract explicitly rejected architectural approaches from normalized transcript steps while
/// filtering out validation/test prose false positives (`Issue #12`, `0` I/O, Miri-clean).
#[must_use]
pub fn extract_rejected_approaches(
    transcript_label: &str,
    steps: &[TranscriptStepInput],
) -> Vec<RejectedApproachCandidate> {
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let label = LineSlice(transcript_label);
    for step in steps {
        for raw_line in step.text.lines() {
            if let Some(cand) =
                parse_rejected_approach_line(step, LineSlice(raw_line), label, &mut seen)
            {
                out.push(cand);
            }
        }
    }
    out
}

/// Render a first-class `rejected_approach` Markdown note (`status: active` standing warning so
/// FPA default recall surfaces it under `"Rejected Approaches (Do Not Retry)"`, never `status: rejected`).
#[must_use]
pub fn render_rejected_approach_markdown(
    cand: &RejectedApproachCandidate,
    created_iso: &str,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "---");
    let _ = writeln!(out, "type: rejected_approach");
    let _ = writeln!(out, "status: active");
    let _ = writeln!(out, "freshness: fresh");
    let _ = writeln!(
        out,
        "description: {}",
        yaml_quote(&format!("Rejected approach (do not retry): {}", cand.title))
    );
    let _ = writeln!(
        out,
        "rejected_at: {}",
        yaml_quote(cand.timestamp.as_deref().unwrap_or(created_iso))
    );
    let _ = writeln!(out, "rationale: {}", yaml_quote(&cand.rationale));
    let _ = writeln!(out, "provenance: {}", yaml_quote(&cand.citation));
    let _ = writeln!(out, "---\n");
    let _ = writeln!(out, "# Rejected Approach: {}\n", cand.title);
    let _ = writeln!(out, "## Approach\n\n{}\n", cand.approach);
    let _ = writeln!(out, "## Rationale (Do Not Retry)\n\n{}\n", cand.rationale);
    let _ = writeln!(out, "## Provenance\n\n- `{}`", cand.citation);
    out
}

/// Render a schema-valid `correction.open::tb-govern` Markdown draft.
#[must_use]
pub fn render_correction_markdown(
    agg: &AggregatedTranscriptCorrection,
    created_iso: &str,
) -> String {
    let spec = agg.spec;
    let mut out = String::new();
    let _ = writeln!(out, "---");
    let _ = writeln!(out, "type: correction.open::tb-govern");
    let _ = writeln!(out, "tldr: {}", yaml_quote(spec.tldr));
    let _ = writeln!(out, "description: {}", yaml_quote(spec.description));
    let _ = writeln!(out, "created: {created_iso}");
    if !agg.recurs_slugs.is_empty() {
        let _ = writeln!(out, "recurs:");
        for slug in &agg.recurs_slugs {
            let _ = writeln!(out, "  - {}", yaml_quote(&format!("[[{slug}]]")));
        }
    }
    let _ = writeln!(out, "---\n\n## What I did\n\n{}\n", spec.what_i_did);
    let _ = writeln!(
        out,
        "Observed **{}** occurrence(s) across transcript logs:",
        agg.hits.len()
    );
    for hit in agg.hits.iter().take(10) {
        let _ = writeln!(
            out,
            "- `{}` (step {}): {}",
            hit.transcript, hit.step_index, hit.evidence
        );
    }
    if agg.hits.len() > 10 {
        let _ = writeln!(
            out,
            "- _… +{} additional occurrence(s)_",
            agg.hits.len() - 10
        );
    }
    let _ = writeln!(out, "\n## What they wanted\n\n{}", spec.what_they_wanted);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(idx: usize, status: &str, text: &str, tools: &[&str]) -> TranscriptStepInput {
        TranscriptStepInput {
            step_index: idx,
            status: status.into(),
            text: text.into(),
            tool_names: tools.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    fn sample_six_detector_steps() -> Vec<TranscriptStepInput> {
        let mut steps = Vec::new();
        let mut s = 0usize;
        for _ in 0..2 {
            for (st, txt, tools) in [
                ("ok", "cargo fmt --all", &[][..]),
                (
                    "error",
                    "target string not found in file",
                    &["edit_file"][..],
                ),
                ("error", "cargo clippy exited with code 101", &[][..]),
                ("error", "cargo clippy exited with code 101", &[][..]),
                ("ok", "fixed", &["edit_file"][..]),
                (
                    "error",
                    "2brain health --json -> KeyError: 'grade'",
                    &[][..],
                ),
                (
                    "error",
                    "2brain fragility --json -> unexpected argument '--json'",
                    &[][..],
                ),
                (
                    "ok",
                    "Blocking waiting for file lock on build directory",
                    &[][..],
                ),
                ("ok", r#"{"action":"status"}"#, &["manage_task"][..]),
                ("ok", r#"{"action":"status"}"#, &["manage_task"][..]),
                ("ok", "reset", &["read_file"][..]),
            ] {
                steps.push(step(s, st, txt, tools));
                s += 1;
            }
        }
        steps
    }

    #[test]
    fn scan_transcript_steps_triggers_all_six_detectors_and_renders_recurs() {
        let steps = sample_six_detector_steps();
        let hits = scan_transcript_steps("conv-1/transcript.jsonl", &steps);
        let existing = vec![(
            "correction-2026-11-01-post-fmt-edit-miss".to_owned(),
            "old note".to_owned(),
        )];
        let aggs = aggregate_transcript_hits(hits, 2, &existing);
        assert_eq!(aggs.len(), 6);
        let fmt = aggs
            .iter()
            .find(|a| a.spec.slug == "post-fmt-edit-miss")
            .unwrap();
        assert_eq!(
            fmt.recurs_slugs,
            vec!["correction-2026-11-01-post-fmt-edit-miss".to_owned()]
        );
        let md = render_correction_markdown(fmt, "2026-12-09");
        assert!(md.contains("type: correction.open::tb-govern"));
        assert!(md.contains("\"[[correction-2026-11-01-post-fmt-edit-miss]]\""));
    }

    #[test]
    fn extract_rejected_approaches_captures_dead_ends_and_blocks_validation_prose() {
        let steps = vec![
            step(
                1,
                "ok",
                "Invalid paths are rejected with exit code 2.\nParser rejects corrupt headers fail closed.\nHTTP 400 rejected on malformed JSON.\nSymlinks are rejected via O_NOFOLLOW.",
                &[],
            ),
            step(
                2,
                "ok",
                "Rejected approach: regex-automata lookbehind — unsupported in pure Rust without fancy-regex and slow under Miri.\nWe rejected storing rejected_approach with status: rejected because FPA hides status: rejected from default recall.",
                &[],
            ),
        ];
        let found = extract_rejected_approaches("conv-49b", &steps);
        assert_eq!(
            found.len(),
            2,
            "expected 2 genuine rejected approaches, got {found:?}"
        );
        assert!(found[0].approach.contains("regex-automata lookbehind"));
        assert!(found[0].rationale.contains("Miri"));
        assert_eq!(found[0].citation, "conv-49b:2");
        assert!(found[1].approach.contains("status: rejected"));
        assert!(found[1].rationale.contains("FPA hides"));

        let md = render_rejected_approach_markdown(&found[0], "2026-12-19");
        assert!(md.contains("type: rejected_approach"));
        assert!(md.contains("status: active"));
        assert!(md.contains("rejected_at: \"2026-12-19\""));
        assert!(md.contains("provenance: \"conv-49b:2\""));

        // Review regressions: capitalized Cyrillic, explicit header mentioning `malformed`/`HTTP 404`,
        // negated narrative (`We never decided against SQLite`), validation object (`We rejected invalid paths`),
        // and control / Unicode line-separator escaping in `yaml_quote`.
        let edge_steps = vec![step(
            3,
            "ok",
            concat!(
                "Отклонили подход с глобальным мьютексом — блокирует воркеры.\n",
                "Rejected approach: auto-retrying HTTP 404 on same model — wastes deadline headroom.\n",
                "Rejected approach: permissive parsing — malformed input corrupted state.\n",
                "We never decided against SQLite for local caching.\n",
                "We rejected invalid paths because they escaped the repository.\n",
                "Rejected approach: ansi\x1b[31m color\u{2028}break — breaks YAML\n",
            ),
            &[],
        )];
        let edges = extract_rejected_approaches("conv-49b-edge", &edge_steps);
        assert_eq!(
            edges.len(),
            4,
            "expected 4 genuine edge rejections, got {edges:?}"
        );
        assert!(edges[0].approach.contains("глобальным мьютексом"));
        assert!(edges[1].approach.contains("HTTP 404"));
        assert!(edges[2].approach.contains("permissive parsing"));
        let escaped_md = render_rejected_approach_markdown(&edges[3], "2026-12-19");
        assert!(escaped_md.contains("\\u001B"));
        assert!(!escaped_md.contains('\u{2028}'));
        // Direct candidate carrying raw U+2028/U+2029 must escape them in YAML frontmatter (Rule #41).
        let mut raw_cand = edges[3].clone();
        raw_cand.rationale = "breaks\u{2028}yaml\u{2029}line".to_owned();
        let direct_md = render_rejected_approach_markdown(&raw_cand, "2026-12-19");
        assert!(direct_md.contains("\\u2028"));
        assert!(direct_md.contains("\\u2029"));
    }
}
