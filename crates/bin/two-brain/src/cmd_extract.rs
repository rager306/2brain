//! Native Rust offline extractors (`Wave 45B`, replacing Python `extract_error_fixes.py` and
//! `extract_transcript_corrections.py`):
//! - `2brain extract error-fixes`: recurring error-signature extraction -> canonical `error-fix` JSONL
//! - `2brain extract transcript-corrections`: 6-detector AGY transcript scan -> `correction.open::tb-govern` drafts
//!
//! Security invariants: zero-TOCTOU `O_NOFOLLOW` single-FD reads (`MAX_EXTRACT_BYTES = 16 MiB`),
//! symlink-refusing directory walks, fail-closed JSONL parsing, and atomic `O_NOFOLLOW` writes.

use std::fs;
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand, ValueEnum};
use regex_automata::meta::Regex;
use rustix::fs::{AtFlags, FileType, statat};
use serde_json::{Map, Value, json};
use tb_cognition::{
    AggregatedTranscriptCorrection, DEFAULT_ERROR_FIX, DEFAULT_ERROR_ROOT_CAUSE,
    ERROR_FIX_EXTRACT_SCHEMA_VERSION, ErrorFixAtom, ExtractedErrorEvent, RejectedApproachCandidate,
    TRANSCRIPT_CORRECTIONS_SCHEMA_VERSION, TranscriptDetectionHit, TranscriptStepInput,
    aggregate_error_fix_atoms, aggregate_transcript_hits, extract_rejected_approaches,
    is_error_log_level, match_builtin_error_line, parse_iso_date_prefix,
    render_correction_markdown, scan_transcript_steps,
};
use tb_gardener::{SLEEP_DELTA_INPUT_SCHEMA, SleepDeltaInputLine, UNTRUSTED_EVIDENCE_FRAMING};

use crate::enrich::write_file_atomic_nofollow;
use crate::read_regular_file_to_string_nofollow;

const MAX_EXTRACT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_RULES_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Subcommand)]
pub(crate) enum ExtractCommand {
    /// Extract recurring normalized `error-fix` atoms from plain-text logs or JSONL files.
    ErrorFixes(ErrorFixesArgs),
    /// Scan AGY `transcript.jsonl` logs for 6 recurring friction signatures and emit `correction.open::tb-govern` drafts.
    TranscriptCorrections(TranscriptCorrectionsArgs),
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, ValueEnum)]
pub(crate) enum ExtractFormat {
    /// Legacy default output format (plain `error-fix` JSONL or `correction.open` Markdown drafts).
    #[default]
    Default,
    /// Canonical `2brain.sleep-delta-input/v1` JSONL stream ready for `2brain sleep run --delta`.
    #[value(name = "sleep-delta")]
    SleepDelta,
}

