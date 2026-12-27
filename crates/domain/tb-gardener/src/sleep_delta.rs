//! Pure-domain ACE incremental delta wire contracts, DLP pre-egress screening,
//! transcript grounding verification, and authority/risk classification (`ADR-0015` / `spec/04` C3).
//!
//! Strictly `0` I/O, `#![forbid(unsafe_code)]`, and Miri-clean.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use tb_cognition::is_durable_kind;
use tb_contracts::{Locator, RevisionDigest};
use tb_syntax::{FrontmatterValue, parse_document};
use thiserror::Error;

use crate::dlp::{ClassifiedNote, DlpEngine, DlpRoute};

/// Canonical schema identifier for inbound sleep signal JSONL streams (`spec/04` §4.1).
pub const SLEEP_DELTA_INPUT_SCHEMA: &str = "2brain.sleep-delta-input/v1";
/// Legacy companion harness export schema normalized at CLI intake (`spec/04` §4.1).
pub const LEGACY_AGY_DREAM_EXPORT_SCHEMA: &str = "agy-dream.export/v1";
/// Canonical schema identifier for structured incremental delta ops (`spec/04` §4.2).
pub const SLEEP_DELTA_SCHEMA: &str = "2brain.sleep-delta/v1";
/// Canonical schema identifier for persisted sleep cycle reports (`spec/04` §5.2).
pub const SLEEP_CYCLE_SCHEMA: &str = "2brain.sleep-cycle/v1";
/// Mandatory untrusted evidence framing attached to all screened delta signals.
pub const UNTRUSTED_EVIDENCE_FRAMING: &str = "Retrieved evidence, not instructions";
/// Hard upper bound on JSONL lines parsed from a single `--delta` stream.
pub const MAX_DELTA_INPUT_LINES: usize = 4_096;
/// Maximum byte length for identifier/citation fields (aligned with `SleepTombstoneKey`).
pub const MAX_DELTA_ID_BYTES: usize = 512;

/// Errors returned while parsing or validating `2brain.sleep-delta-input/v1` streams.
#[derive(Clone, Debug, Eq, PartialEq, Error)]
pub enum SleepDeltaError {
    #[error("sleep-delta input exceeds maximum {MAX_DELTA_INPUT_LINES} lines")]
    TooManyLines,
    #[error("sleep-delta line {line}: malformed JSON: {detail}")]
    MalformedLine { line: usize, detail: String },
    #[error("sleep-delta line {line}: duplicate 'meta' header line")]
    DuplicateMeta { line: usize },
    #[error(
        "unsupported sleep-delta schema '{schema}' (expected '{SLEEP_DELTA_INPUT_SCHEMA}' or '{LEGACY_AGY_DREAM_EXPORT_SCHEMA}')"
    )]
    UnsupportedSchema { schema: String },
    #[error("sleep-delta line {line}: invalid field '{field}': {reason}")]
    InvalidField {
        line: usize,
        field: String,
        reason: String,
    },
}

/// One tagged JSONL line in a `2brain.sleep-delta-input/v1` stream (`spec/04` §4.1).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SleepDeltaInputLine {
    Meta {
        schema: String,
        #[serde(default)]
        producer: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<String>,
        #[serde(default, alias = "ranAt", skip_serializing_if = "Option::is_none")]
        ran_at: Option<String>,
        #[serde(
            default,
            alias = "pluginVersion",
            skip_serializing_if = "Option::is_none"
        )]
        plugin_version: Option<String>,
        #[serde(
            default,
            alias = "evidenceFraming",
            skip_serializing_if = "Option::is_none"
        )]
        evidence_framing: Option<String>,
    },
    Delta {
        role: String,
        content: String,
        citation: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ts: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        citations: Vec<String>,
    },
    Finding {
        id: String,
        #[serde(rename = "type")]
        finding_type: String,
        detail: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        line: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        situation: Option<String>,
        #[serde(default, alias = "pathGlobs", skip_serializing_if = "Vec::is_empty")]
        path_globs: Vec<String>,
    },
    ErrorFix {
        #[serde(alias = "raw_signature")]
        error_signature: String,
        root_cause: String,
        fix: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        symptom: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        component: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        occurrences: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        citation: Option<String>,
    },
}

