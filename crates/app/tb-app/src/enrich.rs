//! Offline note enrichment (`2brain enrich`, Backlog P1-6, 0 I/O).
//!
//! Pure application logic kept strictly outside the MCP serving path:
//! - Deterministic cache key: `(note_hash, model, prompt_version)` where `note_hash` is the
//!   SHA-256 hex digest of the normalized note body (frontmatter edits never invalidate the hash).
//! - Fail-closed JSONL cache parsing (never silently skips malformed lines).
//! - Safe frontmatter splicing that preserves existing fields and exact note body bytes, then
//!   verifies clean re-parse via `tb_syntax::parse_document`.
//! - Deterministic zero-API heuristic extractor for offline baselines, CI, and tests.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tb_contracts::{Locator, RevisionDigest};
use tb_search::{FreshnessMeta, SearchDocInput, SearchIndex};
use tb_syntax::{FrontmatterValue, extract_prose_spans, parse_document, tokenize};

use crate::VaultSnapshot;
use crate::ingest::IngestWriteOp;

pub const ENRICH_CACHE_SCHEMA_VERSION: &str = "2brain.enrichment-cache/v1";
/// Default path prefixes excluded from offline enrichment (templates contain placeholder text).
pub const DEFAULT_EXCLUDE_PREFIXES: &[&str] = &["templates/"];
const MAX_KEYWORDS: usize = 16;
const MAX_SEARCH_QUESTIONS: usize = 8;
const MAX_ITEM_CHARS: usize = 200;

/// Normalize a path prefix for segment-boundary exclusion checks.
///
/// Trims whitespace, converts `\` to `/`, strips leading `./` and `/`, and trims trailing `/`.
/// Returns `None` for empty, whitespace-only, or slash-only inputs.
#[must_use]
pub fn normalize_exclude_prefix(raw: &str) -> Option<String> {
    let replaced = raw.trim().replace('\\', "/");
    let mut s = replaced.as_str();
    loop {
        if let Some(rest) = s.strip_prefix("./") {
            s = rest;
        } else if let Some(rest) = s.strip_prefix('/') {
            s = rest;
        } else {
            break;
        }
    }
    let s = s.trim_end_matches('/');
    if s.is_empty() || s == "." {
        None
    } else {
        Some(s.to_owned())
    }
}

/// Return `true` when `path` matches any normalized prefix in `exclude_prefixes` on a path
/// segment boundary (`norm_path == p || norm_path.starts_with("{p}/")`).
///
/// Empty or slash-only entries in `exclude_prefixes` are ignored.
#[must_use]
pub fn is_excluded_path(path: &str, exclude_prefixes: &[String]) -> bool {
    if exclude_prefixes.is_empty() {
        return false;
    }
    let replaced = path.trim().replace('\\', "/");
    let mut norm_path = replaced.as_str();
    loop {
        if let Some(rest) = norm_path.strip_prefix("./") {
            norm_path = rest;
        } else if let Some(rest) = norm_path.strip_prefix('/') {
            norm_path = rest;
        } else {
            break;
        }
    }
    for raw_prefix in exclude_prefixes {
        let Some(p) = normalize_exclude_prefix(raw_prefix) else {
            continue;
        };
        if norm_path == p
            || norm_path
                .strip_prefix(p.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
        {
            return true;
        }
    }
    false
}

/// Shared options for offline enrichment planning, application, and simulation.
#[derive(Clone, Copy, Debug, Default)]
pub struct EnrichmentOptions<'a> {
    pub repo_filter: Option<&'a str>,
    pub exclude_prefixes: &'a [String],
    pub keywords_only: bool,
}

/// Compute the deterministic SHA-256 hex digest of a note's normalized body.
///
/// Frontmatter updates (`keywords`, `search_questions`) do not alter this hash, so applying
/// enrichment is idempotent and never triggers redundant LLM calls.
#[must_use]
pub fn body_content_sha256(body: &str) -> String {
    let normalized = body
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n");
    RevisionDigest::of_bytes(normalized.trim().as_bytes()).to_hex()
}

/// Deterministic cache key: `(note_hash, model, prompt_version)`.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
pub struct EnrichmentCacheKey {
    pub note_hash: String,
    pub model: String,
    pub prompt_version: String,
}

/// One persisted offline enrichment entry in JSONL cache storage.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct EnrichmentRecord {
    pub schema_version: String,
    pub repo: String,
    pub path: String,
    pub note_hash: String,
    pub model: String,
    pub prompt_version: String,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub search_questions: Vec<String>,
}

impl EnrichmentRecord {
    #[must_use]
    pub fn key(&self) -> EnrichmentCacheKey {
        EnrichmentCacheKey {
            note_hash: self.note_hash.clone(),
            model: self.model.clone(),
            prompt_version: self.prompt_version.clone(),
        }
    }

    /// Normalize and validate enrichment lists (trim, dedup case-insensitively, cap counts).
    pub fn sanitize(&mut self) -> Result<(), String> {
        if self.schema_version != ENRICH_CACHE_SCHEMA_VERSION {
            return Err(format!(
                "unsupported enrichment schema_version '{}' (expected '{ENRICH_CACHE_SCHEMA_VERSION}')",
                self.schema_version
            ));
        }
        if self.note_hash.len() != 64 || !self.note_hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!(
                "invalid note_hash '{}' (expected 64-char SHA-256 hex)",
                self.note_hash
            ));
        }
        if self.model.trim().is_empty() || self.prompt_version.trim().is_empty() {
            return Err("model and prompt_version must be non-empty".to_owned());
        }
        self.note_hash = self.note_hash.to_ascii_lowercase();
        self.model = self.model.trim().to_owned();
        self.prompt_version = self.prompt_version.trim().to_owned();
        self.keywords = sanitize_list(&self.keywords, MAX_KEYWORDS);
        self.search_questions = sanitize_list(&self.search_questions, MAX_SEARCH_QUESTIONS);
        Ok(())
    }
}

fn sanitize_list(items: &[String], max_items: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for raw in items {
        let cleaned = raw
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(MAX_ITEM_CHARS)
            .collect::<String>();
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            continue;
        }
        if seen.insert(trimmed.to_ascii_lowercase()) {
            out.push(trimmed.to_owned());
            if out.len() >= max_items {
                break;
            }
        }
    }
    out
}

/// Deterministic in-memory view of an offline enrichment JSONL cache.
#[derive(Clone, Debug, Default)]
pub struct EnrichmentCache {
    records: HashMap<EnrichmentCacheKey, EnrichmentRecord>,
}

impl EnrichmentCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Fail-closed JSONL parser: rejects any malformed line or invalid record schema.
    pub fn from_jsonl(raw: &str) -> Result<Self, String> {
        let mut cache = Self::new();
        for (idx, line) in raw.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let mut rec: EnrichmentRecord = serde_json::from_str(trimmed)
                .map_err(|e| format!("enrichment cache line {}: invalid JSON: {e}", idx + 1))?;
            rec.sanitize()
                .map_err(|e| format!("enrichment cache line {}: {e}", idx + 1))?;
            cache.insert(rec);
        }
        Ok(cache)
    }

    pub fn insert(&mut self, record: EnrichmentRecord) {
        self.records.insert(record.key(), record);
    }

    #[must_use]
    pub fn get(
        &self,
        note_hash: &str,
        model: &str,
        prompt_version: &str,
    ) -> Option<&EnrichmentRecord> {
        let key = EnrichmentCacheKey {
            note_hash: note_hash.to_ascii_lowercase(),
            model: model.trim().to_owned(),
            prompt_version: prompt_version.trim().to_owned(),
        };
        self.records.get(&key)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.records.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Serialize records in deterministic key order as JSONL.
    #[must_use]
    pub fn to_jsonl(&self) -> String {
        let mut entries: Vec<&EnrichmentRecord> = self.records.values().collect();
        entries.sort_by(|a, b| {
            a.repo
                .cmp(&b.repo)
                .then_with(|| a.path.cmp(&b.path))
                .then_with(|| a.note_hash.cmp(&b.note_hash))
                .then_with(|| a.model.cmp(&b.model))
                .then_with(|| a.prompt_version.cmp(&b.prompt_version))
        });
        let mut out = String::new();
        for rec in entries {
            if let Ok(line) = serde_json::to_string(rec) {
                out.push_str(&line);
                out.push('\n');
            }
        }
        out
    }
}