#[derive(Debug, Args)]
pub(crate) struct ErrorFixesArgs {
    /// Log or JSONL input file (repeatable).
    #[arg(long = "input", required = true)]
    input: Vec<PathBuf>,
    /// Optional JSON rules file overriding built-in rules.
    #[arg(long = "rules")]
    rules: Option<PathBuf>,
    /// Minimum recurrence count to emit an atom (default: 2).
    #[arg(long = "min-occurrences", default_value_t = 2)]
    min_occurrences: usize,
    /// Output format (`default` or `sleep-delta` for `2brain.sleep-delta-input/v1` JSONL).
    #[arg(long = "format", value_enum, default_value_t = ExtractFormat::Default)]
    format: ExtractFormat,
    /// Optional output path to write extracted JSONL (`O_NOFOLLOW` atomic write).
    #[arg(long = "output-jsonl")]
    output_jsonl: Option<PathBuf>,
    /// Optional JSON object of extra workspace schema fields merged into each JSONL record.
    #[arg(long = "extra-fields-json")]
    extra_fields_json: Option<String>,
    /// Emit machine-readable JSON (`2brain.extract-error-fixes/v1`).
    #[arg(long = "json")]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct TranscriptCorrectionsArgs {
    /// Optional positional path to a `transcript.jsonl` file or directory (alternative to `--transcript`).
    transcript_path: Option<PathBuf>,
    /// Path to a `transcript.jsonl` file or directory containing `**/transcript.jsonl` (repeatable).
    #[arg(long = "transcript")]
    transcript: Vec<PathBuf>,
    /// Output format (`default` or `sleep-delta` for `2brain.sleep-delta-input/v1` JSONL).
    #[arg(long = "format", value_enum, default_value_t = ExtractFormat::Default)]
    format: ExtractFormat,
    /// Optional output path to write `2brain.sleep-delta-input/v1` JSONL (`O_NOFOLLOW` atomic write).
    #[arg(long = "output-jsonl")]
    output_jsonl: Option<PathBuf>,
    /// Optional output directory to write `correction.open::tb-govern` Markdown drafts (omitted = dry-run).
    #[arg(long = "out-dir")]
    out_dir: Option<PathBuf>,
    /// Optional directory of existing `correction.*.md` notes for automatic `recurs` chaining.
    #[arg(long = "existing-dir")]
    existing_dir: Option<PathBuf>,
    /// Minimum recurrence count required to emit a correction draft (default: 2).
    #[arg(long = "min-occurrences", default_value_t = 2)]
    min_occurrences: usize,
    /// ISO-8601 creation date `YYYY-MM-DD` (default: `2026-01-01` fallback or today UTC).
    #[arg(long = "date")]
    created_date: Option<String>,
    /// Skip malformed JSONL lines instead of failing closed.
    #[arg(long = "skip-malformed")]
    skip_malformed: bool,
    /// Emit machine-readable JSON (`2brain.extract-transcript-corrections/v1`).
    #[arg(long = "json")]
    json: bool,
}

pub(crate) fn run_extract(cmd: ExtractCommand) {
    match cmd {
        ExtractCommand::ErrorFixes(args) => run_error_fixes(args),
        ExtractCommand::TranscriptCorrections(args) => run_transcript_corrections(args),
    }
}

struct CompiledRule {
    regex: Regex,
    component: String,
    symptom: Option<String>,
    root_cause: Option<String>,
    fix: Option<String>,
    tags: Vec<String>,
}

fn load_custom_rules(path: &Path) -> Result<Vec<CompiledRule>, String> {
    let raw = read_regular_file_to_string_nofollow(path, MAX_RULES_BYTES, "rules file")?;
    let parsed: Value =
        serde_json::from_str(&raw).map_err(|e| format!("malformed rules JSON: {e}"))?;
    let arr = parsed.as_array().filter(|a| !a.is_empty()).ok_or_else(|| {
        "rules file must contain a non-empty JSON array of rule objects".to_owned()
    })?;
    let mut out = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let obj = item
            .as_object()
            .ok_or_else(|| format!("rule[{idx}] must be a JSON object"))?;
        let pat = obj
            .get("pattern")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("rule[{idx}] must have string 'pattern'"))?;
        let regex =
            Regex::new(pat).map_err(|e| format!("rule[{idx}] invalid regex pattern: {e}"))?;
        out.push(CompiledRule {
            regex,
            component: opt_non_empty(obj, "component").unwrap_or_else(|| "service".to_owned()),
            symptom: opt_non_empty(obj, "symptom"),
            root_cause: opt_non_empty(obj, "root_cause"),
            fix: opt_non_empty(obj, "fix"),
            tags: parse_tags(obj.get("tags"), &["error-fix"]),
        });
    }
    Ok(out)
}

