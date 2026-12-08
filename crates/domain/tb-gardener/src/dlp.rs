//! DLP egress classification with compile-time typestates.
//!
//! [`CloudPayload`] and [`LocalPayload`] have private fields and are only built inside
//! [`DlpEngine::classify`], so no code path can hand unclassified bytes to a cloud provider.
//! Matches record rule ids, tiers and byte spans — never the matched text.

use std::collections::BTreeSet;
use std::fmt;

use aho_corasick::AhoCorasick;
use regex_automata::meta::Regex;
use serde::{Deserialize, Serialize};
use tb_contracts::RevisionDigest;

use crate::policy::{DlpPolicy, EntropyPolicy, PolicyError, compile_regex};

/// Replacement text for redacted spans in cloud payloads.
pub const REDACTION_MARKER: &str = "[REDACTED]";

/// Upper bound on recorded matches per rule, keeping reports bounded.
const MAX_MATCHES_PER_RULE: usize = 32;

/// Egress route of a classified note.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DlpRoute {
    /// Tier-1: never leaves the vault, not even to a local model.
    HardBlocked,
    /// Tier-2: may only be processed by a local provider.
    LocalOnly,
    /// No tier hits; may go to a cloud provider after redaction.
    CloudEligible,
}

/// Sensitivity tier.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DlpTier {
    /// Secrets: block outright.
    Tier1,
    /// Private material: local processing only.
    Tier2,
}

/// What kind of rule matched.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DlpMatchKind {
    /// Exact phrase (ASCII case-insensitive).
    Phrase,
    /// Regular expression on content.
    Regex,
    /// Regular expression on the note path.
    Path,
    /// High-entropy token.
    Entropy,
}

/// Where the match occurred.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DlpSurface {
    /// The note path (spans index the path string).
    Path,
    /// The full note text (spans index frontmatter + body).
    Content,
}

/// One rule hit. Holds no matched text.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize)]
pub struct DlpMatch {
    /// Tier of the rule.
    pub tier: DlpTier,
    /// Surface the span indexes.
    pub surface: DlpSurface,
    /// Rule kind.
    pub kind: DlpMatchKind,
    /// Policy-relative rule id such as `tier1.regex.2`.
    pub rule_id: String,
    /// Inclusive start byte.
    pub start: usize,
    /// Exclusive end byte.
    pub end: usize,
}

/// Payload that may be sent to a cloud provider: redacted, tier-clean.
///
/// Intentionally not `Deserialize`, and constructible only by [`DlpEngine::classify`].
#[derive(Clone, PartialEq, Eq)]
pub struct CloudPayload {
    path: String,
    note_hash: String,
    frontmatter_raw: String,
    body: String,
    redact_count: usize,
}

impl CloudPayload {
    /// Note path.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// SHA-256 hex of the original, unredacted note bytes.
    #[must_use]
    pub fn note_hash(&self) -> &str {
        &self.note_hash
    }

    /// Redacted raw frontmatter block (including fences), empty when absent.
    #[must_use]
    pub fn frontmatter_raw(&self) -> &str {
        &self.frontmatter_raw
    }

    /// Redacted body.
    #[must_use]
    pub fn body(&self) -> &str {
        &self.body
    }

    /// Number of spans replaced by [`REDACTION_MARKER`].
    #[must_use]
    pub const fn redact_count(&self) -> usize {
        self.redact_count
    }
}

impl fmt::Debug for CloudPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CloudPayload")
            .field("path", &self.path)
            .field("note_hash", &self.note_hash)
            .field("frontmatter_len", &self.frontmatter_raw.len())
            .field("body_len", &self.body.len())
            .field("redact_count", &self.redact_count)
            .finish()
    }
}

/// Payload restricted to local providers (tier-2 hit). Constructible only by the engine.
#[derive(Clone, PartialEq, Eq)]
pub struct LocalPayload {
    path: String,
    note_hash: String,
    frontmatter_raw: String,
    body: String,
    reasons: Vec<DlpMatch>,
}

impl LocalPayload {
    /// Note path.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// SHA-256 hex of the note bytes.
    #[must_use]
    pub fn note_hash(&self) -> &str {
        &self.note_hash
    }

    /// Raw frontmatter block (including fences), empty when absent.
    #[must_use]
    pub fn frontmatter_raw(&self) -> &str {
        &self.frontmatter_raw
    }

    /// Unredacted body.
    #[must_use]
    pub fn body(&self) -> &str {
        &self.body
    }