/// Status of one workspace note during offline enrichment planning.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanStatus {
    Cached,
    Pending,
    AlreadyEnriched,
    EmptyBody,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EnrichmentWorkItem {
    pub repo: String,
    pub path: String,
    pub note_hash: String,
    pub model: String,
    pub prompt_version: String,
    pub title: String,
    pub description: Option<String>,
    pub body_excerpt: String,
    pub status: PlanStatus,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EnrichmentPlanReport {
    pub model: String,
    pub prompt_version: String,
    pub total_notes: usize,
    pub cached_hits: usize,
    pub pending_misses: usize,
    pub already_enriched: usize,
    pub empty_body: usize,
    pub skipped_excluded: usize,
    pub items: Vec<EnrichmentWorkItem>,
}

/// Plan offline enrichment over a [`VaultSnapshot`], matching each note's body SHA-256 against
/// `(note_hash, model, prompt_version)` in `cache`.
#[must_use]
pub fn plan_enrichment(
    snapshot: &VaultSnapshot,
    cache: &EnrichmentCache,
    model: &str,
    prompt_version: &str,
    repo_filter: Option<&str>,
    only_missing: bool,
) -> EnrichmentPlanReport {
    plan_enrichment_with_options(
        snapshot,
        cache,
        model,
        prompt_version,
        only_missing,
        EnrichmentOptions {
            repo_filter,
            exclude_prefixes: &[],
            keywords_only: false,
        },
    )
}

/// Plan offline enrichment over a [`VaultSnapshot`] with explicit [`EnrichmentOptions`].
#[must_use]
pub fn plan_enrichment_with_options(
    snapshot: &VaultSnapshot,
    cache: &EnrichmentCache,
    model: &str,
    prompt_version: &str,
    only_missing: bool,
    options: EnrichmentOptions<'_>,
) -> EnrichmentPlanReport {
    let mut items = Vec::new();
    let mut cached_hits = 0usize;
    let mut pending_misses = 0usize;
    let mut already_enriched = 0usize;
    let mut empty_body = 0usize;
    let mut skipped_excluded = 0usize;

    for (loc, file) in &snapshot.files {
        if options.repo_filter.is_some_and(|r| loc.repo != r) {
            continue;
        }
        if snapshot
            .members
            .get(&loc.repo)
            .is_some_and(|m| m.role.eq_ignore_ascii_case("dependency"))
        {
            continue;
        }
        if is_excluded_path(&loc.path, options.exclude_prefixes) {
            skipped_excluded += 1;
            continue;
        }
        let body = file.body();
        if body.trim().is_empty() {
            empty_body += 1;
            continue;
        }
        let note_hash = body_content_sha256(body);
        let has_existing =
            is_already_enriched(file.doc.frontmatter.as_ref(), options.keywords_only);
        let status = if only_missing && has_existing {
            already_enriched += 1;
            PlanStatus::AlreadyEnriched
        } else if cache.get(&note_hash, model, prompt_version).is_some() {
            cached_hits += 1;
            PlanStatus::Cached
        } else {
            pending_misses += 1;
            PlanStatus::Pending
        };

        let title = extract_note_title(body, &loc.path);
        let excerpt: String = body.trim().chars().take(1200).collect();
        items.push(EnrichmentWorkItem {
            repo: loc.repo.clone(),
            path: loc.path.clone(),
            note_hash,
            model: model.to_owned(),
            prompt_version: prompt_version.to_owned(),
            title,
            description: file.description.clone(),
            body_excerpt: excerpt,
            status,
        });
    }

    EnrichmentPlanReport {
        model: model.to_owned(),
        prompt_version: prompt_version.to_owned(),
        total_notes: cached_hits + pending_misses + already_enriched + empty_body,
        cached_hits,
        pending_misses,
        already_enriched,
        empty_body,
        skipped_excluded,
        items,
    }
}

fn has_non_empty_field(fm: &BTreeMap<String, FrontmatterValue>, key: &str) -> bool {
    match fm.get(key) {
        Some(FrontmatterValue::String(s)) => !s.trim().is_empty(),
        Some(FrontmatterValue::Seq(seq)) => seq
            .iter()
            .any(|v| matches!(v, FrontmatterValue::String(s) if !s.trim().is_empty())),
        _ => false,
    }
}

fn is_already_enriched(
    fm: Option<&BTreeMap<String, FrontmatterValue>>,
    keywords_only: bool,
) -> bool {
    let Some(fm) = fm else {
        return false;
    };
    if keywords_only {
        has_non_empty_field(fm, "keywords")
    } else {
        has_non_empty_field(fm, "keywords") && has_non_empty_field(fm, "search_questions")
    }
}

fn extract_note_title(body: &str, path: &str) -> String {
    for line in body.lines() {
        let t = line.trim();
        if let Some(h) = t.strip_prefix("# ")
            && !h.trim().is_empty()
        {
            return h.trim().to_owned();
        }
    }
    let file = path.rsplit('/').next().unwrap_or(path);
    file.strip_suffix(".md")
        .unwrap_or(file)
        .replace(['-', '_'], " ")
}

/// Detected dominant script language for deterministic offline question generation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NoteLanguage {
    English,
    Russian,
}

fn count_script_letters(text: &str) -> (usize, usize) {
    let mut cyr = 0usize;
    let mut lat = 0usize;
    for ch in text.chars() {
        if matches!(ch, '\u{0400}'..='\u{04FF}' | '\u{0500}'..='\u{052F}') {
            cyr += 1;
        } else if ch.is_ascii_alphabetic() {
            lat += 1;
        }
    }
    (cyr, lat)
}

fn classify_script_counts(cyr: usize, lat: usize) -> NoteLanguage {
    if (cyr >= 3 && cyr * 4 >= cyr + lat) || (cyr > 0 && lat == 0) {
        NoteLanguage::Russian
    } else {
        NoteLanguage::English
    }
}

/// Detect dominant script language (`Russian` vs `English`) of a text fragment.
#[must_use]
pub fn detect_script_language(text: &str) -> NoteLanguage {
    let (cyr, lat) = count_script_letters(text);
    classify_script_counts(cyr, lat)
}

/// Detect dominant script language across a note's title, description, and syntax-masked body prose.
#[must_use]
pub fn detect_note_language(title: &str, description: Option<&str>, body: &str) -> NoteLanguage {
    let (c1, l1) = count_script_letters(title);
    let (c2, l2) = description.map_or((0, 0), count_script_letters);
    let (mut c3, mut l3) = (0usize, 0usize);
    for (start, end) in extract_prose_spans(body) {
        let (sc, sl) = count_script_letters(&body[start..end]);
        c3 += sc;
        l3 += sl;
    }
    classify_script_counts(c1 + c2 + c3, l1 + l2 + l3)
}

/// Strip `[[target|alias]]` and `[[target...]]` wikilinks cleanly, guaranteeing zero residual
/// `[[` or `]]` tokens even on malformed/unclosed brackets.
fn strip_wikilinks(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(open) = rest.find("[[") {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 2..];
        if let Some(close) = after_open.find("]]") {
            let inner = &after_open[..close];
            let display = if let Some((_, alias)) = inner.rsplit_once('|') {
                let a = alias.trim();
                if !a.is_empty() {
                    a.to_owned()
                } else {
                    clean_wikilink_target(inner)
                }
            } else {
                clean_wikilink_target(inner)
            };
            out.push_str(&display);
            rest = &after_open[close + 2..];
        } else {
            // Unclosed `[[`: drop the opening brackets and keep the trailing text cleanly.
            rest = after_open;
        }
    }
    out.push_str(rest);
    // Strip any stray unmatched `[[` or `]]` (e.g. from nested/malformed markup).
    while out.contains("[[") || out.contains("]]") {
        out = out.replace("[[", "").replace("]]", "");
    }
    out
}

fn clean_wikilink_target(inner: &str) -> String {
    let before_pipe = inner.split('|').next().unwrap_or(inner);
    let before_anchor = before_pipe.split('#').next().unwrap_or(before_pipe);
    let before_repo = before_anchor.split("::").next().unwrap_or(before_anchor);
    let before_field = before_repo.split(':').next().unwrap_or(before_repo);
    let base = before_field
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or(before_field.trim());
    base.strip_suffix(".md")
        .unwrap_or(base)
        .replace(['-', '_'], " ")
}

/// Replace Markdown inline links `[label](url)` with `label`.
fn strip_markdown_links(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(open) = rest.find('[') {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        if let Some(mid) = after_open.find("](") {
            let label = &after_open[..mid];
            let after_mid = &after_open[mid + 2..];
            if let Some(close) = after_mid.find(')') {
                out.push_str(label);
                rest = &after_mid[close + 1..];
                continue;
            }
        }
        out.push('[');
        rest = after_open;
    }
    out.push_str(rest);
    out
}

fn truncate_word_boundary(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut char_indices = text.char_indices();
    let Some((cut_byte, next_ch)) = char_indices.nth(max_chars) else {
        return text.to_owned();
    };
    let prefix = &text[..cut_byte];
    if next_ch.is_whitespace() {
        return prefix.trim_end().to_owned();
    }
    if let Some(ws_byte) = prefix.rfind(char::is_whitespace)
        && ws_byte > 0
    {
        return prefix[..ws_byte].trim_end().to_owned();
    }
    prefix.to_owned()
}

/// Clean a title, description, or heading fragment for safe inclusion in a generated search question.
///
/// Strips wikilinks (`[[target|alias]]` -> `alias`), inline Markdown links/formatting, collapses
/// whitespace, truncates strictly on a word boundary `<= max_chars`, and trims trailing punctuation.
fn clean_question_fragment(raw: &str, max_chars: usize) -> String {
    let no_wiki = strip_wikilinks(raw);
    let no_md_links = strip_markdown_links(&no_wiki);
    let no_md_fmt = no_md_links
        .replace("**", "")
        .replace("__", "")
        .replace("~~", "")
        .replace('`', "");
    let collapsed = no_md_fmt.split_whitespace().collect::<Vec<_>>().join(" ");
    let truncated = truncate_word_boundary(&collapsed, max_chars);
    let trimmed = truncated.trim().trim_end_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                ':' | ';' | ',' | '-' | '—' | '–' | '(' | '[' | '?' | '.' | '!'
            )
    });
    trimmed.trim().to_owned()
}

fn is_hex_hash_token(term: &str) -> bool {
    term.len() >= 7
        && term.bytes().all(|b| b.is_ascii_hexdigit())
        && term.bytes().any(|b| b.is_ascii_digit())
}

fn is_boilerplate_heading(heading: &str) -> bool {
    const BOILERPLATE_HEADINGS: &[&str] = &[
        // English
        "references",
        "links",
        "notes",
        "see also",
        "topics",
        "relevant notes",
        "context",
        // Russian
        "ссылки",
        "источники",
        "контекст",
        "примечания",
        "связанные заметки",
        "темы",
        "оглавление",
    ];
    let lower = heading.trim().to_lowercase();
    BOILERPLATE_HEADINGS.contains(&lower.as_str())
}