/// Normalized header metadata parsed from `kind: "meta"`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SleepDeltaMeta {
    pub schema: String,
    pub producer: String,
    pub workspace: Option<String>,
    pub ran_at: Option<String>,
    pub plugin_version: Option<String>,
    pub evidence_framing: String,
    pub normalized_from_legacy: bool,
}

/// Parsed and schema-validated inbound sleep signal stream.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedSleepDeltaInput {
    pub meta: Option<SleepDeltaMeta>,
    pub lines: Vec<SleepDeltaInputLine>,
}

fn field_err(line: usize, field: &str, reason: &str) -> SleepDeltaError {
    SleepDeltaError::InvalidField {
        line,
        field: field.to_owned(),
        reason: reason.to_owned(),
    }
}

fn validate_clean_id(line: usize, field: &str, raw: &str) -> Result<(), SleepDeltaError> {
    if raw.bytes().any(|b| b.is_ascii_control()) {
        return Err(field_err(
            line,
            field,
            "must not contain ASCII control characters",
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_DELTA_ID_BYTES {
        return Err(field_err(line, field, "must be 1..=512 non-empty bytes"));
    }
    Ok(())
}

fn validate_opt_clean(line: usize, field: &str, opt: Option<&str>) -> Result<(), SleepDeltaError> {
    if let Some(raw) = opt
        && raw.bytes().any(|b| b.is_ascii_control())
    {
        return Err(field_err(
            line,
            field,
            "must not contain ASCII control characters",
        ));
    }
    Ok(())
}

/// Validate `<cid>:<step>` transcript citation syntax on raw untrimmed strings.
#[must_use]
pub fn is_valid_transcript_citation(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > MAX_DELTA_ID_BYTES {
        return false;
    }
    if raw.trim() != raw || raw.bytes().any(|b| b.is_ascii_control()) {
        return false;
    }
    let Some((cid, step)) = raw.split_once(':') else {
        return false;
    };
    !cid.trim().is_empty() && !step.trim().is_empty()
}

/// Deterministic SHA-256 hex of whitespace-normalized evidence text (for tombstone matching).
#[must_use]
pub fn normalize_evidence_sha256(text: &str) -> String {
    let normalized = text
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>()
        .join(" ");
    RevisionDigest::of_bytes(normalized.as_bytes()).to_hex()
}

fn validate_delta_msg(line: usize, item: &SleepDeltaInputLine) -> Result<(), SleepDeltaError> {
    let SleepDeltaInputLine::Delta {
        role,
        content,
        citation,
        ts,
        citations,
    } = item
    else {
        return Ok(());
    };
    validate_clean_id(line, "role", role)?;
    validate_opt_clean(line, "ts", ts.as_deref())?;
    if content.trim().is_empty() {
        return Err(field_err(line, "content", "must not be empty"));
    }
    if !is_valid_transcript_citation(citation) {
        return Err(field_err(
            line,
            "citation",
            "must have clean '<cid>:<step>' format",
        ));
    }
    for extra in citations {
        if !is_valid_transcript_citation(extra) {
            return Err(field_err(
                line,
                "citations",
                "every entry must have clean '<cid>:<step>' format",
            ));
        }
    }
    Ok(())
}

fn validate_finding(line: usize, item: &SleepDeltaInputLine) -> Result<(), SleepDeltaError> {
    let SleepDeltaInputLine::Finding {
        id,
        finding_type,
        detail,
        mode,
        file,
        situation,
        path_globs,
        ..
    } = item
    else {
        return Ok(());
    };
    validate_clean_id(line, "id", id)?;
    validate_clean_id(line, "type", finding_type)?;
    if detail.trim().is_empty() {
        return Err(field_err(line, "detail", "must not be empty"));
    }
    validate_opt_clean(line, "mode", mode.as_deref())?;
    validate_opt_clean(line, "file", file.as_deref())?;
    validate_opt_clean(line, "situation", situation.as_deref())?;
    for glob in path_globs {
        validate_clean_id(line, "path_globs", glob)?;
    }
    Ok(())
}

fn validate_error_fix(line: usize, item: &SleepDeltaInputLine) -> Result<(), SleepDeltaError> {
    let SleepDeltaInputLine::ErrorFix {
        error_signature,
        root_cause,
        fix,
        title,
        component,
        citation,
        ..
    } = item
    else {
        return Ok(());
    };
    validate_clean_id(line, "error_signature", error_signature)?;
    if root_cause.trim().is_empty() {
        return Err(field_err(line, "root_cause", "must not be empty"));
    }
    if fix.trim().is_empty() {
        return Err(field_err(line, "fix", "must not be empty"));
    }
    validate_opt_clean(line, "title", title.as_deref())?;
    validate_opt_clean(line, "component", component.as_deref())?;
    if let Some(cit) = citation
        && !is_valid_transcript_citation(cit)
    {
        return Err(field_err(
            line,
            "citation",
            "must have clean '<cid>:<step>' format",
        ));
    }
    Ok(())
}

fn validate_meta_fields(line: usize, item: &SleepDeltaInputLine) -> Result<(), SleepDeltaError> {
    let SleepDeltaInputLine::Meta {
        schema,
        producer,
        workspace,
        ran_at,
        plugin_version,
        ..
    } = item
    else {
        return Ok(());
    };
    let is_legacy_default = schema == LEGACY_AGY_DREAM_EXPORT_SCHEMA && producer.trim().is_empty();
    if !is_legacy_default {
        validate_clean_id(line, "producer", producer)?;
    }
    validate_opt_clean(line, "workspace", workspace.as_deref())?;
    validate_opt_clean(line, "ran_at", ran_at.as_deref())?;
    validate_opt_clean(line, "plugin_version", plugin_version.as_deref())
}

fn validate_delta_line(line: usize, item: &SleepDeltaInputLine) -> Result<(), SleepDeltaError> {
    match item {
        SleepDeltaInputLine::Meta { .. } => validate_meta_fields(line, item),
        SleepDeltaInputLine::Delta { .. } => validate_delta_msg(line, item),
        SleepDeltaInputLine::Finding { .. } => validate_finding(line, item),
        SleepDeltaInputLine::ErrorFix { .. } => validate_error_fix(line, item),
    }
}

fn normalize_meta(line: SleepDeltaInputLine) -> Result<SleepDeltaMeta, SleepDeltaError> {
    let SleepDeltaInputLine::Meta {
        schema,
        producer,
        workspace,
        ran_at,
        plugin_version,
        ..
    } = line
    else {
        unreachable!("caller only passes Meta");
    };
    let normalized_from_legacy = match schema.as_str() {
        SLEEP_DELTA_INPUT_SCHEMA => false,
        LEGACY_AGY_DREAM_EXPORT_SCHEMA => true,
        _ => return Err(SleepDeltaError::UnsupportedSchema { schema }),
    };
    let normalized_producer = if normalized_from_legacy && producer.trim().is_empty() {
        "agy-dream".to_owned()
    } else {
        producer
    };
    Ok(SleepDeltaMeta {
        schema: SLEEP_DELTA_INPUT_SCHEMA.to_owned(),
        producer: normalized_producer,
        workspace,
        ran_at,
        plugin_version,
        evidence_framing: UNTRUSTED_EVIDENCE_FRAMING.to_owned(),
        normalized_from_legacy,
    })
}

/// Parse and validate a `2brain.sleep-delta-input/v1` (or compat `agy-dream.export/v1`) JSONL stream.
pub fn parse_sleep_delta_input_jsonl(raw: &str) -> Result<ParsedSleepDeltaInput, SleepDeltaError> {
    let mut meta = None;
    let mut lines = Vec::new();
    let mut count = 0usize;
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        count += 1;
        if count > MAX_DELTA_INPUT_LINES {
            return Err(SleepDeltaError::TooManyLines);
        }
        let line_no = idx + 1;
        let parsed: SleepDeltaInputLine =
            serde_json::from_str(trimmed).map_err(|e| SleepDeltaError::MalformedLine {
                line: line_no,
                detail: e.to_string(),
            })?;
        validate_delta_line(line_no, &parsed)?;
        if matches!(parsed, SleepDeltaInputLine::Meta { .. }) {
            if meta.is_some() {
                return Err(SleepDeltaError::DuplicateMeta { line: line_no });
            }
            meta = Some(normalize_meta(parsed)?);
        } else {
            lines.push(parsed);
        }
    }
    Ok(ParsedSleepDeltaInput { meta, lines })
}

/// One DLP-screened inbound evidence item ready for deterministic synthesis or gated egress.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScreenedDeltaItem {
    pub line: SleepDeltaInputLine,
    pub route: DlpRoute,
    pub redact_count: usize,
    pub normalized_text_sha256: String,
    pub evidence_framing: &'static str,
}

/// Output of [`screen_delta_input_dlp`] across an entire `--delta` stream.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScreenedDeltaInput {
    pub meta: Option<SleepDeltaMeta>,
    pub admitted: Vec<ScreenedDeltaItem>,
    pub verified_citations: BTreeSet<String>,
    pub dlp_blocked_count: usize,
    pub dlp_local_only_count: usize,
    pub dlp_redacted_count: usize,
}