    /// Tier-2 matches that forced local-only handling.
    #[must_use]
    pub fn reasons(&self) -> &[DlpMatch] {
        &self.reasons
    }
}

impl fmt::Debug for LocalPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalPayload")
            .field("path", &self.path)
            .field("note_hash", &self.note_hash)
            .field("frontmatter_len", &self.frontmatter_raw.len())
            .field("body_len", &self.body.len())
            .field("reasons", &self.reasons)
            .finish()
    }
}

/// Classification result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClassifiedNote {
    /// Tier-1 hit: no payload is produced.
    HardBlocked {
        /// Note path.
        path: String,
        /// Tier-1 matches (spans only).
        reasons: Vec<DlpMatch>,
    },
    /// Tier-2 hit: local processing only.
    LocalOnly(LocalPayload),
    /// Clean after redaction: cloud-eligible.
    CloudEligible(CloudPayload),
}

impl ClassifiedNote {
    /// Egress route of this classification.
    #[must_use]
    pub const fn route(&self) -> DlpRoute {
        match self {
            Self::HardBlocked { .. } => DlpRoute::HardBlocked,
            Self::LocalOnly(_) => DlpRoute::LocalOnly,
            Self::CloudEligible(_) => DlpRoute::CloudEligible,
        }
    }
}

struct PhraseSet {
    automaton: AhoCorasick,
}

struct RegexRules {
    regexes: Vec<Regex>,
}

/// Compiled DLP rules.
pub struct DlpEngine {
    tier1_phrases: Option<PhraseSet>,
    tier1_regexes: RegexRules,
    tier2_phrases: Option<PhraseSet>,
    tier2_regexes: RegexRules,
    tier2_paths: RegexRules,
    redact: RegexRules,
    entropy: EntropyPolicy,
}

impl fmt::Debug for DlpEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DlpEngine").finish_non_exhaustive()
    }
}

fn compile_phrases(phrases: &[String], path: &str) -> Result<Option<PhraseSet>, PolicyError> {
    if phrases.is_empty() {
        return Ok(None);
    }
    let automaton = AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build(phrases)
        .map_err(|e| PolicyError::Invalid {
            path: path.to_owned(),
            reason: e.to_string(),
        })?;
    Ok(Some(PhraseSet { automaton }))
}

fn compile_rules(patterns: &[String], path: &str) -> Result<RegexRules, PolicyError> {
    let mut regexes = Vec::with_capacity(patterns.len());
    for (index, pattern) in patterns.iter().enumerate() {
        regexes.push(compile_regex(pattern, path, index)?);
    }
    Ok(RegexRules { regexes })
}

impl DlpEngine {
    /// Validate and compile a [`DlpPolicy`].
    ///
    /// # Errors
    /// [`PolicyError`] for empty phrases, invalid or empty-matching regexes, or bad entropy
    /// settings. A policy that fails here must not be used for egress.
    pub fn compile(policy: &DlpPolicy) -> Result<Self, PolicyError> {
        policy.validate_non_regex()?;
        Ok(Self {
            tier1_phrases: compile_phrases(&policy.tier1_phrases, "dlp.tier1_phrases")?,
            tier1_regexes: compile_rules(&policy.tier1_regexes, "dlp.tier1_regexes")?,
            tier2_phrases: compile_phrases(&policy.tier2_phrases, "dlp.tier2_phrases")?,
            tier2_regexes: compile_rules(&policy.tier2_regexes, "dlp.tier2_regexes")?,
            tier2_paths: compile_rules(&policy.tier2_path_patterns, "dlp.tier2_path_patterns")?,
            redact: compile_rules(&policy.redact_regexes, "dlp.redact_regexes")?,
            entropy: policy.entropy,
        })
    }