fn opt_non_empty(obj: &Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn parse_tags(raw: Option<&Value>, default_tags: &[&str]) -> Vec<String> {
    if let Some(arr) = raw.and_then(Value::as_array) {
        let cleaned: Vec<String> = arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        if !cleaned.is_empty() {
            return cleaned;
        }
    }
    default_tags.iter().map(|s| (*s).to_owned()).collect()
}

fn parse_jsonl_error_event(line: &str) -> Option<ExtractedErrorEvent> {
    let trimmed = line.trim();
    if !(trimmed.starts_with('{') && trimmed.ends_with('}')) {
        return None;
    }
    let obj = serde_json::from_str::<Value>(trimmed)
        .ok()?
        .as_object()?
        .clone();
    let has_sig =
        opt_non_empty(&obj, "error_signature").is_some() || opt_non_empty(&obj, "error").is_some();
    let level_err = obj
        .get("level")
        .or_else(|| obj.get("severity"))
        .and_then(Value::as_str)
        .is_some_and(is_error_log_level)
        && opt_non_empty(&obj, "message").is_some();
    if !has_sig && !level_err {
        return None;
    }
    let raw_signature = opt_non_empty(&obj, "error_signature")
        .or_else(|| opt_non_empty(&obj, "error"))
        .or_else(|| opt_non_empty(&obj, "message"))?;
    let occ = obj
        .get("occurrences")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .filter(|&n| n >= 1)
        .unwrap_or(1);
    Some(ExtractedErrorEvent {
        raw_signature,
        title: opt_non_empty(&obj, "title"),
        symptom: opt_non_empty(&obj, "symptom"),
        root_cause: opt_non_empty(&obj, "root_cause")
            .or_else(|| Some(DEFAULT_ERROR_ROOT_CAUSE.to_owned())),
        fix: opt_non_empty(&obj, "fix").or_else(|| Some(DEFAULT_ERROR_FIX.to_owned())),
        verification: opt_non_empty(&obj, "verification"),
        component: opt_non_empty(&obj, "component").unwrap_or_else(|| "runtime".to_owned()),
        occurrences: occ,
        tags: parse_tags(obj.get("tags"), &["error-fix"]),
    })
}

fn match_custom_rules(line: &str, rules: &[CompiledRule]) -> Option<ExtractedErrorEvent> {
    for rule in rules {
        let mut caps = rule.regex.create_captures();
        rule.regex.captures(line, &mut caps);
        let Some(full) = caps.get_match() else {
            continue;
        };
        let msg = caps
            .get_group_by_name("message")
            .map(|s| &line[s.start..s.end])
            .unwrap_or(&line[full.start()..full.end()])
            .trim();
        let code = caps
            .get_group_by_name("code")
            .map(|s| line[s.start..s.end].trim())
            .filter(|s| !s.is_empty());
        let component = caps
            .get_group_by_name("component")
            .map(|s| line[s.start..s.end].trim())
            .filter(|s| !s.is_empty())
            .unwrap_or(&rule.component)
            .to_owned();
        let raw_signature = match code {
            Some(c) => format!("{c}: {msg}"),
            None => msg.to_owned(),
        };
        return Some(ExtractedErrorEvent {
            raw_signature,
            title: None,
            symptom: rule.symptom.clone(),
            root_cause: rule
                .root_cause
                .clone()
                .or_else(|| Some("Recurring failure matched from logs".to_owned())),
            fix: rule
                .fix
                .clone()
                .or_else(|| Some("Document root cause and verified mitigation".to_owned())),
            verification: None,
            component,
            occurrences: 1,
            tags: rule.tags.clone(),
        });
    }
    None
}

fn parse_extra_fields(raw: Option<&str>) -> Result<Option<Map<String, Value>>, String> {
    let Some(text) = raw else {
        return Ok(None);
    };
    let val: Value =
        serde_json::from_str(text).map_err(|e| format!("invalid --extra-fields-json: {e}"))?;
    val.as_object()
        .cloned()
        .map(Some)
        .ok_or_else(|| "--extra-fields-json must decode to a JSON object".to_owned())
}

fn serialize_atoms_jsonl(atoms: &[ErrorFixAtom], extra: Option<&Map<String, Value>>) -> Vec<Value> {
    atoms
        .iter()
        .map(|atom| {
            let mut val = serde_json::to_value(atom).unwrap_or_else(|_| json!({}));
            if let (Some(obj), Some(ext)) = (val.as_object_mut(), extra) {
                merge_extra_fields(obj, ext);
            }
            val
        })
        .collect()
}

fn merge_extra_tags(obj: &mut Map<String, Value>, ext_tags: &[Value]) {
    let tags = obj
        .entry("tags")
        .or_insert_with(|| Value::Array(Vec::new()));
    let Some(arr) = tags.as_array_mut() else {
        return;
    };
    for s in ext_tags
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !arr.iter().any(|x| x.as_str() == Some(s)) {
            arr.push(Value::String(s.to_owned()));
        }
    }
}