/// Deterministic zero-API heuristic extractor for `keywords` and `search_questions`.
///
/// Used for offline baselines, CI tests, and local pre-checks before paying for LLM calls.
#[must_use]
pub fn heuristic_enrich(
    title: &str,
    description: Option<&str>,
    body: &str,
) -> (Vec<String>, Vec<String>) {
    const STOPWORDS: &[&str] = &[
        "the",
        "and",
        "for",
        "with",
        "that",
        "this",
        "from",
        "are",
        "was",
        "were",
        "have",
        "has",
        "had",
        "not",
        "but",
        "you",
        "your",
        "can",
        "will",
        "into",
        "over",
        "under",
        "about",
        "when",
        "where",
        "what",
        "which",
        "who",
        "how",
        "why",
        "all",
        "any",
        "each",
        "more",
        "most",
        "some",
        "than",
        "then",
        "them",
        "they",
        "their",
        "there",
        "here",
        "only",
        "also",
        "very",
        "just",
        "such",
        "use",
        "used",
        "using",
        "should",
        "must",
        "may",
        "might",
        "could",
        "would",
        "true",
        "false",
        "none",
        "null",
        "http",
        "https",
        "www",
        "com",
        "org",
        "github",
        "arxiv",
        "html",
        "json",
        "yaml",
        "pdf",
        "note",
        "notes",
        "file",
        "files",
        "see",
        "via",
        "per",
        // Common Russian function words
        "что",
        "как",
        "для",
        "или",
        "при",
        "это",
        "все",
        "его",
        "она",
        "они",
        "так",
        "уже",
        "без",
        "под",
        "над",
        "про",
        "где",
        "когда",
        "если",
        "только",
        "чтобы",
        "также",
        "через",
        "между",
        "после",
        "перед",
        "может",
        "нужно",
        "быть",
        "было",
        "будет",
        "этого",
        "этой",
        "этот",
        "этих",
        "который",
        "которая",
        "которые",
        "можно",
        "надо",
        "есть",
        "нет",
        "более",
        "менее",
        "очень",
        "просто",
        "поэтому",
        "здесь",
    ];

    let mut scores: BTreeMap<String, usize> = BTreeMap::new();
    let mut score_text = |text: &str, weight: usize| {
        for tok in tokenize(text) {
            let char_len = tok.term.chars().count();
            if !(3..=48).contains(&char_len)
                || tok.term.chars().all(|c| c.is_ascii_digit())
                || is_hex_hash_token(&tok.term)
            {
                continue;
            }
            if STOPWORDS.contains(&tok.term.as_str()) {
                continue;
            }
            *scores.entry(tok.term).or_insert(0) += weight;
        }
    };

    score_text(title, 4);
    if let Some(desc) = description {
        score_text(desc, 3);
    }
    let prose_spans = extract_prose_spans(body);
    for &(start, end) in &prose_spans {
        score_text(&body[start..end], 1);
    }

    let mut ranked: Vec<(String, usize)> = scores.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let keywords: Vec<String> = ranked.into_iter().take(8).map(|(term, _)| term).collect();

    let note_lang = detect_note_language(title, description, body);
    let mut questions = Vec::new();
    let detect_fragment_lang = |frag: &str| -> NoteLanguage {
        let (cyr, lat) = count_script_letters(frag);
        if cyr + lat == 0 {
            note_lang
        } else {
            classify_script_counts(cyr, lat)
        }
    };

    let title_ended_with_q = title.trim().ends_with('?');
    let clean_title = clean_question_fragment(title, 90);
    let title_lang = detect_fragment_lang(&clean_title);
    if !clean_title.is_empty() {
        if title_ended_with_q {
            questions.push(format!("{clean_title}?"));
        } else {
            match title_lang {
                NoteLanguage::Russian => {
                    questions.push(format!("Что такое {clean_title} и как это работает?"));
                }
                NoteLanguage::English => {
                    questions.push(format!("What is {clean_title} and how does it work?"));
                }
            }
        }
    }

    if let Some(desc) = description.map(str::trim).filter(|s| !s.is_empty()) {
        let short_desc = clean_question_fragment(desc, 110);
        if !short_desc.is_empty() {
            let desc_lang = detect_fragment_lang(&short_desc);
            match desc_lang {
                NoteLanguage::Russian => {
                    questions.push(format!("Какая заметка объясняет: {short_desc}?"));
                }
                NoteLanguage::English => {
                    questions.push(format!("Which note explains: {short_desc}?"));
                }
            }
        }
    }

    let mut line_offset = 0usize;
    for raw_line in body.split_inclusive('\n') {
        let this_offset = line_offset;
        line_offset += raw_line.len();
        if questions.len() >= 4 {
            break;
        }
        let no_lf = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        let line = no_lf.strip_suffix('\r').unwrap_or(no_lf);
        let lead = line.len() - line.trim_start().len();
        let content_start = this_offset + lead;
        if !prose_spans
            .iter()
            .any(|&(s, e)| s <= content_start && content_start < e)
        {
            continue;
        }
        let trimmed = line.trim();
        if let Some(h2) = trimmed.strip_prefix("## ") {
            let h = clean_question_fragment(h2, 90);
            if h.chars().count() < 4 || is_boilerplate_heading(&h) {
                continue;
            }
            if !clean_title.is_empty() && h.to_lowercase() == clean_title.to_lowercase() {
                continue;
            }
            let h_lang = detect_fragment_lang(&h);
            let use_russian = h_lang == NoteLanguage::Russian
                || (!clean_title.is_empty() && title_lang == NoteLanguage::Russian);
            let q = if clean_title.is_empty() {
                if use_russian {
                    format!("Как работает {h}?")
                } else {
                    format!("How does {h} work?")
                }
            } else if use_russian {
                format!("Как {clean_title} рассматривает {h}?")
            } else {
                format!("How does {clean_title} handle {h}?")
            };
            questions.push(q);
        }
    }

    (
        sanitize_list(&keywords, MAX_KEYWORDS),
        sanitize_list(&questions, MAX_SEARCH_QUESTIONS),
    )
}

fn is_flow_root_frontmatter(fm_body: &str) -> bool {
    fm_body
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .is_some_and(|l| l.starts_with('{') || l.starts_with('['))
}

/// Split `fm_body` at a top-level YAML `...` document-end marker if present.
///
/// Returns `Ok(None)` when no `...` marker exists, `Ok(Some((before, marker_and_tail)))` when
/// `...` is only followed by blank lines or `#` comments, and `Err(...)` when non-comment content
/// appears after `...`.
fn split_yaml_document_end(fm_body: &str) -> Result<Option<(&str, &str)>, String> {
    let mut offset = 0usize;
    for line in fm_body.split_inclusive('\n') {
        let raw_line = line.trim_end_matches('\n');
        let is_doc_end =
            raw_line == "..." || raw_line.starts_with("... ") || raw_line.starts_with("...\t");
        if is_doc_end {
            let after_marker = &fm_body[offset + line.len()..];
            if after_marker
                .lines()
                .map(str::trim)
                .any(|l| !l.is_empty() && !l.starts_with('#'))
            {
                return Err(
                    "frontmatter contains content after YAML '...' document-end marker".to_owned(),
                );
            }
            return Ok(Some((&fm_body[..offset], &fm_body[offset..])));
        }
        offset += line.len();
    }
    Ok(None)
}

fn frontmatter_values_equal(a: &FrontmatterValue, b: &FrontmatterValue) -> bool {
    match (a, b) {
        (FrontmatterValue::Null, FrontmatterValue::Null) => true,
        (FrontmatterValue::Bool(x), FrontmatterValue::Bool(y)) => x == y,
        (FrontmatterValue::Int(x), FrontmatterValue::Int(y)) => x == y,
        (FrontmatterValue::Float(x), FrontmatterValue::Float(y)) => {
            (x.is_nan() && y.is_nan()) || x == y
        }
        (FrontmatterValue::String(x), FrontmatterValue::String(y)) => x == y,
        (FrontmatterValue::Seq(xs), FrontmatterValue::Seq(ys)) => {
            xs.len() == ys.len()
                && xs
                    .iter()
                    .zip(ys.iter())
                    .all(|(x, y)| frontmatter_values_equal(x, y))
        }
        (FrontmatterValue::Map(xm), FrontmatterValue::Map(ym)) => {
            xm.len() == ym.len()
                && xm
                    .iter()
                    .zip(ym.iter())
                    .all(|((kx, vx), (ky, vy))| kx == ky && frontmatter_values_equal(vx, vy))
        }
        _ => false,
    }
}

/// Splice `keywords` and `search_questions` into a note's YAML frontmatter without altering
/// unrelated frontmatter keys or the note body.
///
/// Fails closed if existing frontmatter is malformed, uses flow-style root syntax (`{...}`),
/// has non-comment content after a YAML `...` document-end marker, or fails round-trip
/// verification of replaced keys, preserved keys, or body hash invariance.
pub fn apply_enrichment_to_note(
    raw_text: &str,
    keywords: &[String],
    search_questions: &[String],
) -> Result<String, String> {
    let clean_kw = sanitize_list(keywords, MAX_KEYWORDS);
    let clean_sq = sanitize_list(search_questions, MAX_SEARCH_QUESTIONS);
    if clean_kw.is_empty() && clean_sq.is_empty() {
        return Ok(raw_text.to_owned());
    }

    let normalized = raw_text.replace("\r\n", "\n").replace('\r', "\n");
    let parsed = parse_document(normalized.as_bytes()).map_err(|_| "invalid UTF-8".to_owned())?;
    if let Some(err) = parsed.frontmatter_error {
        return Err(format!("existing frontmatter is malformed: {err}"));
    }

    let before_body_hash = body_content_sha256(normalized.get(parsed.body_offset..).unwrap_or(""));

    let mut rendered_fields = String::new();
    let mut keys_to_replace: Vec<&str> = Vec::with_capacity(2);
    if !clean_kw.is_empty() {
        keys_to_replace.push("keywords");
        let kw_json = serde_json::to_string(&Value::Array(
            clean_kw.iter().cloned().map(Value::String).collect(),
        ))
        .map_err(|e| format!("failed to encode keywords: {e}"))?;
        rendered_fields.push_str("keywords: ");
        rendered_fields.push_str(&kw_json);
        rendered_fields.push('\n');
    }
    if !clean_sq.is_empty() {
        keys_to_replace.push("search_questions");
        let sq_json = serde_json::to_string(&Value::Array(
            clean_sq.iter().cloned().map(Value::String).collect(),
        ))
        .map_err(|e| format!("failed to encode search_questions: {e}"))?;
        rendered_fields.push_str("search_questions: ");
        rendered_fields.push_str(&sq_json);
        rendered_fields.push('\n');
    }

    let updated = if parsed.frontmatter.is_some() && normalized.starts_with("---\n") {
        let fm_end = find_frontmatter_close(&normalized)
            .ok_or_else(|| "could not locate closing frontmatter delimiter".to_owned())?;
        let fm_body = &normalized[4..fm_end.content_end];
        if is_flow_root_frontmatter(fm_body) {
            return Err("flow-root YAML frontmatter is unsupported for safe splicing".to_owned());
        }
        let (fm_active, doc_end_tail) = match split_yaml_document_end(fm_body)? {
            Some((before, marker_tail)) => (before, marker_tail),
            None => (fm_body, ""),
        };
        let cleaned_fm = strip_yaml_keys(fm_active, &keys_to_replace);
        let tail = &normalized[fm_end.after_close..];
        let mut out = String::with_capacity(normalized.len() + rendered_fields.len() + 16);
        out.push_str("---\n");
        out.push_str(&cleaned_fm);
        if !cleaned_fm.is_empty() && !cleaned_fm.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&rendered_fields);
        if !doc_end_tail.is_empty() {
            out.push_str(doc_end_tail);
            if !doc_end_tail.ends_with('\n') {
                out.push('\n');
            }
        }
        out.push_str("---");
        out.push_str(tail);
        out
    } else {
        let mut out = String::with_capacity(normalized.len() + rendered_fields.len() + 16);
        out.push_str("---\n");
        out.push_str(&rendered_fields);
        out.push_str("---\n\n");
        out.push_str(&normalized);
        out
    };

    // Fail-closed round-trip parse check, body hash invariance, and non-replaced key preservation.
    let reparsed = parse_document(updated.as_bytes())
        .map_err(|_| "rewritten note failed UTF-8 parse".to_owned())?;
    if let Some(err) = reparsed.frontmatter_error {
        return Err(format!("rewritten note has invalid frontmatter: {err}"));
    }
    let after_body_hash = body_content_sha256(updated.get(reparsed.body_offset..).unwrap_or(""));
    if before_body_hash != after_body_hash {
        return Err("body hash invariance violated while applying enrichment".to_owned());
    }
    let after_fm = reparsed
        .frontmatter
        .as_ref()
        .ok_or_else(|| "rewritten note lost parsed frontmatter".to_owned())?;
    if !clean_kw.is_empty() {
        let expected_kw =
            FrontmatterValue::Seq(clean_kw.into_iter().map(FrontmatterValue::String).collect());
        if !after_fm
            .get("keywords")
            .is_some_and(|v| frontmatter_values_equal(v, &expected_kw))
        {
            return Err(
                "round-trip verification failed: replaced key 'keywords' does not match expected list"
                    .to_owned(),
            );
        }
    }
    if !clean_sq.is_empty() {
        let expected_sq =
            FrontmatterValue::Seq(clean_sq.into_iter().map(FrontmatterValue::String).collect());
        if !after_fm
            .get("search_questions")
            .is_some_and(|v| frontmatter_values_equal(v, &expected_sq))
        {
            return Err(
                "round-trip verification failed: replaced key 'search_questions' does not match expected list"
                    .to_owned(),
            );
        }
    }
    if let Some(before_fm) = parsed.frontmatter.as_ref() {
        for (k, before_val) in before_fm {
            if keys_to_replace.contains(&k.as_str()) {
                continue;
            }
            let Some(after_val) = after_fm.get(k) else {
                return Err(format!(
                    "round-trip verification failed: non-replaced key '{k}' disappeared"
                ));
            };
            if !frontmatter_values_equal(before_val, after_val) {
                return Err(format!(
                    "round-trip verification failed: non-replaced key '{k}' changed"
                ));
            }
        }
    }
    for k in after_fm.keys() {
        if keys_to_replace.contains(&k.as_str()) {
            continue;
        }
        if !parsed
            .frontmatter
            .as_ref()
            .is_some_and(|bfm| bfm.contains_key(k))
        {
            return Err(format!(
                "round-trip verification failed: unexpected extra key '{k}' appeared"
            ));
        }
    }

    Ok(updated)
}

