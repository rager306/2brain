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

fn is_step_error(view: &StepView<'_>) -> bool {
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
        view.step.status.trim().to_ascii_lowercase().as_str(),
        "error" | "failed" | "failure"
    );
    status_err || contains_any(&view.lower, ERR_MARKERS)
}

fn check_post_fmt_miss(
    state: &mut ScanState,
    view: &StepView<'_>,
) -> Option<TranscriptDetectionHit> {
    const MISS_MARKERS: &[&str] = &[
        "target not found",
        "target string not found",
        "could not find target",
        "not found in file",
    ];
    let idx = view.step.step_index;
    if contains_any(&view.lower, &["cargo fmt", "rustfmt"]) {
        state.last_fmt_step = Some(idx);
    }
    let fmt_step = state.last_fmt_step?;
    if idx < fmt_step || idx - fmt_step > 5 {
        return None;
    }
    if view.has_tool("edit_file") && contains_any(&view.lower, MISS_MARKERS) {
        state.last_fmt_step = None;
        return Some(view.hit(
            "post-fmt-edit-miss",
            format!("edit_file target miss at step {idx} after fmt at step {fmt_step}"),
        ));
    }
    None
}

fn check_clippy_burst(
    state: &mut ScanState,
    view: &StepView<'_>,
) -> Option<TranscriptDetectionHit> {
    let is_clippy = contains_any(&view.lower, &["cargo clippy", "just gate"]);
    if is_clippy && is_step_error(view) {
        state.consecutive_clippy_errors += 1;
        if state.consecutive_clippy_errors == 2 {
            return Some(view.hit(
                "clippy-burst",
                format!(
                    "consecutive clippy/gate error burst ending at step {}",
                    view.step.step_index
                ),
            ));
        }
        return None;
    }
    let edited = view
        .step
        .tool_names
        .iter()
        .any(|t| t == "edit_file" || t == "write_file");
    if is_clippy || edited {
        state.consecutive_clippy_errors = 0;
    }
    None
}

fn check_task_poll(state: &mut ScanState, view: &StepView<'_>) -> Option<TranscriptDetectionHit> {
    const STATUS_MARKERS: &[&str] = &[
        "\"status\"",
        "'status'",
        "action: status",
        "action\":\"status",
    ];
    if view.has_tool("manage_task") && contains_any(&view.lower, STATUS_MARKERS) {
        state.consecutive_task_polls += 1;
        if state.consecutive_task_polls == 2 {
            return Some(view.hit(
                "premature-task-poll",
                format!(
                    "repeated manage_task(status) polling loop at step {}",
                    view.step.step_index
                ),
            ));
        }
        return None;
    }
    if !view.step.tool_names.is_empty() {
        state.consecutive_task_polls = 0;
    }
    None
}

fn check_cli_schema_mismatch(view: &StepView<'_>) -> Option<TranscriptDetectionHit> {
    const MISMATCH_MARKERS: &[&str] = &[
        "keyerror:",
        "jq: error",
        "cannot index",
        "null mismatch",
        "missing expected json key",
    ];
    let ok = view.lower.contains("2brain")
        && view.lower.contains("--json")
        && contains_any(&view.lower, MISMATCH_MARKERS);
    ok.then(|| {
        view.hit(
            "cli-json-schema-mismatch",
            format!(
                "JSON schema mismatch parsing `2brain --json` at step {}",
                view.step.step_index
            ),
        )
    })
}

fn check_cli_unknown_flag(view: &StepView<'_>) -> Option<TranscriptDetectionHit> {
    const FLAG_MARKERS: &[&str] = &[
        "unexpected argument",
        "unrecognized subcommand",
        "wasn't expected",
    ];
    let ok = view.lower.contains("2brain") && contains_any(&view.lower, FLAG_MARKERS);
    ok.then(|| {
        view.hit(
            "cli-unknown-flag",
            format!(
                "CLI unknown flag / clap exit-2 error at step {}",
                view.step.step_index
            ),
        )
    })
}

fn check_worktree_lock_leak(view: &StepView<'_>) -> Option<TranscriptDetectionHit> {
    const LOCK_MARKERS: &[&str] = &[
        "blocking waiting for file lock on build directory",
        "blocking waiting for file lock on package cache",
        ".cargo-lock",
    ];
    const WT_MARKERS: &[&str] = &["left behind", "uncleaned", "already checked out", "stale"];
    let wt_leak = view.lower.contains("worktree")
        && view.lower.contains("/tmp/")
        && contains_any(&view.lower, WT_MARKERS);
    let ok = wt_leak || contains_any(&view.lower, LOCK_MARKERS);
    ok.then(|| {
        view.hit(
            "worktree-or-cargo-lock-leak",
            format!(
                "worktree leak or cargo target-dir lock contention at step {}",
                view.step.step_index
            ),
        )
    })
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
        hits.extend(check_post_fmt_miss(&mut state, &view));
        hits.extend(check_clippy_burst(&mut state, &view));
        hits.extend(check_task_poll(&mut state, &view));
        hits.extend(check_cli_schema_mismatch(&view));
        hits.extend(check_cli_unknown_flag(&view));
        hits.extend(check_worktree_lock_leak(&view));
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
            c => out.push(c),
        }
    }
    out.push('"');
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
}