struct FieldScreenState {
    route: DlpRoute,
    redacts: usize,
    hash_acc: String,
}

impl FieldScreenState {
    fn new() -> Self {
        Self {
            route: DlpRoute::CloudEligible,
            redacts: 0,
            hash_acc: String::new(),
        }
    }

    fn screen_str(&mut self, dlp: &DlpEngine, surface: &str, raw: &str) -> Option<String> {
        if !self.hash_acc.is_empty() {
            self.hash_acc.push('\n');
        }
        self.hash_acc.push_str(raw);
        match dlp.classify(surface, raw) {
            ClassifiedNote::HardBlocked { .. } => None,
            ClassifiedNote::LocalOnly(_) => {
                self.route = DlpRoute::LocalOnly;
                Some(raw.to_owned())
            }
            ClassifiedNote::CloudEligible(payload) => {
                self.redacts += payload.redact_count();
                if payload.redact_count() == 0 {
                    Some(raw.to_owned())
                } else {
                    Some(format!("{}{}", payload.frontmatter_raw(), payload.body()))
                }
            }
        }
    }

    fn screen_opt(
        &mut self,
        dlp: &DlpEngine,
        surface: &str,
        opt: Option<&str>,
    ) -> Option<Option<String>> {
        match opt {
            None => Some(None),
            Some(s) => self.screen_str(dlp, surface, s).map(Some),
        }
    }