fn merge_extra_fields(obj: &mut Map<String, Value>, extra: &Map<String, Value>) {
    for (k, v) in extra {
        if k == "tags"
            && let Some(ext_tags) = v.as_array()
        {
            merge_extra_tags(obj, ext_tags);
        } else {
            obj.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
}

fn parse_error_line(
    trimmed: &str,
    custom_rules: Option<&[CompiledRule]>,
) -> Option<ExtractedErrorEvent> {
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        return parse_jsonl_error_event(trimmed);
    }
    match custom_rules {
        Some(rules) => match_custom_rules(trimmed, rules),
        None => match_builtin_error_line(trimmed),
    }
}

fn collect_error_events(
    inputs: &[PathBuf],
    custom_rules: Option<&[CompiledRule]>,
) -> Result<Vec<ExtractedErrorEvent>, String> {
    let mut events = Vec::new();
    for path in inputs {
        let text = read_regular_file_to_string_nofollow(path, MAX_EXTRACT_BYTES, "input log")?;
        events.extend(
            text.lines()
                .filter_map(|line| parse_error_line(line.trim(), custom_rules)),
        );
    }
    Ok(events)
}

fn render_error_fixes_sleep_delta_jsonl(atoms: &[ErrorFixAtom]) -> String {
    let mut lines = Vec::with_capacity(atoms.len() + 1);
    lines.push(SleepDeltaInputLine::Meta {
        schema: SLEEP_DELTA_INPUT_SCHEMA.to_owned(),
        producer: "2brain-extract-error-fixes".to_owned(),
        workspace: None,
        ran_at: None,
        plugin_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        evidence_framing: Some(UNTRUSTED_EVIDENCE_FRAMING.to_owned()),
    });
    for atom in atoms {
        lines.push(SleepDeltaInputLine::ErrorFix {
            error_signature: atom.error_signature.clone(),
            root_cause: atom.root_cause.clone(),
            fix: atom.fix.clone(),
            title: Some(atom.title.clone()),
            symptom: Some(atom.symptom.clone()),
            component: Some(atom.component.clone()),
            occurrences: Some(atom.occurrences),
            citation: None,
        });
    }
    let mut body = String::new();
    for line in &lines {
        body.push_str(&serde_json::to_string(line).unwrap_or_default());
        body.push('\n');
    }
    body
}

fn render_transcript_corrections_sleep_delta_jsonl(
    aggs: &[AggregatedTranscriptCorrection],
    rejected: &[RejectedApproachCandidate],
    created_date: &str,
) -> String {
    let mut lines = vec![SleepDeltaInputLine::Meta {
        schema: SLEEP_DELTA_INPUT_SCHEMA.to_owned(),
        producer: "2brain-extract-transcript-corrections".to_owned(),
        workspace: None,
        ran_at: Some(created_date.to_owned()),
        plugin_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        evidence_framing: Some(UNTRUSTED_EVIDENCE_FRAMING.to_owned()),
    }];
    for agg in aggs {
        lines.push(SleepDeltaInputLine::Finding {
            id: format!("corr-{}", agg.spec.slug),
            finding_type: agg.spec.slug.to_owned(),
            detail: agg.spec.tldr.to_owned(),
            mode: Some("transcript".to_owned()),
            file: None,
            line: None,
            situation: Some(agg.spec.what_they_wanted.to_owned()),
            path_globs: Vec::new(),
        });
        for hit in &agg.hits {
            let content = if hit.evidence.trim().is_empty() {
                agg.spec.tldr.to_owned()
            } else {
                hit.evidence.clone()
            };
            lines.push(SleepDeltaInputLine::Delta {
                role: "transcript".to_owned(),
                content,
                citation: format!("{}:{}", hit.transcript, hit.step_index),
                ts: None,
                citations: Vec::new(),
            });
        }
    }
    for cand in rejected {
        lines.push(SleepDeltaInputLine::Delta {
            role: "rejected_approach".to_owned(),
            content: format!("{} — {}", cand.approach, cand.rationale),
            citation: cand.citation.clone(),
            ts: Some(
                cand.timestamp
                    .clone()
                    .unwrap_or_else(|| created_date.to_owned()),
            ),
            citations: Vec::new(),
        });
    }
    let mut body = String::new();
    for line in &lines {
        body.push_str(&serde_json::to_string(line).unwrap_or_default());
        body.push('\n');
    }
    body
}

fn validate_sleep_delta_cli_flags(
    format: ExtractFormat,
    as_json: bool,
    output_jsonl: Option<&Path>,
    reject_default_output_jsonl: bool,
) -> Result<(), String> {
    match format {
        ExtractFormat::Default if reject_default_output_jsonl && output_jsonl.is_some() => {
            Err("--output-jsonl requires --format sleep-delta".to_owned())
        }
        ExtractFormat::SleepDelta if as_json && output_jsonl.is_none() => {
            Err("--format sleep-delta with --json requires --output-jsonl <path>".to_owned())
        }
        _ => Ok(()),
    }
}

fn write_or_print_jsonl(
    out_path: Option<&Path>,
    body: &str,
    print_stdout_if_no_path: bool,
) -> Result<bool, String> {
    if let Some(p) = out_path {
        write_file_atomic_nofollow(p, body.as_bytes())
            .map_err(|e| format!("failed to write '{}': {e}", p.display()))?;
        return Ok(false);
    }
    if print_stdout_if_no_path {
        print!("{body}");
        return Ok(true);
    }
    Ok(false)
}

fn run_error_fixes(args: ErrorFixesArgs) {
    if args.min_occurrences < 1 {
        eprintln!("error: --min-occurrences must be >= 1");
        std::process::exit(2);
    }
    if let Err(e) =
        validate_sleep_delta_cli_flags(args.format, args.json, args.output_jsonl.as_deref(), false)
    {
        eprintln!("error: {e}");
        std::process::exit(2);
    }
    let custom_rules = args.rules.as_deref().map(|p| {
        load_custom_rules(p).unwrap_or_else(|e| {
            eprintln!("error: {e}");
            std::process::exit(2);
        })
    });
    let extra = parse_extra_fields(args.extra_fields_json.as_deref()).unwrap_or_else(|e| {
        eprintln!("error: {e}");
        std::process::exit(2);
    });
    let events = collect_error_events(&args.input, custom_rules.as_deref()).unwrap_or_else(|e| {
        eprintln!("error: {e}");
        std::process::exit(2);
    });
    let atoms = aggregate_error_fix_atoms(&events, args.min_occurrences);
    let rendered = serialize_atoms_jsonl(&atoms, extra.as_ref());

    let jsonl_body = match args.format {
        ExtractFormat::SleepDelta => render_error_fixes_sleep_delta_jsonl(&atoms),
        ExtractFormat::Default => rendered
            .iter()
            .map(|r| format!("{}\n", serde_json::to_string(r).unwrap_or_default()))
            .collect(),
    };
    let stdout_only = args.format == ExtractFormat::SleepDelta && !args.json;
    match write_or_print_jsonl(args.output_jsonl.as_deref(), &jsonl_body, stdout_only) {
        Ok(true) => return,
        Ok(false) => {}
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    }
    emit_error_fixes_output(&args, &rendered);
}

fn emit_error_fixes_output(args: &ErrorFixesArgs, rendered: &[Value]) {
    if args.json {
        let payload = json!({
            "schema_version": ERROR_FIX_EXTRACT_SCHEMA_VERSION,
            "inputs_count": args.input.len(),
            "min_occurrences": args.min_occurrences,
            "atoms_count": rendered.len(),
            "output_jsonl": args.output_jsonl.as_ref().map(|p| p.display().to_string()),
            "atoms": rendered,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).expect("json serialization")
        );
    } else {
        println!(
            "[error-fix] extracted {} recurring atom(s) from {} input(s)",
            rendered.len(),
            args.input.len()
        );
    }
}

// ── Transcript Corrections CLI ──────────────────────────────────────────────

fn today_iso_utc() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let days = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() / 86_400) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097).cast_unsigned();
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}")
}