    /// Classify one note. `content` is the full note text (frontmatter + body).
    #[must_use]
    pub fn classify(&self, path: &str, content: &str) -> ClassifiedNote {
        let mut tier1 = Vec::new();
        scan_phrases(
            self.tier1_phrases.as_ref(),
            content,
            DlpTier::Tier1,
            "tier1.phrase",
            &mut tier1,
        );
        scan_regexes(
            &self.tier1_regexes,
            content,
            DlpTier::Tier1,
            DlpMatchKind::Regex,
            DlpSurface::Content,
            "tier1.regex",
            &mut tier1,
        );
        scan_entropy(content, self.entropy, &mut tier1);
        // Tier-1 phrases/regexes also guard the path itself.
        scan_phrases_on_path(self.tier1_phrases.as_ref(), path, &mut tier1);
        scan_regexes(
            &self.tier1_regexes,
            path,
            DlpTier::Tier1,
            DlpMatchKind::Regex,
            DlpSurface::Path,
            "tier1.regex",
            &mut tier1,
        );
        if !tier1.is_empty() {
            tier1.sort();
            tier1.dedup();
            return ClassifiedNote::HardBlocked {
                path: path.to_owned(),
                reasons: tier1,
            };
        }

        let note_hash = RevisionDigest::of_bytes(content.as_bytes()).to_hex();
        let (frontmatter, body) = split_frontmatter_body(content);

        let mut tier2 = Vec::new();
        scan_phrases(
            self.tier2_phrases.as_ref(),
            content,
            DlpTier::Tier2,
            "tier2.phrase",
            &mut tier2,
        );
        scan_regexes(
            &self.tier2_regexes,
            content,
            DlpTier::Tier2,
            DlpMatchKind::Regex,
            DlpSurface::Content,
            "tier2.regex",
            &mut tier2,
        );
        scan_regexes(
            &self.tier2_paths,
            path,
            DlpTier::Tier2,
            DlpMatchKind::Path,
            DlpSurface::Path,
            "tier2.path",
            &mut tier2,
        );
        if !tier2.is_empty() {
            tier2.sort();
            tier2.dedup();
            return ClassifiedNote::LocalOnly(LocalPayload {
                path: path.to_owned(),
                note_hash,
                frontmatter_raw: frontmatter.to_owned(),
                body: body.to_owned(),
                reasons: tier2,
            });
        }

        let (frontmatter_raw, fm_count) = redact(&self.redact, frontmatter);
        let (body, body_count) = redact(&self.redact, body);
        ClassifiedNote::CloudEligible(CloudPayload {
            path: path.to_owned(),
            note_hash,
            frontmatter_raw,
            body,
            redact_count: fm_count + body_count,
        })
    }
}

/// Split into `(frontmatter block including fences, body)`. No frontmatter → `("", content)`.
fn split_frontmatter_body(content: &str) -> (&str, &str) {
    let Ok(parsed) = tb_syntax::parse_document(content.as_bytes()) else {
        return ("", content);
    };
    let offset = parsed.body_offset;
    if offset == 0 || offset > content.len() || !content.is_char_boundary(offset) {
        return ("", content);
    }
    content.split_at(offset)
}

fn scan_phrases(
    set: Option<&PhraseSet>,
    haystack: &str,
    tier: DlpTier,
    rule_prefix: &str,
    out: &mut Vec<DlpMatch>,
) {
    let Some(set) = set else { return };
    let mut per_rule: Vec<usize> = vec![0; set.automaton.patterns_len()];
    for hit in set.automaton.find_overlapping_iter(haystack) {
        let index = hit.pattern().as_usize();
        if per_rule[index] >= MAX_MATCHES_PER_RULE {
            continue;
        }
        per_rule[index] += 1;
        out.push(DlpMatch {
            tier,
            surface: DlpSurface::Content,
            kind: DlpMatchKind::Phrase,
            rule_id: format!("{rule_prefix}.{index}"),
            start: hit.start(),
            end: hit.end(),
        });
    }
}

fn scan_phrases_on_path(set: Option<&PhraseSet>, path: &str, out: &mut Vec<DlpMatch>) {
    let Some(set) = set else { return };
    for hit in set.automaton.find_overlapping_iter(path) {
        out.push(DlpMatch {
            tier: DlpTier::Tier1,
            surface: DlpSurface::Path,
            kind: DlpMatchKind::Phrase,
            rule_id: format!("tier1.phrase.{}", hit.pattern().as_usize()),
            start: hit.start(),
            end: hit.end(),
        });
    }
}

fn scan_regexes(
    rules: &RegexRules,
    haystack: &str,
    tier: DlpTier,
    kind: DlpMatchKind,
    surface: DlpSurface,
    rule_prefix: &str,
    out: &mut Vec<DlpMatch>,
) {
    for (index, regex) in rules.regexes.iter().enumerate() {
        for found in regex.find_iter(haystack).take(MAX_MATCHES_PER_RULE) {
            out.push(DlpMatch {
                tier,
                surface,
                kind,
                rule_id: format!("{rule_prefix}.{index}"),
                start: found.start(),
                end: found.end(),
            });
        }
    }
}