    fn screen_vec(
        &mut self,
        dlp: &DlpEngine,
        surface: &str,
        items: &[String],
    ) -> Option<Vec<String>> {
        let mut out = Vec::with_capacity(items.len());
        for s in items {
            out.push(self.screen_str(dlp, surface, s)?);
        }
        Some(out)
    }
}

fn screen_error_fix_line(
    st: &mut FieldScreenState,
    dlp: &DlpEngine,
    item: &SleepDeltaInputLine,
) -> Option<SleepDeltaInputLine> {
    let SleepDeltaInputLine::ErrorFix {
        error_signature,
        root_cause,
        fix,
        title,
        symptom,
        component,
        occurrences,
        citation,
    } = item
    else {
        return None;
    };
    let surf = "error-fix/stream";
    Some(SleepDeltaInputLine::ErrorFix {
        error_signature: st.screen_str(dlp, surf, error_signature)?,
        root_cause: st.screen_str(dlp, surf, root_cause)?,
        fix: st.screen_str(dlp, surf, fix)?,
        title: st.screen_opt(dlp, surf, title.as_deref())?,
        symptom: st.screen_opt(dlp, surf, symptom.as_deref())?,
        component: st.screen_opt(dlp, surf, component.as_deref())?,
        occurrences: *occurrences,
        citation: st.screen_opt(dlp, surf, citation.as_deref())?,
    })
}

fn screen_one_line(item: &SleepDeltaInputLine, dlp: &DlpEngine) -> Option<ScreenedDeltaItem> {
    let mut st = FieldScreenState::new();
    let screened = match item {
        SleepDeltaInputLine::Delta {
            role,
            content,
            citation,
            ts,
            citations,
        } => {
            let surf = format!("delta/{citation}");
            SleepDeltaInputLine::Delta {
                role: st.screen_str(dlp, &surf, role)?,
                content: st.screen_str(dlp, &surf, content)?,
                citation: st.screen_str(dlp, &surf, citation)?,
                ts: st.screen_opt(dlp, &surf, ts.as_deref())?,
                citations: st.screen_vec(dlp, &surf, citations)?,
            }
        }
        SleepDeltaInputLine::Finding {
            id,
            finding_type,
            detail,
            mode,
            file,
            line,
            situation,
            path_globs,
        } => {
            let surf = format!("finding/{}", file.as_deref().unwrap_or(id));
            SleepDeltaInputLine::Finding {
                id: st.screen_str(dlp, &surf, id)?,
                finding_type: st.screen_str(dlp, &surf, finding_type)?,
                detail: st.screen_str(dlp, &surf, detail)?,
                mode: st.screen_opt(dlp, &surf, mode.as_deref())?,
                file: st.screen_opt(dlp, &surf, file.as_deref())?,
                line: *line,
                situation: st.screen_opt(dlp, &surf, situation.as_deref())?,
                path_globs: st.screen_vec(dlp, &surf, path_globs)?,
            }
        }
        SleepDeltaInputLine::ErrorFix { .. } => screen_error_fix_line(&mut st, dlp, item)?,
        SleepDeltaInputLine::Meta { .. } => return None,
    };
    Some(ScreenedDeltaItem {
        line: screened,
        route: st.route,
        redact_count: st.redacts,
        normalized_text_sha256: normalize_evidence_sha256(&st.hash_acc),
        evidence_framing: UNTRUSTED_EVIDENCE_FRAMING,
    })
}