struct FmClose {
    content_end: usize,
    after_close: usize,
}

fn find_frontmatter_close(text: &str) -> Option<FmClose> {
    let mut offset = 4usize; // right after opening "---\n"
    for line in text[4..].split_inclusive('\n') {
        let trimmed = line.trim_end_matches('\n');
        // Match `tb_syntax::parse_frontmatter` strictly: only `---` closes frontmatter.
        if trimmed == "---" {
            return Some(FmClose {
                content_end: offset,
                after_close: offset + trimmed.len(),
            });
        }
        offset += line.len();
    }
    None
}

fn strip_yaml_keys(fm_body: &str, keys: &[&str]) -> String {
    let mut out = String::with_capacity(fm_body.len());
    let mut skipping_block = false;
    let mut flow_depth: i32 = 0;
    let mut pending_trivia: Vec<&str> = Vec::new();

    let count_flow_delta = |s: &str| -> i32 {
        let mut in_single = false;
        let mut in_double = false;
        let mut escaped = false;
        let mut delta = 0i32;
        let mut prev: Option<char> = None;
        let mut chars = s.chars().peekable();
        while let Some(ch) = chars.next() {
            if escaped {
                escaped = false;
                prev = Some(ch);
                continue;
            }
            if in_double {
                if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_double = false;
                }
                prev = Some(ch);
                continue;
            }
            if in_single {
                if ch == '\'' {
                    if chars.peek() == Some(&'\'') {
                        let _ = chars.next();
                        prev = Some('\'');
                        continue;
                    }
                    in_single = false;
                }
                prev = Some(ch);
                continue;
            }
            let at_scalar_start = prev.is_none()
                || prev.is_some_and(|p| p.is_whitespace() || matches!(p, '[' | '{' | ',' | ':'));
            match ch {
                '"' if at_scalar_start => in_double = true,
                '\'' if at_scalar_start => in_single = true,
                '#' if prev.is_none() || prev.is_some_and(char::is_whitespace) => break,
                '[' | '{' => delta += 1,
                ']' | '}' => delta -= 1,
                _ => {}
            }
            prev = Some(ch);
        }
        delta
    };

    for line in fm_body.split_inclusive('\n') {
        let is_indented = line.starts_with(' ') || line.starts_with('\t');
        let trimmed = line.trim();
        if skipping_block {
            if flow_depth > 0 {
                flow_depth = (flow_depth + count_flow_delta(line)).max(0);
                if flow_depth == 0 {
                    skipping_block = false;
                }
                continue;
            }
            if trimmed.is_empty() || trimmed.starts_with('#') {
                pending_trivia.push(line);
                continue;
            }
            if is_indented
                || trimmed == "-"
                || trimmed.starts_with("- ")
                || trimmed.starts_with("-\t")
            {
                pending_trivia.clear();
                continue;
            }
            // Non-trivia unrelated line: flush buffered blank/comment lines so inter-key trivia survives.
            for trivia in pending_trivia.drain(..) {
                out.push_str(trivia);
            }
            skipping_block = false;
        }
        if !is_indented && let Some((k, rest)) = line.split_once(':') {
            let key_clean = k.trim().trim_matches('"').trim_matches('\'');
            if keys.contains(&key_clean) {
                let rest_trimmed = rest.trim();
                let delta = count_flow_delta(rest);
                if (rest_trimmed.starts_with('[') || rest_trimmed.starts_with('{')) && delta == 0 {
                    // Closed single-line flow collection (`keywords: ["a"]`): do not skip following lines.
                    skipping_block = false;
                    flow_depth = 0;
                } else {
                    skipping_block = true;
                    flow_depth = delta.max(0);
                }
                continue;
            }
        }
        out.push_str(line);
    }
    for trivia in pending_trivia.drain(..) {
        out.push_str(trivia);
    }
    out
}

/// Summary and atomic write operations produced by [`build_enrichment_apply_plan`].
#[derive(Clone, Debug)]
pub struct EnrichmentApplyPlan {
    pub ops_by_repo: BTreeMap<String, Vec<IngestWriteOp>>,
    pub planned_writes: usize,
    pub skipped_unchanged: usize,
    pub skipped_already_enriched: usize,
    pub skipped_missing_cache: usize,
    pub skipped_excluded: usize,
    pub errors: Vec<String>,
}

/// Build CAS-bound write operations for every note matching a valid cache entry for
/// `(note_hash, model, prompt_version)`.
///
/// Refuses to mutate read-only `dependency` workspace members (`CODING_STANDARDS.md` Rule 17).
#[must_use]
pub fn build_enrichment_apply_plan(
    snapshot: &VaultSnapshot,
    cache: &EnrichmentCache,
    model: &str,
    prompt_version: &str,
    repo_filter: Option<&str>,
    overwrite_existing: bool,
) -> EnrichmentApplyPlan {
    build_enrichment_apply_plan_with_options(
        snapshot,
        cache,
        model,
        prompt_version,
        overwrite_existing,
        EnrichmentOptions {
            repo_filter,
            exclude_prefixes: &[],
            keywords_only: false,
        },
    )
}

/// Build CAS-bound write operations with explicit [`EnrichmentOptions`].
#[must_use]
pub fn build_enrichment_apply_plan_with_options(
    snapshot: &VaultSnapshot,
    cache: &EnrichmentCache,
    model: &str,
    prompt_version: &str,
    overwrite_existing: bool,
    options: EnrichmentOptions<'_>,
) -> EnrichmentApplyPlan {
    let mut ops_by_repo: BTreeMap<String, Vec<IngestWriteOp>> = BTreeMap::new();
    let mut planned_writes = 0usize;
    let mut skipped_unchanged = 0usize;
    let mut skipped_already_enriched = 0usize;
    let mut skipped_missing_cache = 0usize;
    let mut skipped_excluded = 0usize;
    let mut errors = Vec::new();

    if let Some(target_repo) = options.repo_filter
        && let Some(meta) = snapshot.members.get(target_repo)
        && meta.role.eq_ignore_ascii_case("dependency")
    {
        errors.push(format!(
            "policy/read_only_member: refusing to enrich read-only dependency repo '{target_repo}'"
        ));
        return EnrichmentApplyPlan {
            ops_by_repo,
            planned_writes,
            skipped_unchanged,
            skipped_already_enriched,
            skipped_missing_cache,
            skipped_excluded,
            errors,
        };
    }

    for (loc, file) in &snapshot.files {
        if options.repo_filter.is_some_and(|r| loc.repo != r) {
            continue;
        }
        if snapshot
            .members
            .get(&loc.repo)
            .is_some_and(|m| m.role.eq_ignore_ascii_case("dependency"))
        {
            continue;
        }
        if is_excluded_path(&loc.path, options.exclude_prefixes) {
            skipped_excluded += 1;
            continue;
        }
        let body = file.body();
        if body.trim().is_empty() {
            continue;
        }
        if !overwrite_existing
            && is_already_enriched(file.doc.frontmatter.as_ref(), options.keywords_only)
        {
            skipped_already_enriched += 1;
            continue;
        }
        let note_hash = body_content_sha256(body);
        let Some(rec) = cache.get(&note_hash, model, prompt_version) else {
            skipped_missing_cache += 1;
            continue;
        };
        let kws: &[String] = &rec.keywords;
        let sqs: &[String] = if options.keywords_only {
            &[]
        } else {
            &rec.search_questions
        };
        if kws.is_empty() && sqs.is_empty() {
            skipped_unchanged += 1;
            continue;
        }
        match apply_enrichment_to_note(&file.raw_text, kws, sqs) {
            Ok(updated) => {
                if updated.as_str() == &*file.raw_text {
                    skipped_unchanged += 1;
                } else {
                    ops_by_repo
                        .entry(loc.repo.clone())
                        .or_default()
                        .push(IngestWriteOp {
                            locator: loc.clone(),
                            content: updated,
                            expected_hash: Some(file.short_hash.clone()),
                        });
                    planned_writes += 1;
                }
            }
            Err(err) => errors.push(format!("{}/{}: {err}", loc.repo, loc.path)),
        }
    }

    EnrichmentApplyPlan {
        ops_by_repo,
        planned_writes,
        skipped_unchanged,
        skipped_already_enriched,
        skipped_missing_cache,
        skipped_excluded,
        errors,
    }
}