fn redact(rules: &RegexRules, text: &str) -> (String, usize) {
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for regex in &rules.regexes {
        spans.extend(regex.find_iter(text).map(|m| (m.start(), m.end())));
    }
    if spans.is_empty() {
        return (text.to_owned(), 0);
    }
    spans.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
    for (start, end) in spans {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for (start, end) in &merged {
        out.push_str(&text[cursor..*start]);
        out.push_str(REDACTION_MARKER);
        cursor = *end;
    }
    out.push_str(&text[cursor..]);
    (out, merged.len())
}

/// Shannon entropy in bits per symbol over bytes.
#[must_use]
pub fn shannon_entropy(token: &str) -> f64 {
    let bytes = token.as_bytes();
    if bytes.is_empty() {
        return 0.0;
    }
    let mut counts = [0_u32; 256];
    for &byte in bytes {
        counts[usize::from(byte)] += 1;
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "token lengths are far below 2^52; entropy needs only approximate probabilities"
    )]
    let total = bytes.len() as f64;
    counts
        .iter()
        .filter(|&&count| count > 0)
        .map(|&count| {
            let p = f64::from(count) / total;
            -p * p.log2()
        })
        .sum()
}

const fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'_' | b'-')
}

/// Byte ranges to skip: single-line wikilinks and URL authority/path (userinfo, query, fragment stay scanned).
fn benign_ranges(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut ranges = Vec::new();
    let mut cursor = 0;
    while let Some(rel) = text[cursor..].find("[[") {
        let open = cursor + rel;
        if let Some(close_rel) = text[open + 2..].find("]]") {
            let inner = &text[open + 2..open + 2 + close_rel];
            if !inner.contains(['\n', '\r', '[']) {
                let end = open + 2 + close_rel + 2;
                ranges.push((open, end));
                cursor = end;
                continue;
            }
        }
        cursor = open + 2;
    }
    let mut cursor = 0;
    while let Some(rel) = text[cursor..].find("://") {
        let sep = cursor + rel;
        let mut start = sep;
        while start > 0 && bytes[start - 1].is_ascii_alphabetic() {
            start -= 1;
        }
        let mut end = sep + 3;
        while end < bytes.len()
            && !bytes[end].is_ascii_whitespace()
            && !matches!(
                bytes[end],
                b'?' | b'#' | b')' | b'>' | b']' | b'"' | b'\'' | b'<'
            )
        {
            end += 1;
        }
        if start < sep {
            let after_scheme = sep + 3;
            let authority_end = bytes[after_scheme..end]
                .iter()
                .position(|&b| b == b'/')
                .map_or(end, |idx| after_scheme + idx);
            if let Some(at_rel) = bytes[after_scheme..authority_end]
                .iter()
                .rposition(|&b| b == b'@')
            {
                let at_abs = after_scheme + at_rel;
                ranges.push((start, after_scheme));
                if at_abs + 1 < end {
                    ranges.push((at_abs + 1, end));
                }
            } else {
                ranges.push((start, end));
            }
        }
        cursor = end.max(sep + 3);
    }
    ranges.sort_unstable();
    ranges
}

/// Complement of the (possibly overlapping) skip ranges within `0..len`.
fn scannable_segments(len: usize, skips: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut segments = Vec::new();
    let mut cursor = 0;
    for &(start, end) in skips {
        if start > cursor {
            segments.push((cursor, start));
        }
        cursor = cursor.max(end);
    }
    if cursor < len {
        segments.push((cursor, len));
    }
    segments
}

fn scan_entropy(text: &str, policy: EntropyPolicy, out: &mut Vec<DlpMatch>) {
    let bytes = text.as_bytes();
    let skips = benign_ranges(text);
    for (seg_start, seg_end) in scannable_segments(bytes.len(), &skips) {
        let mut i = seg_start;
        while i < seg_end {
            if !is_token_byte(bytes[i]) {
                i += 1;
                continue;
            }
            let start = i;
            while i < seg_end && is_token_byte(bytes[i]) {
                i += 1;
            }
            let token = &text[start..i];
            if token.len() >= policy.min_len
                && token.bytes().any(|b| b.is_ascii_digit())
                && token.bytes().any(|b| b.is_ascii_alphabetic())
                && shannon_entropy(token) >= policy.threshold
            {
                out.push(DlpMatch {
                    tier: DlpTier::Tier1,
                    surface: DlpSurface::Content,
                    kind: DlpMatchKind::Entropy,
                    rule_id: "tier1.entropy".to_owned(),
                    start,
                    end: i,
                });
            }
        }
    }
}

/// Distinct rule ids across matches (sorted), handy for audit lines.
#[must_use]
pub fn distinct_rule_ids(matches: &[DlpMatch]) -> Vec<String> {
    matches
        .iter()
        .map(|m| m.rule_id.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}