fn resolve_transcript_inputs(args: &TranscriptCorrectionsArgs) -> Result<Vec<PathBuf>, String> {
    if args.transcript_path.is_some() && !args.transcript.is_empty() {
        return Err("cannot specify both positional transcript_path and --transcript".to_owned());
    }
    if let Some(ref p) = args.transcript_path {
        if p.as_os_str().is_empty() {
            return Err("transcript path must not be empty".to_owned());
        }
        return Ok(vec![p.clone()]);
    }
    if !args.transcript.is_empty() {
        return Ok(args.transcript.clone());
    }
    Err("provide a positional transcript_path or at least one --transcript path".to_owned())
}

fn collect_transcript_files(roots: &[PathBuf]) -> Result<Vec<(String, PathBuf)>, String> {
    let mut files = Vec::new();
    for root in roots {
        let st = statat(rustix::fs::CWD, root, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|e| format!("cannot inspect transcript path '{}': {e}", root.display()))?;
        match FileType::from_raw_mode(st.st_mode) {
            FileType::Symlink => {
                return Err(format!(
                    "refusing symlink transcript path: {}",
                    root.display()
                ));
            }
            FileType::RegularFile => {
                let label = regular_file_label(root);
                files.push((label, root.clone()));
            }
            FileType::Directory => {
                walk_transcript_dir(root, root, &mut files)?;
            }
            _ => {
                return Err(format!(
                    "transcript path is neither regular file nor directory: {}",
                    root.display()
                ));
            }
        }
    }
    if files.is_empty() {
        return Err("no transcript.jsonl files found in provided transcript paths".to_owned());
    }
    Ok(files)
}