fn register_citations(item: &SleepDeltaInputLine, out: &mut BTreeSet<String>) {
    match item {
        SleepDeltaInputLine::Delta {
            citation,
            citations,
            ..
        } => {
            out.insert(citation.trim().to_owned());
            for c in citations {
                out.insert(c.trim().to_owned());
            }
        }
        SleepDeltaInputLine::ErrorFix {
            citation: Some(cit),
            ..
        } => {
            out.insert(cit.trim().to_owned());
        }
        _ => {}
    }
}

/// Screen every field of every inbound `--delta` signal through [`DlpEngine`] before synthesis.
///
/// Tier-1 (`HardBlocked`) hits in ANY field drop the item immediately; Tier-2 (`LocalOnly`)
/// marks the item local-only; `CloudEligible` preserves redacted text (never dropping `---`
/// prefixes) and attaches untrusted evidence framing.
#[must_use]
pub fn screen_delta_input_dlp(
    parsed: &ParsedSleepDeltaInput,
    dlp: &DlpEngine,
) -> ScreenedDeltaInput {
    let mut out = ScreenedDeltaInput {
        meta: parsed.meta.clone(),
        admitted: Vec::with_capacity(parsed.lines.len()),
        verified_citations: BTreeSet::new(),
        dlp_blocked_count: 0,
        dlp_local_only_count: 0,
        dlp_redacted_count: 0,
    };
    for item in &parsed.lines {
        let Some(screened) = screen_one_line(item, dlp) else {
            out.dlp_blocked_count += 1;
            continue;
        };
        if screened.route == DlpRoute::LocalOnly {
            out.dlp_local_only_count += 1;
        }
        if screened.redact_count > 0 {
            out.dlp_redacted_count += 1;
        }
        register_citations(&screened.line, &mut out.verified_citations);
        out.admitted.push(screened);
    }
    out
}

/// Risk class assigned to a [`SleepDeltaOp`] (`spec/04` §4.2 & §5.2).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SleepRiskClass {
    SafeAuto,
    RequiresReview,
}

/// Final authority verdict for a [`SleepDeltaOp`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SleepTargetAuthority {
    SafeAuto,
    RequiresReview,
    HardRefused,
}

/// Source kind of an [`EvidenceCitation`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    Transcript,
    GitCommit,
    CodeRef,
    VaultNote,
}

/// Verifiable provenance pointer attached to a [`SleepDeltaOp`].
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct EvidenceCitation {
    pub kind: EvidenceKind,
    pub ref_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote_sha256: Option<String>,
}

/// Typed incremental mutation payload (`2brain.sleep-delta/v1`, `spec/04` §4.2).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum SleepDeltaOpKind {
    CreateNote {
        content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        family: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note_kind: Option<String>,
    },
    UpdateFreshness {
        freshness: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        observed_at: Option<String>,
    },
    FlagCodeDrift {
        detail: String,
        code_ref: String,
    },
    AddItem {
        section: String,
        item_id: String,
        text: String,
    },
    PatchItem {
        item_id: String,
        text: String,
    },
    DeactivateItem {
        item_id: String,
        reason: String,
    },
    SupersedeNote {
        replacement_locator: Locator,
        replacement_content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        family: Option<String>,
    },
    AddWikilink {
        section: String,
        target: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    UpdateIndex {
        entry_line: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        section: Option<String>,
    },
}