/// Result of [`build_simulated_enriched_index_with_options`].
pub struct SimulatedEnrichedIndex {
    pub index: SearchIndex,
    pub enriched_notes: usize,
    pub skipped_excluded: usize,
}

/// Build an in-memory enriched [`SearchIndex`] overlaying cached `(keywords, search_questions)`
/// onto a [`VaultSnapshot`] WITHOUT modifying disk — used for paired G5 pre-apply evaluation.
///
/// Mirrors [`build_enrichment_apply_plan`] semantics: skips read-only `dependency` members,
/// respects `overwrite_existing`, replaces (never double-counts) `keywords`/`search_questions`,
/// and preserves `snapshot.search.default_reference_days()` for unconfounded freshness parity.
#[must_use]
pub fn build_simulated_enriched_index(
    snapshot: &VaultSnapshot,
    cache: &EnrichmentCache,
    model: &str,
    prompt_version: &str,
    overwrite_existing: bool,
) -> (SearchIndex, usize) {
    let sim = build_simulated_enriched_index_with_options(
        snapshot,
        cache,
        model,
        prompt_version,
        overwrite_existing,
        EnrichmentOptions::default(),
    );
    (sim.index, sim.enriched_notes)
}

/// Build an in-memory enriched [`SearchIndex`] with explicit [`EnrichmentOptions`], mirroring
/// [`build_enrichment_apply_plan_with_options`] 1:1.
#[must_use]
pub fn build_simulated_enriched_index_with_options(
    snapshot: &VaultSnapshot,
    cache: &EnrichmentCache,
    model: &str,
    prompt_version: &str,
    overwrite_existing: bool,
    options: EnrichmentOptions<'_>,
) -> SimulatedEnrichedIndex {
    let mut enriched_notes = 0usize;
    let mut skipped_excluded = 0usize;
    let mut docs_owned: Vec<(Locator, String, String, String, String, FreshnessMeta)> =
        Vec::with_capacity(snapshot.files.len());

    for (loc, file) in &snapshot.files {
        let body = file.body().to_owned();
        let desc = file.description.clone().unwrap_or_default();
        let fm = file.doc.frontmatter.as_ref();
        let in_repo = options.repo_filter.is_none_or(|r| loc.repo == r);
        let is_dependency = snapshot
            .members
            .get(&loc.repo)
            .is_some_and(|m| m.role.eq_ignore_ascii_case("dependency"));
        let is_excluded =
            in_repo && !is_dependency && is_excluded_path(&loc.path, options.exclude_prefixes);
        if is_excluded {
            skipped_excluded += 1;
        }
        let body_non_empty = !body.trim().is_empty();
        let frontmatter_valid = file.doc.frontmatter_error.is_none()
            && !(fm.is_some() && {
                let normalized = file.raw_text.replace("\r\n", "\n").replace('\r', "\n");
                normalized.starts_with("---\n")
                    && find_frontmatter_close(&normalized).is_some_and(|end| {
                        let fm_body = &normalized[4..end.content_end];
                        is_flow_root_frontmatter(fm_body)
                            || split_yaml_document_end(fm_body).is_err()
                    })
            });
        let note_hash = body_content_sha256(&body);
        let has_existing = is_already_enriched(fm, options.keywords_only);
        let cached_rec = if in_repo
            && !is_dependency
            && !is_excluded
            && body_non_empty
            && frontmatter_valid
            && (overwrite_existing || !has_existing)
        {
            cache.get(&note_hash, model, prompt_version).and_then(|r| {
                let kws = sanitize_list(&r.keywords, MAX_KEYWORDS);
                let sqs = if options.keywords_only {
                    Vec::new()
                } else {
                    sanitize_list(&r.search_questions, MAX_SEARCH_QUESTIONS)
                };
                (!kws.is_empty() || !sqs.is_empty()).then_some((kws, sqs))
            })
        } else {
            None
        };

        let mut kw_parts = crate::search_doc::collect_frontmatter_strings(fm, &["aliases"]);
        let mut sq_parts = crate::search_doc::collect_frontmatter_strings(fm, &["questions"]);
        if let Some((clean_kws, clean_sqs)) = cached_rec {
            enriched_notes += 1;
            if clean_kws.is_empty() {
                kw_parts.extend(crate::search_doc::collect_frontmatter_strings(
                    fm,
                    &["keywords"],
                ));
            } else {
                kw_parts.extend(clean_kws);
            }
            if clean_sqs.is_empty() {
                sq_parts.extend(crate::search_doc::collect_frontmatter_strings(
                    fm,
                    &["search_questions"],
                ));
            } else {
                sq_parts.extend(clean_sqs);
            }
        } else {
            kw_parts.extend(crate::search_doc::collect_frontmatter_strings(
                fm,
                &["keywords"],
            ));
            sq_parts.extend(crate::search_doc::collect_frontmatter_strings(
                fm,
                &["search_questions"],
            ));
        }

        let freshness = crate::search_doc::extract_freshness_meta(file);
        docs_owned.push((
            loc.clone(),
            body,
            desc,
            kw_parts.join(" "),
            sq_parts.join(" "),
            freshness,
        ));
    }

    let index = SearchIndex::build_rich_with_config(
        docs_owned
            .iter()
            .map(|(loc, body, desc, kw, sq, fresh)| SearchDocInput {
                locator: loc.clone(),
                body: body.as_str(),
                description: desc.as_str(),
                keywords: kw.as_str(),
                search_questions: sq.as_str(),
                freshness: *fresh,
            }),
        snapshot.search.default_reference_days(),
        snapshot.search.config(),
    );
    SimulatedEnrichedIndex {
        index,
        enriched_notes,
        skipped_excluded,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::IndexedFile;

    #[test]
    fn body_hash_is_invariant_across_enrichment_application_and_roundtrip_parses() {
        let orig = "---\ntype: pattern\ndescription: \"Retry loop\"\n---\n\n# Retry Loop\n\nUse exponential backoff with jitter.\n";
        let h_before =
            body_content_sha256("# Retry Loop\n\nUse exponential backoff with jitter.\n");

        let updated = apply_enrichment_to_note(
            orig,
            &["backoff".into(), "jitter".into(), "Backoff".into()],
            &["How to configure retry backoff?".into()],
        )
        .expect("apply enrichment");

        assert!(updated.contains("type: pattern"));
        assert!(updated.contains("description: \"Retry loop\""));
        assert!(updated.contains("keywords: [\"backoff\",\"jitter\"]"));
        assert!(updated.contains("search_questions: [\"How to configure retry backoff?\"]"));

        let parsed = parse_document(updated.as_bytes()).expect("utf8");
        assert!(parsed.frontmatter_error.is_none());
        let h_after = body_content_sha256(&updated[parsed.body_offset..]);
        assert_eq!(h_before, h_after);

        // Second application with different values cleanly replaces prior keys without duplication.
        let updated2 = apply_enrichment_to_note(
            &updated,
            &["retry".into()],
            &["Why add jitter to retries?".into()],
        )
        .expect("reapply");
        assert_eq!(updated2.matches("keywords:").count(), 1);
        assert_eq!(updated2.matches("search_questions:").count(), 1);
        assert!(updated2.contains("keywords: [\"retry\"]"));
    }

    #[test]
    fn cache_jsonl_fails_closed_on_corrupt_line_and_keys_by_hash_model_prompt() {
        let hash = body_content_sha256("Hello world");
        let rec = EnrichmentRecord {
            schema_version: ENRICH_CACHE_SCHEMA_VERSION.to_owned(),
            repo: "vault".to_owned(),
            path: "a.md".to_owned(),
            note_hash: hash.clone(),
            model: "gpt-4o-mini".to_owned(),
            prompt_version: "v1".to_owned(),
            keywords: vec!["hello".into()],
            search_questions: vec!["What says hello?".into()],
        };
        let mut cache = EnrichmentCache::new();
        cache.insert(rec);
        let serialized = cache.to_jsonl();
        let reloaded = EnrichmentCache::from_jsonl(&serialized).expect("reload valid cache");
        assert!(reloaded.get(&hash, "gpt-4o-mini", "v1").is_some());
        assert!(reloaded.get(&hash, "gpt-4o-mini", "v2").is_none());
        assert!(reloaded.get(&hash, "other-model", "v1").is_none());

        let corrupt = format!("{serialized}{{broken json\n");
        let err = EnrichmentCache::from_jsonl(&corrupt).expect_err("must fail closed");
        assert!(err.contains("line 2"));
    }

    #[test]
    fn heuristic_enrich_produces_deterministic_keywords_and_questions() {
        let (kw, qs) = heuristic_enrich(
            "Zero-TOCTOU Dirfd Confinement",
            Some("How tb-fs-git resolves workspace paths using openat O_NOFOLLOW"),
            "# Zero-TOCTOU Dirfd Confinement\n\n## Path Traversal Guard\nAlways use openat with O_NOFOLLOW.\n",
        );
        assert!(!kw.is_empty());
        assert!(kw.iter().any(|k| k == "openat" || k == "confinement"));
        assert!(!qs.is_empty());
        assert!(qs.iter().any(|q| q.contains("Zero-TOCTOU")));
    }

    #[test]
    fn partial_update_multiline_flow_arrays_quoted_keys_and_dependency_guard_work() {
        // 1. Multiline flow array + quoted key + partial update preserves existing `search_questions`.
        let tricky = "---\ntype: pattern\n\"keywords\": [\n  \"old1\",\n  \"old2\"\n  ]\nsearch_questions:\n  - \"Keep this existing question?\"\n---\n\n# Body\n\nContent.\n";
        let kw_only = apply_enrichment_to_note(tricky, &["fresh".into()], &[])
            .expect("keywords-only update must preserve search_questions");
        assert!(kw_only.contains("keywords: [\"fresh\"]"));
        assert!(kw_only.contains("Keep this existing question?"));
        assert!(!kw_only.contains("old1"));
        assert!(!kw_only.contains("\"keywords\":"));
        let reparsed = parse_document(kw_only.as_bytes()).expect("valid utf8");
        assert!(reparsed.frontmatter_error.is_none());

        // 2. Read-only `dependency` repo is refused by `build_enrichment_apply_plan`.
        let mut snap = VaultSnapshot::empty();
        std::sync::Arc::make_mut(&mut snap.members).insert(
            "dep".to_owned(),
            crate::MemberMeta {
                repo: "dep".to_owned(),
                root: "/tmp/dep".to_owned(),
                role: "dependency".to_owned(),
                deps: Vec::new(),
            },
        );
        let plan = build_enrichment_apply_plan(
            &snap,
            &EnrichmentCache::new(),
            "heuristic-v1",
            "v1",
            Some("dep"),
            false,
        );
        assert!(!plan.errors.is_empty());
        assert!(plan.errors[0].contains("dependency"));
    }

    fn make_indexed_file(repo: &str, path: &str, raw_text: &str) -> IndexedFile {
        let locator = Locator::new(repo, path).expect("valid locator");
        let sha256 = RevisionDigest::of_bytes(raw_text.as_bytes());
        let short_hash = sha256.to_hex()[..16].to_owned();
        let doc = parse_document(raw_text.as_bytes()).expect("valid utf8");
        IndexedFile {
            locator,
            sha256,
            short_hash,
            size_bytes: raw_text.len(),
            raw_text: raw_text.into(),
            description: doc.description.clone(),
            declared_type: doc.declared_type.clone(),
            doc,
        }
    }

    #[test]
    fn exclude_prefix_segment_boundary_and_normalization() {
        assert_eq!(
            normalize_exclude_prefix("  ./templates/// "),
            Some("templates".to_owned())
        );
        assert_eq!(
            normalize_exclude_prefix(r"/ops\runbooks/"),
            Some("ops/runbooks".to_owned())
        );
        for empty in ["", "   ", "/", "///", "./", ".//", "."] {
            assert_eq!(normalize_exclude_prefix(empty), None);
        }

        let prefixes = vec![
            "templates/".to_owned(),
            "./ops/".to_owned(),
            "".to_owned(),
            "///".to_owned(),
        ];
        assert!(is_excluded_path("templates/decision-note.md", &prefixes));
        assert!(is_excluded_path("templates/sub/a.md", &prefixes));
        assert!(is_excluded_path("./templates/sub/a.md", &prefixes));
        assert!(is_excluded_path("ops/runbook.md", &prefixes));

        // Must match strictly on segment boundaries, never string prefixes.
        assert!(!is_excluded_path("templates-notes/a.md", &prefixes));
        assert!(!is_excluded_path("my-templates/a.md", &prefixes));
        assert!(!is_excluded_path("templates.md", &prefixes));
        assert!(!is_excluded_path("ops-extra/a.md", &prefixes));
        assert!(!is_excluded_path("notes/a.md", &prefixes));

        // Empty/slash-only prefix list excludes nothing.
        let blanks = vec!["".to_owned(), "  ".to_owned(), "/".to_owned()];
        assert!(!is_excluded_path("templates/a.md", &blanks));
    }

    #[test]
    fn keywords_only_plan_apply_and_sim_parity() {
        let mut snap = VaultSnapshot::empty();
        std::sync::Arc::make_mut(&mut snap.members).insert(
            "vault".to_owned(),
            crate::MemberMeta {
                repo: "vault".to_owned(),
                root: "/tmp/vault".to_owned(),
                role: "primary".to_owned(),
                deps: Vec::new(),
            },
        );

        let partial_note = "---\ndescription: Partial note with keywords only.\nkeywords: [\"falco\", \"outliner\"]\n---\n\n# Vibelight\n\nFalco crate outliner.\n";
        let blank_kw_note = "---\ndescription: Note with blank keywords placeholder.\nkeywords: [\"\"]\n---\n\n# BlankKw\n\nNeeds real keywords.\n";
        let keep_sq_note = "---\ndescription: Note with existing search_questions.\nsearch_questions:\n  - \"Existing custom question?\"\n---\n\n# KeepSq\n\nKeep my question intact.\n";
        let template_note =
            "---\ndescription: Template placeholder.\n---\n\n# Template\n\nPlaceholder text.\n";

        for (path, raw) in [
            ("inbox/vibelight.md", partial_note),
            ("inbox/blank.md", blank_kw_note),
            ("inbox/keepsq.md", keep_sq_note),
            ("templates/decision.md", template_note),
        ] {
            let f = make_indexed_file("vault", path, raw);
            snap.files.insert(f.locator.clone(), std::sync::Arc::new(f));
        }

        let mut cache = EnrichmentCache::new();
        for (path, kws, sqs) in [
            (
                "inbox/vibelight.md",
                vec!["newkw1".into()],
                vec!["Should not overwrite?".into()],
            ),
            (
                "inbox/blank.md",
                vec!["real_keyword".into()],
                vec!["Should not be written in keywords-only?".into()],
            ),
            (
                "inbox/keepsq.md",
                vec!["preserved_kw".into()],
                vec!["Cached replacement question?".into()],
            ),
            (
                "templates/decision.md",
                vec!["template_kw".into()],
                vec!["Template question?".into()],
            ),
        ] {
            let loc = Locator::new("vault", path).unwrap();
            let nh = body_content_sha256(snap.files[&loc].body());
            cache.insert(EnrichmentRecord {
                schema_version: ENRICH_CACHE_SCHEMA_VERSION.to_owned(),
                repo: "vault".to_owned(),
                path: path.to_owned(),
                note_hash: nh,
                model: "m1".to_owned(),
                prompt_version: "v1".to_owned(),
                keywords: kws,
                search_questions: sqs,
            });
        }

        let excludes = vec!["templates/".to_owned()];
        let opts = EnrichmentOptions {
            repo_filter: Some("vault"),
            exclude_prefixes: &excludes,
            keywords_only: true,
        };

        // 1. Plan: templates excluded; vibelight is AlreadyEnriched; blank [""] is NOT already enriched.
        let report = plan_enrichment_with_options(&snap, &cache, "m1", "v1", true, opts);
        assert_eq!(report.skipped_excluded, 1);
        assert_eq!(report.total_notes, 3);
        assert_eq!(report.already_enriched, 1);
        let status_by_path: BTreeMap<&str, PlanStatus> = report
            .items
            .iter()
            .map(|i| (i.path.as_str(), i.status))
            .collect();
        assert_eq!(
            status_by_path["inbox/vibelight.md"],
            PlanStatus::AlreadyEnriched
        );
        assert_eq!(status_by_path["inbox/blank.md"], PlanStatus::Cached);
        assert_eq!(status_by_path["inbox/keepsq.md"], PlanStatus::Cached);

        // 2. Apply without overwrite: skips vibelight (already_enriched) and templates (excluded),
        // writes blank + keepsq with keywords ONLY (never `search_questions: []`, preserves existing SQ).
        let apply =
            build_enrichment_apply_plan_with_options(&snap, &cache, "m1", "v1", false, opts);
        assert!(apply.errors.is_empty());
        assert_eq!(apply.skipped_excluded, 1);
        assert_eq!(apply.skipped_already_enriched, 1);
        assert_eq!(apply.planned_writes, 2);

        let ops = &apply.ops_by_repo["vault"];
        let blank_op = ops
            .iter()
            .find(|op| op.locator.path == "inbox/blank.md")
            .unwrap();
        assert!(blank_op.content.contains("keywords: [\"real_keyword\"]"));
        assert!(!blank_op.content.contains("search_questions:"));

        let keepsq_op = ops
            .iter()
            .find(|op| op.locator.path == "inbox/keepsq.md")
            .unwrap();
        assert!(keepsq_op.content.contains("keywords: [\"preserved_kw\"]"));
        assert!(keepsq_op.content.contains("Existing custom question?"));
        assert!(!keepsq_op.content.contains("Cached replacement question?"));

        // 3. Apply WITH overwrite: includes vibelight too (3 writes), still excludes templates, still no SQ written.
        let apply_ow =
            build_enrichment_apply_plan_with_options(&snap, &cache, "m1", "v1", true, opts);
        assert_eq!(apply_ow.skipped_excluded, 1);
        assert_eq!(apply_ow.planned_writes, 3);
        let vibe_op = apply_ow.ops_by_repo["vault"]
            .iter()
            .find(|op| op.locator.path == "inbox/vibelight.md")
            .unwrap();
        assert!(vibe_op.content.contains("keywords: [\"newkw1\"]"));
        assert!(!vibe_op.content.contains("search_questions:"));

        // 4. Simulation parity: matches apply counts/fields identically and skips excluded prefixes.
        let sim =
            build_simulated_enriched_index_with_options(&snap, &cache, "m1", "v1", false, opts);
        assert_eq!(sim.skipped_excluded, apply.skipped_excluded);
        assert_eq!(sim.enriched_notes, apply.planned_writes);
        // `preserved_kw` matches keepsq.md, while cached replacement question was NOT injected!
        let kw_hits = sim.index.query("preserved_kw", false, None, None, 5);
        assert!(kw_hits.iter().any(|h| h.locator.path == "inbox/keepsq.md"));
        let existing_sq_hits = sim
            .index
            .query("Existing custom question", false, None, None, 5);
        assert!(
            existing_sq_hits
                .iter()
                .any(|h| h.locator.path == "inbox/keepsq.md")
        );
        let forbidden_sq_hits =
            sim.index
                .query("Cached replacement question", false, None, None, 5);
        assert!(forbidden_sq_hits.is_empty());
        // Excluded template keyword must NOT be overlaid into simulation.
        let tpl_hits = sim.index.query("template_kw", false, None, None, 5);
        assert!(tpl_hits.is_empty());
    }

    #[test]
    fn heuristic_enrich_bilingual_ru_en_and_wikilink_hygiene() {
        // 1. Pure Russian note -> 100% Russian questions, boilerplate RU headings skipped.
        let (ru_kw, ru_qs) = heuristic_enrich(
            "Архитектура индексации памяти",
            Some("Как устроен поиск по графу заметок и оценка свежести документов"),
            "# Архитектура индексации памяти\n\n## Ссылки\n[[other]]\n\n## Детерминированный обход графа\nИспользует CSR и кэширование 41b711a deadbeef01.\n",
        );
        assert!(!ru_kw.is_empty());
        assert!(!ru_kw.iter().any(|k| k == "41b711a" || k == "deadbeef01"));
        assert!(!ru_kw.iter().any(|k| k == "который" || k == "можно"));
        assert!(!ru_qs.is_empty());
        for q in &ru_qs {
            assert!(
                !q.starts_with("What is ")
                    && !q.starts_with("Which note explains:")
                    && !q.starts_with("How does "),
                "Russian note emitted English boilerplate question: {q}"
            );
            assert!(!q.contains("??"), "double question mark in: {q}");
            assert!(
                !q.contains("Ссылки"),
                "boilerplate heading not skipped: {q}"
            );
        }
        assert!(ru_qs.iter().any(|q| q.starts_with("Что такое ")));
        assert!(
            ru_qs
                .iter()
                .any(|q| q.starts_with("Какая заметка объясняет:"))
        );
        assert!(
            ru_qs
                .iter()
                .any(|q| q.contains("Детерминированный обход графа"))
        );

        // 2. Pure English note -> 100% English questions, boilerplate EN headings skipped.
        let (en_kw, en_qs) = heuristic_enrich(
            "Circuit Breaker Pattern?",
            Some(
                "Prevents cascading failures using [[backoff-policy|exponential backoff]] and [[jitter-guide#tuning]] across long descriptions that must truncate cleanly at a word boundary rather than slicing midwordtokenhere.",
            ),
            "# Circuit Breaker Pattern?\n\n## References\n- https://github.com/example\n\n## See Also\n- [[foo]]\n\n## [[pattern-blocker-rubric-grading]] Recovery Flow\nHandles retry storms and commit 7bf6e8a9.\n",
        );
        assert!(!en_kw.iter().any(|k| k == "7bf6e8a9" || k == "github"));
        assert!(!en_qs.is_empty());
        for q in &en_qs {
            assert!(!q.contains("[["), "raw `[[` leaked into question: {q}");
            assert!(!q.contains("]]"), "raw `]]` leaked into question: {q}");
            assert!(!q.contains("??"), "double `??` leaked into question: {q}");
            assert!(
                !q.contains("References") && !q.contains("See Also"),
                "boilerplate EN heading leaked: {q}"
            );
            assert!(
                !q.contains("midwordtoken"),
                "truncation sliced mid-word: {q}"
            );
        }
        // Title already ended with `?` -> emitted verbatim without double `?` or wrapper.
        assert_eq!(en_qs[0], "Circuit Breaker Pattern?");
        assert!(en_qs[1].starts_with("Which note explains: "));
        assert!(en_qs[1].contains("exponential backoff"));
        assert!(en_qs[1].contains("jitter guide"));
        assert!(
            en_qs
                .iter()
                .any(|q| q.contains("pattern blocker rubric grading"))
        );

        // 3. Unclosed/truncated wikilink in description never leaks `[[`.
        let (_, unclosed_qs) = heuristic_enrich(
            "Video Notes",
            Some("Summary of agent workflow mentioning [[jevagenth"),
            "# Video Notes\n\nContent.\n",
        );
        for q in &unclosed_qs {
            assert!(
                !q.contains("[[") && !q.contains("]]"),
                "leaked brackets: {q}"
            );
        }

        // 4. Bilingual note: EN title + RU description + RU H2 -> EN title Q, RU desc Q, RU H2 Q.
        let (_, bi_qs) = heuristic_enrich(
            "Hybrid Reranker Pipeline",
            Some("Объединяет лексический BM25 и семантический поиск через RRF."),
            "# Hybrid Reranker Pipeline\n\n## Ограничение памяти и кэш\nИспользует f16.\n",
        );
        assert_eq!(bi_qs.len(), 3);
        assert!(
            bi_qs[0].starts_with("What is Hybrid Reranker Pipeline"),
            "EN title should get EN Q: {}",
            bi_qs[0]
        );
        assert!(
            bi_qs[1].starts_with("Какая заметка объясняет:"),
            "RU description should get RU Q: {}",
            bi_qs[1]
        );
        assert!(
            bi_qs[2].starts_with(
                "Как Hybrid Reranker Pipeline рассматривает Ограничение памяти и кэш?"
            ),
            "RU H2 should get RU Q without mixed boilerplate: {}",
            bi_qs[2]
        );

        // 5. Determinism check.
        let (kw_a, qs_a) = heuristic_enrich(
            "Hybrid Reranker Pipeline",
            Some("Объединяет лексический BM25 и семантический поиск через RRF."),
            "# Hybrid Reranker Pipeline\n\n## Ограничение памяти и кэш\nИспользует f16.\n",
        );
        assert_eq!(qs_a, bi_qs);
        let (kw_b, _) = heuristic_enrich(
            "Hybrid Reranker Pipeline",
            Some("Объединяет лексический BM25 и семантический поиск через RRF."),
            "# Hybrid Reranker Pipeline\n\n## Ограничение памяти и кэш\nИспользует f16.\n",
        );
        assert_eq!(kw_a, kw_b);
    }

    #[test]
    fn apply_enrichment_preserves_description_and_guards_yaml_edge_cases() {
        // 1. Existing description, type, status, and blank line after single-line `keywords: ["old"]` survive unchanged.
        let with_blank = "---\ntype: pattern\nstatus: current\ndescription: \"Critical invariant\"\nkeywords: [\"old\"]\n\ntags: [\"rust\"]\n---\n\n# Body\n\nHello.\n";
        let updated = apply_enrichment_to_note(with_blank, &["new_kw".into()], &[])
            .expect("splice single-line flow keywords");
        assert!(
            updated.contains("\n\ntags: [\"rust\"]"),
            "blank line after closed single-line flow array was eaten:\n{updated}"
        );
        let reparsed = parse_document(updated.as_bytes()).expect("utf8");
        assert!(reparsed.frontmatter_error.is_none());
        let fm = reparsed.frontmatter.as_ref().expect("fm");
        assert_eq!(
            fm.get("description").and_then(FrontmatterValue::as_str),
            Some("Critical invariant")
        );
        assert_eq!(
            fm.get("type").and_then(FrontmatterValue::as_str),
            Some("pattern")
        );
        assert_eq!(
            fm.get("status").and_then(FrontmatterValue::as_str),
            Some("current")
        );
        assert!(fm.get("search_questions").is_none());

        // 2. YAML trailing `...` document-end marker splices `keywords` BEFORE `...` so saphyr parses it.
        let with_doc_end = "---\ndescription: \"Trailing doc end\"\n...\n---\n\n# Body\n\nText.\n";
        let spliced = apply_enrichment_to_note(with_doc_end, &["alpha".into()], &[])
            .expect("splice before trailing ...");
        let kw_pos = spliced.find("keywords:").expect("keywords present");
        let end_pos = spliced.find("\n...\n").expect("... preserved");
        assert!(
            kw_pos < end_pos,
            "keywords must be spliced before `...`:\n{spliced}"
        );
        let reparsed_end = parse_document(spliced.as_bytes()).expect("utf8");
        assert!(reparsed_end.frontmatter_error.is_none());
        let fm_end = reparsed_end.frontmatter.as_ref().expect("fm");
        assert!(matches!(
            fm_end.get("keywords"),
            Some(FrontmatterValue::Seq(seq)) if !seq.is_empty()
        ));
        assert_eq!(
            fm_end.get("description").and_then(FrontmatterValue::as_str),
            Some("Trailing doc end")
        );

        // 3. Non-comment content after `...` fails closed.
        let bad_doc_end = "---\ndescription: \"x\"\n...\nextra: 1\n---\n\n# Body\n";
        assert!(apply_enrichment_to_note(bad_doc_end, &["alpha".into()], &[]).is_err());

        // 4. Flow-root frontmatter `{description: "x"}` fails closed.
        let flow_root = "---\n{description: \"x\", type: \"note\"}\n---\n\n# Body\n";
        let flow_err = apply_enrichment_to_note(flow_root, &["alpha".into()], &[])
            .expect_err("flow-root frontmatter must fail closed");
        assert!(flow_err.contains("flow-root"));

        // 5. `EnrichmentRecord::sanitize()` accepts non-empty keywords with empty `search_questions: []`.
        let mut rec = EnrichmentRecord {
            schema_version: ENRICH_CACHE_SCHEMA_VERSION.to_owned(),
            repo: "vault".to_owned(),
            path: "a.md".to_owned(),
            note_hash: body_content_sha256("Hello"),
            model: "heuristic-v1".to_owned(),
            prompt_version: "v1".to_owned(),
            keywords: vec!["alpha".into(), "ALPHA".into(), " ".into()],
            search_questions: Vec::new(),
        };
        rec.sanitize()
            .expect("keywords-only record must sanitize cleanly");
        assert_eq!(rec.keywords, vec!["alpha".to_owned()]);
        assert!(rec.search_questions.is_empty());

        // 6. B1 regression: plain-scalar `#` (`c#`) and mid-word apostrophe (`don't`, `doesn't`)
        //    inside YAML flow arrays must NOT desynchronize flow depth or eat following keys.
        for (label, doc) in [
            (
                "c# in flow array",
                "---\nkeywords: [c#, rust]\ndescription: \"Keep C# desc\"\nsearch_questions: [\"Keep Q?\"]\n---\n\n# Body\n\nText.\n",
            ),
            (
                "don't in flow array",
                "---\nkeywords: [don't, rust]\ndescription: \"Keep apostrophe desc\"\nsearch_questions: [\"Keep Q?\"]\n---\n\n# Body\n\nText.\n",
            ),
            (
                "doesn't in search_questions flow array",
                "---\ndescription: \"Keep desc\"\nsearch_questions: [Why doesn't this work?]\ntags: [\"ops\"]\n---\n\n# Body\n\nText.\n",
            ),
            (
                "YAML escaped '' inside single-quoted flow element",
                "---\nkeywords: ['don''t]x', 'rust']\ndescription: \"Keep escaped quote desc\"\n---\n\n# Body\n\nText.\n",
            ),
        ] {
            let sqs: Vec<String> = if label.contains("search_questions") {
                vec!["Updated Q?".to_owned()]
            } else {
                Vec::new()
            };
            let res = apply_enrichment_to_note(doc, &["fresh_kw".into()], &sqs)
                .unwrap_or_else(|e| panic!("B1 case '{label}' failed: {e}"));
            let rp = parse_document(res.as_bytes()).expect("utf8");
            assert!(rp.frontmatter_error.is_none(), "case '{label}'");
            let rfm = rp.frontmatter.as_ref().expect("fm");
            assert!(
                rfm.get("description").is_some(),
                "case '{label}' lost description:\n{res}"
            );
            if !label.contains("search_questions") && doc.contains("search_questions:") {
                assert!(
                    rfm.get("search_questions").is_some(),
                    "case '{label}' lost search_questions:\n{res}"
                );
            }
            if doc.contains("tags:") {
                assert!(
                    rfm.get("tags").is_some(),
                    "case '{label}' lost tags:\n{res}"
                );
            }
        }

        // 7. NB1 regression: column-0 `# comment` inside stripped block sequence is discarded with
        //    the stripped block, while a trailing `# comment` before the next key is preserved.
        let with_comments = "---\nkeywords:\n  - old1\n# mid-block comment\n  - old2\n# keep trailing comment\ndescription: \"Preserved\"\n---\n\n# Body\n\nText.\n";
        let res_comments = apply_enrichment_to_note(with_comments, &["fresh".into()], &[])
            .expect("mid-block and trailing comments handled");
        assert!(
            !res_comments.contains("old1") && !res_comments.contains("old2"),
            "old block items leaked:\n{res_comments}"
        );
        assert!(
            !res_comments.contains("# mid-block comment"),
            "mid-block comment leaked:\n{res_comments}"
        );
        assert!(
            res_comments.contains("# keep trailing comment"),
            "trailing comment before next key lost:\n{res_comments}"
        );
        assert!(res_comments.contains("description: \"Preserved\""));

        // 8. NB3 regression: digit/symbol-only description & H2 fall back to `note_lang` (RU).
        let (_, ru_num_qs) = heuristic_enrich(
            "Протокол обмена",
            Some("2026-11-30 #42"),
            "# Протокол обмена\n\n## 2026-11-30\nПодробное описание на русском языке для определения языка.\n",
        );
        assert_eq!(ru_num_qs.len(), 3);
        assert!(
            ru_num_qs[1].starts_with("Какая заметка объясняет:"),
            "0-letter description on RU note should fall back to RU: {}",
            ru_num_qs[1]
        );
        assert!(
            ru_num_qs[2].starts_with("Как Протокол обмена рассматривает 2026-11-30?"),
            "0-letter H2 on RU note should fall back to RU: {}",
            ru_num_qs[2]
        );
    }

    #[test]
    fn t8_simulated_enriched_index_preserves_stemming_and_synonyms_config() {
        let raw = "---\ntype: note\ndescription: \"Agent isolation\"\n---\n\n# Sandbox\n\nAgent sandboxing guide.\n";
        let file = make_indexed_file("vault", "ops/sandbox.md", raw);
        let loc = file.locator.clone();
        let mut files = BTreeMap::new();
        files.insert(loc.clone(), std::sync::Arc::new(file));
        let mut members = BTreeMap::new();
        members.insert(
            "vault".to_owned(),
            crate::MemberMeta {
                repo: "vault".to_owned(),
                root: "/virtual".to_owned(),
                role: "primary".to_owned(),
                deps: vec![],
            },
        );
        let synonyms = tb_search::SynonymTable::from_groups(
            vec![vec!["песочница".into(), "sandbox".into()]],
            0.5,
        )
        .unwrap();
        let cfg = tb_search::SearchConfig {
            stemming: false,
            synonym_weight: 0.5,
            synonyms: synonyms.clone(),
            ..tb_search::SearchConfig::default()
        };
        let search = SearchIndex::build_rich_with_config(
            [SearchDocInput {
                locator: loc.clone(),
                body: "# Sandbox\n\nAgent sandboxing guide.\n",
                description: "Agent isolation",
                keywords: "",
                search_questions: "",
                freshness: tb_search::FreshnessMeta::default(),
            }],
            None,
            cfg,
        );
        let snap = VaultSnapshot {
            generation: tb_contracts::Generation(1),
            members: std::sync::Arc::new(members),
            files,
            registry: std::sync::Arc::new(tb_schema::SchemaRegistry::default()),
            graph: std::sync::Arc::new(tb_graph::TypedLinkGraph::build(vec![loc], &[])),
            search: std::sync::Arc::new(search),
            diagnostics: std::sync::Arc::new(vec![]),
            path_index: BTreeMap::new(),
            stem_index: BTreeMap::new(),
            indexed_symlinks: std::collections::BTreeSet::new(),
            member_paths: std::sync::Arc::new(std::collections::BTreeMap::new()),
            recall_index: std::sync::Arc::new(std::collections::BTreeMap::new()),
        };

        let sim = build_simulated_enriched_index_with_options(
            &snap,
            &EnrichmentCache::default(),
            "heuristic",
            "v1",
            false,
            EnrichmentOptions::default(),
        );
        assert!(!sim.index.stemming());
        assert_eq!(sim.index.synonyms(), &synonyms);
        assert!((sim.index.synonyms().weight() - 0.5).abs() < 1e-12);
    }

    #[test]
    fn t5_simulated_enriched_index_preserves_title_weight_and_recalls_slug() {
        // Backward-compatible serde default: JSON lacking `title` deserializes to `title == 0.0`.
        let legacy_weights: tb_search::SearchWeights = serde_json::from_str(
            r#"{"body":1.0,"description":3.0,"keywords":2.2,"search_questions":1.4}"#,
        )
        .expect("legacy SearchWeights JSON without title must deserialize");
        assert_eq!(legacy_weights.title, 0.0);

        let raw = "---\ntype: note\ndescription: \"Заметка о ядре\"\n---\n\n# Подсистема\n\nТолько русский текст.\n";
        let file = make_indexed_file("vault", "notes/rust-memory-kernel.md", raw);
        let loc = file.locator.clone();
        let mut files = BTreeMap::new();
        files.insert(loc.clone(), std::sync::Arc::new(file));
        let mut members = BTreeMap::new();
        members.insert(
            "vault".to_owned(),
            crate::MemberMeta {
                repo: "vault".to_owned(),
                root: "/virtual".to_owned(),
                role: "primary".to_owned(),
                deps: vec![],
            },
        );
        let cfg = tb_search::SearchConfig {
            weights: tb_search::SearchWeights {
                title: 1.5,
                ..tb_search::SearchWeights::default()
            },
            ..tb_search::SearchConfig::default()
        };
        let search = SearchIndex::build_rich_with_config(
            [SearchDocInput {
                locator: loc.clone(),
                body: "# Подсистема\n\nТолько русский текст.\n",
                description: "Заметка о ядре",
                keywords: "",
                search_questions: "",
                freshness: tb_search::FreshnessMeta::default(),
            }],
            None,
            cfg,
        );
        let snap = VaultSnapshot {
            generation: tb_contracts::Generation(1),
            members: std::sync::Arc::new(members),
            files,
            registry: std::sync::Arc::new(tb_schema::SchemaRegistry::default()),
            graph: std::sync::Arc::new(tb_graph::TypedLinkGraph::build(vec![loc.clone()], &[])),
            search: std::sync::Arc::new(search),
            diagnostics: std::sync::Arc::new(vec![]),
            path_index: BTreeMap::new(),
            stem_index: BTreeMap::new(),
            indexed_symlinks: std::collections::BTreeSet::new(),
            member_paths: std::sync::Arc::new(std::collections::BTreeMap::new()),
            recall_index: std::sync::Arc::new(std::collections::BTreeMap::new()),
        };

        let sim = build_simulated_enriched_index_with_options(
            &snap,
            &EnrichmentCache::default(),
            "heuristic",
            "v1",
            false,
            EnrichmentOptions::default(),
        );
        assert!((sim.index.weights().title - 1.5).abs() < 1e-12);
        let live_hits = snap.search.query("memory kernel", false, None, None, 5);
        let sim_hits = sim.index.query("memory kernel", false, None, None, 5);
        assert_eq!(live_hits.len(), 1);
        assert_eq!(sim_hits.len(), 1);
        assert_eq!(sim_hits[0].locator, loc);
        assert!((sim_hits[0].score - live_hits[0].score).abs() < 1e-12);
    }

    #[test]
    fn heuristic_enrich_excludes_fenced_code_inline_code_and_wikilink_syntax() {
        let body = concat!(
            "# Архитектура шлюза\n\n",
            "Шлюз изоляции проверяет маршрутизацию и квоты памяти через `inline_secret_ident` и [[hidden-target-slug::other-repo#^blk-7]].\n\n",
            "```rust\n",
            "fn fenced_leak_alpha() { let fenced_leak_alpha = fenced_leak_alpha + fenced_leak_alpha; }\n",
            "fn fenced_leak_beta() { let fenced_leak_beta = fenced_leak_beta + fenced_leak_beta; }\n",
            "```\n\n",
            "```json\n",
            "{\"json_code_tok\": \"json_code_tok\", \"json_code_tok2\": \"json_code_tok\"}\n",
            "```\n\n",
            "~~~bash\n",
            "## fenced_heading_leak\n",
            "tilde_code_tok tilde_code_tok tilde_code_tok tilde_code_tok\n",
            "~~~\n",
            "## Контроль маршрутизации\n",
            "Маршрутизация шлюза защищает границы репозиториев ^blk-99\n"
        );
        let (kw, qs) =
            heuristic_enrich("Архитектура шлюза", Some("Изоляция и маршрутизация"), body);
        for leaked in [
            "inline",
            "secret",
            "ident",
            "hidden",
            "target",
            "slug",
            "fenced",
            "leak",
            "alpha",
            "beta",
            "json_code_tok",
            "tilde",
            "blk",
        ] {
            assert!(
                !kw.iter().any(|k| k.contains(leaked)),
                "code/wikilink/block-id token '{leaked}' leaked into keywords: {kw:?}"
            );
        }
        assert!(
            !qs.iter().any(|q| q.contains("fenced_heading_leak")),
            "fenced code block H2 comment leaked into search_questions: {qs:?}"
        );
        assert!(
            qs.iter().any(|q| q.contains("Контроль маршрутизации")),
            "real prose H2 heading must still produce a search question: {qs:?}"
        );
        assert!(
            kw.iter()
                .any(|k| k == "архитектура" || k == "маршрутизация"),
            "expected Russian prose keywords, got {kw:?}"
        );
        // Large English code blocks must NOT flip Russian prose language detection to English.
        assert_eq!(
            detect_note_language("Архитектура шлюза", Some("Изоляция"), body),
            NoteLanguage::Russian
        );
        assert!(
            qs.iter()
                .all(|q| !q.starts_with("What is ") && !q.starts_with("How does ")),
            "expected Russian questions despite English code blocks, got {qs:?}"
        );
    }
}