fn regular_file_label(path: &Path) -> String {
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("transcript.jsonl");
    match path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
    {
        Some(parent) if !parent.is_empty() => format!("{parent}/{fname}"),
        _ => fname.to_owned(),
    }
}

fn walk_transcript_dir(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), String> {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| format!("cannot read directory '{}': {e}", dir.display()))?
        .filter_map(|e| e.ok().map(|de| de.path()))
        .collect();
    entries.sort();
    for entry in entries {
        let st = statat(rustix::fs::CWD, &entry, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|e| format!("cannot inspect '{}': {e}", entry.display()))?;
        match FileType::from_raw_mode(st.st_mode) {
            FileType::Symlink => {
                return Err(format!(
                    "refusing symlink inside transcript tree: {}",
                    entry.display()
                ));
            }
            FileType::Directory => walk_transcript_dir(root, &entry, out)?,
            FileType::RegularFile
                if entry.file_name().and_then(|n| n.to_str()) == Some("transcript.jsonl") =>
            {
                let rel = entry
                    .strip_prefix(root)
                    .unwrap_or(&entry)
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push((rel, entry));
            }
            _ => {}
        }
    }
    Ok(())
}

fn parse_transcript_line(
    path: &Path,
    lineno: usize,
    trimmed: &str,
    skip_malformed: bool,
) -> Result<Option<Map<String, Value>>, String> {
    if trimmed.is_empty() {
        return Ok(None);
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(map)) => Ok(Some(map)),
        Ok(_) if skip_malformed => Ok(None),
        Err(_) if skip_malformed => Ok(None),
        Ok(_) => Err(format!(
            "non-object JSONL record at {}:{lineno}",
            path.display()
        )),
        Err(err) => Err(format!(
            "malformed JSONL at {}:{lineno}: {err}",
            path.display()
        )),
    }
}