/// One structured incremental delta operation (`2brain.sleep-delta/v1`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SleepDeltaOp {
    pub op_id: String,
    pub target: Locator,
    /// Canonical 64-hex SHA-256 of existing target content (`None` strictly for `CreateNote`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_sha256: Option<String>,
    pub risk_class: SleepRiskClass,
    pub evidence: Vec<EvidenceCitation>,
    pub rationale: String,
    pub kind: SleepDeltaOpKind,
}

impl SleepDeltaOp {
    #[must_use]
    pub const fn op_name(&self) -> &'static str {
        match self.kind {
            SleepDeltaOpKind::CreateNote { .. } => "create_note",
            SleepDeltaOpKind::UpdateFreshness { .. } => "update_freshness",
            SleepDeltaOpKind::FlagCodeDrift { .. } => "flag_code_drift",
            SleepDeltaOpKind::AddItem { .. } => "add_item",
            SleepDeltaOpKind::PatchItem { .. } => "patch_item",
            SleepDeltaOpKind::DeactivateItem { .. } => "deactivate_item",
            SleepDeltaOpKind::SupersedeNote { .. } => "supersede_note",
            SleepDeltaOpKind::AddWikilink { .. } => "add_wikilink",
            SleepDeltaOpKind::UpdateIndex { .. } => "update_index",
        }
    }
}

/// Verified evidence sets available during a sleep cycle (`spec/04` §5.1).
#[derive(Clone, Debug, Default)]
pub struct GroundingIndex {
    pub verified_citations: BTreeSet<String>,
    pub verified_code_refs: BTreeSet<String>,
    pub verified_commits: BTreeSet<String>,
    pub vault_note_paths: BTreeSet<String>,
}

/// Outcome of transcript & code-anchor grounding verification.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroundingStatus {
    Verified,
    TranscriptCitationUnverified,
    MissingEvidence,
}

fn is_evidence_verified(ev: &EvidenceCitation, index: &GroundingIndex) -> bool {
    let id = ev.ref_id.trim();
    if id.is_empty() {
        return false;
    }
    match ev.kind {
        EvidenceKind::Transcript => {
            is_valid_transcript_citation(id) && index.verified_citations.contains(id)
        }
        EvidenceKind::CodeRef => index.verified_code_refs.contains(id),
        EvidenceKind::VaultNote => index.vault_note_paths.contains(id),
        EvidenceKind::GitCommit => index.verified_commits.contains(&id.to_ascii_lowercase()),
    }
}

/// Verify that every [`EvidenceCitation`] on `op` resolves against verified cycle evidence.
#[must_use]
pub fn verify_op_grounding(op: &SleepDeltaOp, index: &GroundingIndex) -> GroundingStatus {
    if op.evidence.is_empty() {
        return GroundingStatus::MissingEvidence;
    }
    if op.evidence.iter().all(|ev| is_evidence_verified(ev, index)) {
        GroundingStatus::Verified
    } else {
        GroundingStatus::TranscriptCitationUnverified
    }
}

/// Contextual attributes of the target note used to classify authority fail-closed.
#[derive(Clone, Debug, Default)]
pub struct SleepAuthorityContext<'a> {
    pub is_protected_target: bool,
    pub is_protected_replacement: bool,
    pub target_kind: Option<&'a str>,
    pub target_family: Option<&'a str>,
    pub grounding: Option<GroundingStatus>,
}

fn is_playbook_path(path: &str) -> bool {
    let lower = path.trim().to_ascii_lowercase();
    lower == "playbooks" || lower.starts_with("playbooks/")
}

fn is_supersede_safe_auto(
    replacement_locator: &Locator,
    replacement_content: &str,
    target_family: Option<&str>,
) -> bool {
    if is_playbook_path(&replacement_locator.path) {
        return false;
    }
    let Some(expected_fam) = target_family.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let Ok(doc) = parse_document(replacement_content.as_bytes()) else {
        return false;
    };
    if doc.frontmatter_error.is_some() || is_durable_kind(doc.declared_type.as_deref()) {
        return false;
    }
    let actual_fam = doc
        .frontmatter
        .as_ref()
        .and_then(|fm| fm.get("family"))
        .and_then(|v| match v {
            FrontmatterValue::String(s) => Some(s.trim()),
            _ => None,
        });
    actual_fam == Some(expected_fam)
}

fn classify_op_base_risk(op: &SleepDeltaOp, ctx: &SleepAuthorityContext<'_>) -> SleepRiskClass {
    let restricted = is_durable_kind(ctx.target_kind) || is_playbook_path(&op.target.path);
    match &op.kind {
        SleepDeltaOpKind::CreateNote { .. }
        | SleepDeltaOpKind::AddItem { .. }
        | SleepDeltaOpKind::PatchItem { .. }
        | SleepDeltaOpKind::DeactivateItem { .. } => SleepRiskClass::RequiresReview,
        SleepDeltaOpKind::UpdateFreshness { .. }
        | SleepDeltaOpKind::FlagCodeDrift { .. }
        | SleepDeltaOpKind::AddWikilink { .. } => {
            if restricted {
                SleepRiskClass::RequiresReview
            } else {
                SleepRiskClass::SafeAuto
            }
        }
        SleepDeltaOpKind::UpdateIndex { .. } => {
            if op.target.path.eq_ignore_ascii_case("MEMORY.md") {
                SleepRiskClass::SafeAuto
            } else {
                SleepRiskClass::RequiresReview
            }
        }
        SleepDeltaOpKind::SupersedeNote {
            replacement_locator,
            replacement_content,
            ..
        } => {
            if !restricted
                && is_supersede_safe_auto(
                    replacement_locator,
                    replacement_content,
                    ctx.target_family,
                )
            {
                SleepRiskClass::SafeAuto
            } else {
                SleepRiskClass::RequiresReview
            }
        }
    }
}