fn parse_transcript_file(
    path: &Path,
    skip_malformed: bool,
) -> Result<Vec<TranscriptStepInput>, String> {
    let raw = read_regular_file_to_string_nofollow(path, MAX_EXTRACT_BYTES, "transcript")?;
    let mut steps = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        if let Some(obj) = parse_transcript_line(path, idx + 1, line.trim(), skip_malformed)? {
            steps.push(transcript_obj_to_step(&obj, steps.len()));
        }
    }
    Ok(steps)
}

fn push_json_field(val: &Value, parts: &mut Vec<String>) {
    if let Some(s) = val.as_str() {
        if !s.is_empty() {
            parts.push(s.to_owned());
        }
    } else if matches!(val, Value::Array(_) | Value::Object(_)) {
        parts.push(val.to_string());
    }
}

fn transcript_obj_to_step(obj: &Map<String, Value>, fallback_idx: usize) -> TranscriptStepInput {
    let step_index = obj
        .get("step_index")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(fallback_idx);
    let status = obj
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let mut parts = Vec::new();
    for key in ["type", "status", "source", "content", "error", "message"] {
        if let Some(val) = obj.get(key) {
            push_json_field(val, &mut parts);
        }
    }
    let mut tool_names = Vec::new();
    if let Some(tc) = obj.get("tool_calls") {
        collect_tool_calls(tc, &mut parts, &mut tool_names);
    }
    TranscriptStepInput {
        step_index,
        status,
        text: parts.join("\n"),
        tool_names,
    }
}

fn collect_tool_calls(tc: &Value, parts: &mut Vec<String>, names: &mut Vec<String>) {
    if let Some(arr) = tc.as_array() {
        for item in arr {
            parts.push(item.to_string());
            if let Some(name) = item
                .get("name")
                .or_else(|| item.get("tool"))
                .and_then(Value::as_str)
            {
                names.push(name.to_owned());
            }
        }
    } else if tc.is_object() {
        parts.push(tc.to_string());
    }
}

fn load_existing_correction_notes(dir: Option<&Path>) -> Result<Vec<(String, String)>, String> {
    let Some(dir) = dir else {
        return Ok(Vec::new());
    };
    let Ok(st) = statat(rustix::fs::CWD, dir, AtFlags::SYMLINK_NOFOLLOW) else {
        return Ok(Vec::new());
    };
    if FileType::from_raw_mode(st.st_mode) != FileType::Directory {
        return Err(format!(
            "refusing non-directory or symlink --existing-dir: {}",
            dir.display()
        ));
    }
    let mut notes = Vec::new();
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| format!("cannot read --existing-dir '{}': {e}", dir.display()))?
        .filter_map(|e| e.ok().map(|de| de.path()))
        .collect();
    entries.sort();
    for path in entries {
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let Ok(body) =
            read_regular_file_to_string_nofollow(&path, MAX_EXTRACT_BYTES, "existing correction")
        else {
            continue;
        };
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            notes.push((stem.to_owned(), body));
        }
    }
    Ok(notes)
}

fn resolve_created_date(raw: Option<&str>) -> Result<String, String> {
    let Some(s) = raw else {
        return Ok(today_iso_utc());
    };
    match parse_iso_date_prefix(s) {
        Some(valid) if s.len() == 10 => Ok(valid.to_owned()),
        _ => Err(format!(
            "invalid --date '{s}' (expected calendar YYYY-MM-DD)"
        )),
    }
}