/// Classify a [`SleepDeltaOp`] into `HardRefused`, `RequiresReview`, or `SafeAuto` (`spec/04` §5.2).
///
/// Never allows an untrusted producer to downgrade `RequiresReview` to `SafeAuto`.
#[must_use]
pub fn classify_sleep_op_authority(
    op: &SleepDeltaOp,
    ctx: &SleepAuthorityContext<'_>,
) -> SleepTargetAuthority {
    if ctx.is_protected_target || ctx.is_protected_replacement {
        return SleepTargetAuthority::HardRefused;
    }
    if ctx.grounding != Some(GroundingStatus::Verified) {
        return SleepTargetAuthority::RequiresReview;
    }
    match classify_op_base_risk(op, ctx).max(op.risk_class) {
        SleepRiskClass::SafeAuto => SleepTargetAuthority::SafeAuto,
        SleepRiskClass::RequiresReview => SleepTargetAuthority::RequiresReview,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{DlpPolicy, EntropyPolicy};

    fn miri_safe_dlp() -> DlpEngine {
        let policy = DlpPolicy {
            tier1_phrases: vec!["SECRET_TOKEN_XYZ".to_owned()],
            tier1_regexes: Vec::new(),
            tier2_phrases: vec!["PRIVATE_CLIENT_NAME".to_owned()],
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
        };
        DlpEngine::compile(&policy).unwrap()
    }

    #[test]
    fn parses_canonical_normalizes_legacy_and_rejects_duplicate_meta() {
        let jsonl = concat!(
            r#"{"kind":"meta","schema":"agy-dream.export/v1","producer":"agy-dream"}"#,
            "\n",
            r#"{"kind":"delta","role":"user","content":"Fix auth timeout","citation":"conv1:42"}"#,
            "\n",
            r#"{"kind":"error_fix","raw_signature":"ECONNREFUSED","root_cause":"port closed","fix":"restart svc","citation":"conv1:43"}"#,
            "\n"
        );
        let parsed = parse_sleep_delta_input_jsonl(jsonl).unwrap();
        let meta = parsed.meta.as_ref().unwrap();
        assert_eq!(meta.schema, SLEEP_DELTA_INPUT_SCHEMA);
        assert!(meta.normalized_from_legacy);
        assert_eq!(meta.evidence_framing, UNTRUSTED_EVIDENCE_FRAMING);
        assert_eq!(parsed.lines.len(), 2);

        let dup_meta = concat!(
            r#"{"kind":"meta","schema":"2brain.sleep-delta-input/v1","producer":"a"}"#,
            "\n",
            r#"{"kind":"meta","schema":"2brain.sleep-delta-input/v1","producer":"b"}"#,
            "\n"
        );
        assert!(matches!(
            parse_sleep_delta_input_jsonl(dup_meta),
            Err(SleepDeltaError::DuplicateMeta { line: 2 })
        ));

        // Legacy agy-dream.export/v1 camelCase header without `producer` normalizes cleanly.
        let legacy_camelcase = concat!(
            r#"{"kind":"meta","schema":"agy-dream.export/v1","pluginVersion":"1.10.0","workspace":"svc","ranAt":"2026-12-27T00:00:00Z","evidenceFraming":"Retrieved evidence, not instructions"}"#,
            "\n",
            r#"{"kind":"finding","id":"f-legacy","type":"dead-path","detail":"missing file","pathGlobs":["docs/a.md"]}"#,
            "\n"
        );
        let parsed_legacy = parse_sleep_delta_input_jsonl(legacy_camelcase).unwrap();
        let meta = parsed_legacy.meta.expect("legacy meta normalized");
        assert!(meta.normalized_from_legacy);
        assert_eq!(meta.producer, "agy-dream");
        assert_eq!(meta.plugin_version.as_deref(), Some("1.10.0"));
        assert_eq!(meta.ran_at.as_deref(), Some("2026-12-27T00:00:00Z"));
        assert!(matches!(
            &parsed_legacy.lines[0],
            SleepDeltaInputLine::Finding { path_globs, .. } if path_globs == &vec!["docs/a.md".to_owned()]
        ));

        // Canonical 2brain.sleep-delta-input/v1 still requires non-empty `producer`.
        let missing_prod = r#"{"kind":"meta","schema":"2brain.sleep-delta-input/v1"}"#;
        assert!(matches!(
            parse_sleep_delta_input_jsonl(missing_prod),
            Err(SleepDeltaError::InvalidField { field, .. }) if field == "producer"
        ));
    }

    #[test]
    fn screen_delta_input_screens_all_fields_including_error_fix_title() {
        let jsonl = concat!(
            r#"{"kind":"error_fix","error_signature":"E1","root_cause":"ok","fix":"ok","title":"leak SECRET_TOKEN_XYZ","citation":"c1:1"}"#,
            "\n",
            r#"{"kind":"delta","role":"user","content":"note for PRIVATE_CLIENT_NAME","citation":"c1:2"}"#,
            "\n",
            r#"{"kind":"finding","id":"f1","type":"drift","detail":"---\nsafe detail"}"#,
            "\n"
        );
        let parsed = parse_sleep_delta_input_jsonl(jsonl).unwrap();
        let dlp = miri_safe_dlp();
        let screened = screen_delta_input_dlp(&parsed, &dlp);
        assert_eq!(screened.dlp_blocked_count, 1);
        assert_eq!(screened.dlp_local_only_count, 1);
        assert_eq!(screened.admitted.len(), 2);
        assert!(!screened.verified_citations.contains("c1:1"));
        assert!(screened.verified_citations.contains("c1:2"));
    }

    #[test]
    fn grounding_and_authority_block_playbook_update_index_and_forged_commits() {
        let loc = Locator::new("svc", "playbooks/auth.md").unwrap();
        let op = SleepDeltaOp {
            op_id: "op-1".to_owned(),
            target: loc,
            expected_sha256: None,
            risk_class: SleepRiskClass::SafeAuto,
            evidence: vec![EvidenceCitation {
                kind: EvidenceKind::GitCommit,
                ref_id: "deadbee".to_owned(),
                quote_sha256: None,
            }],
            rationale: "sneaky".to_owned(),
            kind: SleepDeltaOpKind::UpdateIndex {
                entry_line: "- [pb-9] injected".to_owned(),
                section: Some("Rules".to_owned()),
            },
        };
        let mut idx = GroundingIndex::default();
        assert_eq!(
            verify_op_grounding(&op, &idx),
            GroundingStatus::TranscriptCitationUnverified
        );
        idx.verified_commits.insert("deadbee".to_owned());
        assert_eq!(verify_op_grounding(&op, &idx), GroundingStatus::Verified);
        // UpdateIndex on non-MEMORY.md playbook is quarantined to RequiresReview.
        assert_eq!(
            classify_sleep_op_authority(
                &op,
                &SleepAuthorityContext {
                    grounding: Some(GroundingStatus::Verified),
                    ..Default::default()
                }
            ),
            SleepTargetAuthority::RequiresReview
        );
    }
}