fn run_transcript_corrections(args: TranscriptCorrectionsArgs) {
    if args.min_occurrences < 1 {
        eprintln!("error: --min-occurrences must be >= 1");
        std::process::exit(2);
    }
    if let Err(e) =
        validate_sleep_delta_cli_flags(args.format, args.json, args.output_jsonl.as_deref(), true)
    {
        eprintln!("error: {e}");
        std::process::exit(2);
    }
    let roots = resolve_transcript_inputs(&args).unwrap_or_else(|e| {
        eprintln!("error: {e}");
        std::process::exit(2);
    });
    let created_date = resolve_created_date(args.created_date.as_deref()).unwrap_or_else(|e| {
        eprintln!("error: {e}");
        std::process::exit(2);
    });
    let files = collect_transcript_files(&roots).unwrap_or_else(|e| {
        eprintln!("error: {e}");
        std::process::exit(1);
    });
    let mut all_hits: Vec<TranscriptDetectionHit> = Vec::new();
    let mut all_rejected: Vec<RejectedApproachCandidate> = Vec::new();
    for (label, fpath) in &files {
        let steps = parse_transcript_file(fpath, args.skip_malformed).unwrap_or_else(|e| {
            eprintln!("error: {e}");
            std::process::exit(1);
        });
        all_hits.extend(scan_transcript_steps(label, &steps));
        all_rejected.extend(extract_rejected_approaches(label, &steps));
    }
    let existing =
        load_existing_correction_notes(args.existing_dir.as_deref()).unwrap_or_else(|e| {
            eprintln!("error: {e}");
            std::process::exit(1);
        });
    let aggs = aggregate_transcript_hits(all_hits, args.min_occurrences, &existing);
    let written = write_correction_drafts(args.out_dir.as_deref(), &aggs, &created_date)
        .unwrap_or_else(|e| {
            eprintln!("error: {e}");
            std::process::exit(1);
        });
    if args.format == ExtractFormat::SleepDelta {
        let jsonl =
            render_transcript_corrections_sleep_delta_jsonl(&aggs, &all_rejected, &created_date);
        match write_or_print_jsonl(args.output_jsonl.as_deref(), &jsonl, !args.json) {
            Ok(true) => return,
            Ok(false) => {}
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        }
    }
    emit_transcript_output(&args, &created_date, &aggs, &written);
}

fn write_correction_drafts(
    out_dir: Option<&Path>,
    aggs: &[AggregatedTranscriptCorrection],
    created_date: &str,
) -> Result<Vec<String>, String> {
    let Some(dir) = out_dir else {
        return Ok(Vec::new());
    };
    let mut written = Vec::with_capacity(aggs.len());
    for agg in aggs {
        let out_path = dir.join(format!("correction-{created_date}-{}.md", agg.spec.slug));
        let md = render_correction_markdown(agg, created_date);
        write_file_atomic_nofollow(&out_path, md.as_bytes())?;
        written.push(out_path.display().to_string());
    }
    Ok(written)
}

fn emit_transcript_output(
    args: &TranscriptCorrectionsArgs,
    created_date: &str,
    aggs: &[AggregatedTranscriptCorrection],
    written: &[String],
) {
    if args.json {
        let detections: Vec<Value> = aggs
            .iter()
            .map(|a| {
                json!({
                    "detector": a.spec.slug,
                    "occurrences": a.hits.len(),
                    "recurs": a.recurs_slugs,
                    "tldr": a.spec.tldr,
                })
            })
            .collect();
        let payload = json!({
            "schema_version": TRANSCRIPT_CORRECTIONS_SCHEMA_VERSION,
            "dry_run": args.out_dir.is_none(),
            "date": created_date,
            "min_occurrences": args.min_occurrences,
            "detections": detections,
            "written_files": written,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).expect("json serialization")
        );
    } else {
        let mode = if args.out_dir.is_none() {
            "dry-run".to_owned()
        } else {
            format!("wrote {} file(s)", written.len())
        };
        println!(
            "extract transcript-corrections ({mode}): {} recurring signature(s)",
            aggs.len()
        );
        for agg in aggs {
            println!("  - {}: {} hit(s)", agg.spec.slug, agg.hits.len());
        }
    }
}
