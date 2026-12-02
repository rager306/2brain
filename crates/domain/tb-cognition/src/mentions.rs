//! Pure-domain offline hypothesis-only unlinked-mention detector (`ADR-0011` Spike 2, `0` I/O, Miri-clean).
//!
//! Mandatory invariants (`ADR-0011` + Rule #18 + Rule #43):
//! - **Rule #18 (`RepoMask`-before-longest-match):** Notes outside `config.repo_filter` and
//!   excluded path prefixes are filtered out BEFORE phrase extraction, trie insertion, DF
//!   accounting, or graph distance BFS. Out-of-scope repos can never shadow an in-scope phrase
//!   or alter DF/BFS distances.
//! - **Bounded resources:** Compile-time caps on trie nodes (`MAX_TRIE_NODES = 65_536`), phrase
//!   length (`2..=6` tokens, `>= 2` non-stopword tokens), phrases per target (`16`), and unique
//!   matched targets per source note (`MAX_MATCHES_PER_NOTE = 32`); `0` I/O; Miri-clean.
//! - **Anti-hub-collapse (`C4`):** High-DF phrases (`phrase_df > config.max_df`, default `10`)
//!   and nearby pairs (`graph_distance < config.min_graph_distance`, default `3`, excluding both
//!   direct `d=1` links and shared-MOC `d=2` pairs) are excluded.
//! - **Hypothesis-only (`U7`/`R11`) + Negative Memory (`R12`):** Every match carries
//!   `GapFinding { cause_kind: "structural_opportunity", cause_label: "unlinked_mention", validity: "hypothesis", ... }`
//!   and shares `question_id` + `gap_evidence_fingerprint` with `detect_structural_gaps_with_evidence`
//!   so `tb_record_decision` suppresses and reopens both detectors uniformly.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};

use serde::{Deserialize, Serialize};
use tb_contracts::Locator;
use tb_graph::TypedLinkGraph;
use tb_syntax::{extract_prose_spans, tokenize};

use crate::{GapFinding, gap_evidence_fingerprint, question_id};

pub const MENTIONS_SCHEMA_VERSION: &str = "2brain.unlinked-mentions/v1";
pub const MIN_PHRASE_TOKENS: usize = 2;
pub const MAX_PHRASE_TOKENS: usize = 6;
pub const MIN_NON_STOPWORD_TOKENS: usize = 2;
pub const DEFAULT_MAX_DF: usize = 10;
pub const DEFAULT_MIN_GRAPH_DISTANCE: usize = 3;
pub const MAX_TRIE_NODES: usize = 65_536;
pub const MAX_MATCHES_PER_NOTE: usize = 32;
pub const MAX_PHRASES_PER_TARGET: usize = 16;
/// Default segment-boundary path prefixes excluded from unlinked-mention scanning.
pub const DEFAULT_MENTION_EXCLUDE_PREFIXES: &[&str] = &["templates/", "ops/sessions/"];

/// Normalize a path prefix for segment-boundary exclusion checks (Rule #39).
///
/// Trims whitespace, converts `\` to `/`, strips leading `./` and `/`, and trims trailing `/`.
/// Returns `None` for empty, whitespace-only, `.` or slash-only inputs so callers fail closed.
#[must_use]
pub fn normalize_mention_exclude_prefix(raw: &str) -> Option<String> {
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
#[must_use]
pub fn is_excluded_mention_path(path: &str, exclude_prefixes: &[String]) -> bool {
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
        let Some(p) = normalize_mention_exclude_prefix(raw_prefix) else {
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

/// Borrowed view of one workspace note fed into [`detect_unlinked_mentions`].
#[derive(Clone, Copy, Debug)]
pub struct MentionNote<'a> {
    pub locator: &'a Locator,
    pub title: Option<&'a str>,
    pub aliases: &'a [String],
    pub body: &'a str,
    pub content_digest: &'a str,
}

/// Configuration for [`detect_unlinked_mentions`] with fail-closed validation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UnlinkedMentionConfig {
    pub repo_filter: Option<String>,
    pub max_df: usize,
    pub min_graph_distance: usize,
    pub limit: usize,
    pub exclude_prefixes: Vec<String>,
}

impl Default for UnlinkedMentionConfig {
    fn default() -> Self {
        Self {
            repo_filter: None,
            max_df: DEFAULT_MAX_DF,
            min_graph_distance: DEFAULT_MIN_GRAPH_DISTANCE,
            limit: 20,
            exclude_prefixes: DEFAULT_MENTION_EXCLUDE_PREFIXES
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        }
    }
}

impl UnlinkedMentionConfig {
    /// Fail-closed validation of mention detector knobs and exclude prefixes.
    pub fn validate(&self) -> Result<(), String> {
        if self.max_df == 0 {
            return Err("invalid mention config: 'max_df' must be >= 1".to_owned());
        }
        if self.min_graph_distance == 0 {
            return Err("invalid mention config: 'min_graph_distance' must be >= 1".to_owned());
        }
        for raw in &self.exclude_prefixes {
            if normalize_mention_exclude_prefix(raw).is_none() {
                return Err(format!(
                    "invalid exclude_prefix '{raw}': must contain at least one path segment"
                ));
            }
        }
        Ok(())
    }
}

/// One hypothesis-only unlinked mention (`from` mentions `to`'s title/stem/alias in prose).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UnlinkedMention {
    pub question_id: String,
    pub from: Locator,
    pub to: Locator,
    pub matched_phrase: String,
    pub phrase_df: usize,
    pub occurrence_count: usize,
    pub graph_distance: Option<usize>,
    pub score: f64,
    pub evidence_fingerprint: String,
    #[serde(default)]
    pub reopened: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_decision: Option<String>,
    pub finding: GapFinding,
}

/// Full offline unlinked-mention detection report (`2brain.unlinked-mentions/v1`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UnlinkedMentionReport {
    pub schema_version: String,
    pub notes_scanned: usize,
    pub notes_excluded: usize,
    pub dictionary_phrases: usize,
    pub ambiguous_phrases_skipped: usize,
    pub trie_nodes: usize,
    pub trie_truncated: bool,
    pub filtered_by_max_df: usize,
    pub filtered_by_graph_distance: usize,
    pub suppressed_by_negative_memory: usize,
    pub reopened_questions: usize,
    pub mentions: Vec<UnlinkedMention>,
}

#[derive(Default)]
struct TrieNode {
    children: BTreeMap<String, usize>,
    /// Terminal `(phrase_id, target_note_idx)`.
    terminal: Option<(usize, usize)>,
}

struct TokenTrie {
    nodes: Vec<TrieNode>,
}

impl TokenTrie {
    fn new() -> Self {
        Self {
            nodes: vec![TrieNode::default()],
        }
    }

    /// Insert `tokens -> (phrase_id, target_idx)` if doing so fits within `max_nodes`.
    /// Returns `false` (leaving the trie unmodified) when inserting would exceed `max_nodes`.
    fn try_insert(
        &mut self,
        tokens: &[String],
        phrase_id: usize,
        target_idx: usize,
        max_nodes: usize,
    ) -> bool {
        let mut cur = 0usize;
        let mut matched_prefix = 0usize;
        for tok in tokens {
            if let Some(&next) = self.nodes[cur].children.get(tok) {
                cur = next;
                matched_prefix += 1;
            } else {
                break;
            }
        }
        let needed = tokens.len() - matched_prefix;
        if self.nodes.len().saturating_add(needed) > max_nodes {
            return false;
        }
        for tok in &tokens[matched_prefix..] {
            let next_id = self.nodes.len();
            self.nodes.push(TrieNode::default());
            self.nodes[cur].children.insert(tok.clone(), next_id);
            cur = next_id;
        }
        self.nodes[cur].terminal = Some((phrase_id, target_idx));
        true
    }

    /// Greedy longest-match from `tokens[start..]` up to `MAX_PHRASE_TOKENS`.
    /// Returns `Some((end_exclusive, phrase_id, target_idx))`.
    fn longest_match(
        &self,
        tokens: &[tb_syntax::TokenSpan],
        start: usize,
    ) -> Option<(usize, usize, usize)> {
        let max_end = start.saturating_add(MAX_PHRASE_TOKENS).min(tokens.len());
        let mut cur = 0usize;
        let mut best: Option<(usize, usize, usize)> = None;
        for (idx, span) in tokens[start..max_end].iter().enumerate() {
            let Some(&next) = self.nodes[cur].children.get(&span.term) else {
                break;
            };
            cur = next;
            if let Some((phrase_id, target_idx)) = self.nodes[cur].terminal {
                best = Some((start + idx + 1, phrase_id, target_idx));
            }
        }
        best
    }
}

/// Detect offline, hypothesis-only unlinked prose mentions across workspace notes.
///
/// Enforces Rule #18 `RepoMask`-before-longest-match, syntax-masked prose scanning via
/// `tb_syntax::extract_prose_spans`, `C4` anti-hub-collapse (`max_df`, `min_graph_distance`),
/// hard DoS caps, and `R12` negative-memory suppression + reopening.
pub fn detect_unlinked_mentions<'a>(
    graph: &TypedLinkGraph,
    notes: impl IntoIterator<Item = MentionNote<'a>>,
    config: &UnlinkedMentionConfig,
    caller_suppressed_ids: &HashSet<String>,
    prior_decisions: &BTreeMap<String, (String, Option<String>)>,
) -> Result<UnlinkedMentionReport, String> {
    detect_unlinked_mentions_with_caps(
        graph,
        notes,
        config,
        caller_suppressed_ids,
        prior_decisions,
        MAX_TRIE_NODES,
        MAX_MATCHES_PER_NOTE,
    )
}

fn detect_unlinked_mentions_with_caps<'a>(
    graph: &TypedLinkGraph,
    notes: impl IntoIterator<Item = MentionNote<'a>>,
    config: &UnlinkedMentionConfig,
    caller_suppressed_ids: &HashSet<String>,
    prior_decisions: &BTreeMap<String, (String, Option<String>)>,
    max_trie_nodes: usize,
    max_matches_per_note: usize,
) -> Result<UnlinkedMentionReport, String> {
    config.validate()?;
    let norm_excludes: Vec<String> = config
        .exclude_prefixes
        .iter()
        .filter_map(|p| normalize_mention_exclude_prefix(p))
        .collect();

    // 1. Rule #18 (`RepoMask`-before-longest-match): filter strictly to `repo_filter` FIRST,
    //    then apply segment-boundary exclusions, and sort canonically by `Locator`.
    let mut scoped_notes: Vec<MentionNote<'a>> = Vec::new();
    let mut notes_excluded = 0usize;
    for note in notes {
        if config
            .repo_filter
            .as_deref()
            .is_some_and(|allowed| note.locator.repo != allowed)
        {
            continue;
        }
        if is_excluded_mention_path(&note.locator.path, &norm_excludes) {
            notes_excluded += 1;
            continue;
        }
        scoped_notes.push(note);
    }
    scoped_notes.sort_by(|a, b| a.locator.cmp(b.locator));
    let notes_scanned = scoped_notes.len();

    if notes_scanned < 2 {
        return Ok(UnlinkedMentionReport {
            schema_version: MENTIONS_SCHEMA_VERSION.to_owned(),
            notes_scanned,
            notes_excluded,
            dictionary_phrases: 0,
            ambiguous_phrases_skipped: 0,
            trie_nodes: 1,
            trie_truncated: false,
            filtered_by_max_df: 0,
            filtered_by_graph_distance: 0,
            suppressed_by_negative_memory: 0,
            reopened_questions: 0,
            mentions: Vec::new(),
        });
    }

    // 2. Extract candidate phrases per scoped target note (title, file stem, aliases).
    //    Drop any phrase mapping to >1 target (homonym ambiguity).
    let mut phrase_owners: BTreeMap<Vec<String>, Option<usize>> = BTreeMap::new();
    for (target_idx, note) in scoped_notes.iter().enumerate() {
        let target_phrases = extract_target_phrases(note);
        for phrase in target_phrases {
            match phrase_owners.get_mut(&phrase) {
                None => {
                    phrase_owners.insert(phrase, Some(target_idx));
                }
                Some(owner) => {
                    if *owner != Some(target_idx) {
                        *owner = None;
                    }
                }
            }
        }
    }

    let mut ambiguous_phrases_skipped = 0usize;
    let mut unambiguous: Vec<(Vec<String>, usize)> = Vec::new();
    for (tokens, owner) in phrase_owners {
        match owner {
            Some(target_idx) => unambiguous.push((tokens, target_idx)),
            None => ambiguous_phrases_skipped += 1,
        }
    }

    // 3. Build deterministic pure-Rust `TokenTrie` capped at `max_trie_nodes`.
    let mut trie = TokenTrie::new();
    let mut phrase_texts: Vec<String> = Vec::new();
    let mut phrase_lens: Vec<usize> = Vec::new();
    let mut trie_truncated = false;
    for (tokens, target_idx) in unambiguous {
        let phrase_id = phrase_texts.len();
        if !trie.try_insert(&tokens, phrase_id, target_idx, max_trie_nodes) {
            trie_truncated = true;
            break;
        }
        phrase_lens.push(tokens.len());
        phrase_texts.push(tokens.join(" "));
    }
    let dictionary_phrases = phrase_texts.len();
    let trie_nodes = trie.nodes.len();

    if dictionary_phrases == 0 || config.limit == 0 {
        return Ok(UnlinkedMentionReport {
            schema_version: MENTIONS_SCHEMA_VERSION.to_owned(),
            notes_scanned,
            notes_excluded,
            dictionary_phrases,
            ambiguous_phrases_skipped,
            trie_nodes,
            trie_truncated,
            filtered_by_max_df: 0,
            filtered_by_graph_distance: 0,
            suppressed_by_negative_memory: 0,
            reopened_questions: 0,
            mentions: Vec::new(),
        });
    }

    // 4. Syntax-masked greedy longest-match scan over each scoped note's prose spans.
    //    Track per-phrase DF across distinct non-self source notes and cap unique matched targets
    //    per source note at `max_matches_per_note`.
    let mut phrase_df: Vec<usize> = vec![0; dictionary_phrases];
    // `(src_idx, target_idx, phrase_id) -> occurrence_count`
    let mut raw_hits: BTreeMap<(usize, usize, usize), usize> = BTreeMap::new();

    for (src_idx, note) in scoped_notes.iter().enumerate() {
        let mut matched_targets: BTreeSet<usize> = BTreeSet::new();
        let mut phrases_in_note: BTreeSet<usize> = BTreeSet::new();

        for (span_start, span_end) in extract_prose_spans(note.body) {
            let Some(slice) = note.body.get(span_start..span_end) else {
                continue;
            };
            let toks = tokenize(slice);
            let mut i = 0usize;
            while i < toks.len() {
                if let Some((best_end, phrase_id, target_idx)) = trie.longest_match(&toks, i) {
                    // Always advance past the longest match (even self-mentions so sub-phrases of
                    // a note's own title cannot false-trigger).
                    i = best_end;
                    if target_idx == src_idx {
                        continue;
                    }
                    phrases_in_note.insert(phrase_id);
                    if !matched_targets.contains(&target_idx) {
                        if matched_targets.len() >= max_matches_per_note {
                            continue;
                        }
                        matched_targets.insert(target_idx);
                    }
                    *raw_hits
                        .entry((src_idx, target_idx, phrase_id))
                        .or_insert(0) += 1;
                } else {
                    i += 1;
                }
            }
        }

        for pid in phrases_in_note {
            phrase_df[pid] += 1;
        }
    }

    // 5. C4 Anti-Hub-Collapse (`phrase_df <= config.max_df`) + aggregate per unordered `question_id`.
    let mut filtered_by_max_df = 0usize;
    let mut by_question: BTreeMap<String, CandidateMention> = BTreeMap::new();

    for ((src_idx, target_idx, phrase_id), occ) in raw_hits {
        let df = phrase_df[phrase_id];
        if df > config.max_df {
            filtered_by_max_df += 1;
            continue;
        }
        let from_loc = scoped_notes[src_idx].locator;
        let to_loc = scoped_notes[target_idx].locator;
        let qid = question_id(from_loc, to_loc);
        let idf = ((notes_scanned as f64 + 1.0) / (df as f64 + 1.0)).ln() + 1.0;
        let token_len = phrase_lens[phrase_id] as f64;
        let score = idf * (1.0 + (occ as f64).ln()) * (1.0 + 0.15 * token_len);
        let cand = CandidateMention {
            question_id: qid.clone(),
            src_idx,
            target_idx,
            phrase_id,
            phrase_df: df,
            occurrence_count: occ,
            score,
        };

        let replace = match by_question.get(&qid) {
            None => true,
            Some(prev) => compare_candidate(&cand, prev, &scoped_notes, &phrase_texts).is_lt(),
        };
        if replace {
            by_question.insert(qid, cand);
        }
    }

    let mut candidates: Vec<CandidateMention> = by_question.into_values().collect();
    candidates.sort_by(|a, b| compare_candidate(a, b, &scoped_notes, &phrase_texts));

    // 6. Scoped Graph Distance (`d >= min_graph_distance` or disconnected `None`) + R12 Negative Memory.
    let mut filtered_by_graph_distance = 0usize;
    let mut suppressed_by_negative_memory = 0usize;
    let mut reopened_questions = 0usize;
    let mut mentions = Vec::new();
    let bfs_max_hops = config.min_graph_distance.max(6);

    for cand in candidates {
        if mentions.len() >= config.limit {
            break;
        }
        let from_note = &scoped_notes[cand.src_idx];
        let to_note = &scoped_notes[cand.target_idx];

        let dist = shortest_undirected_distance_scoped(
            graph,
            from_note.locator,
            to_note.locator,
            bfs_max_hops,
            config.repo_filter.as_deref(),
        );
        if dist.is_some_and(|d| d < config.min_graph_distance) {
            filtered_by_graph_distance += 1;
            continue;
        }

        let fp = gap_evidence_fingerprint(
            from_note.locator,
            from_note.content_digest,
            to_note.locator,
            to_note.content_digest,
        );

        if caller_suppressed_ids.contains(&cand.question_id) {
            suppressed_by_negative_memory += 1;
            continue;
        }

        let mut reopened = false;
        let mut prior_decision = None;
        if let Some((dec, recorded_fp)) = prior_decisions.get(&cand.question_id) {
            let is_suppressive = crate::is_suppressive_decision(dec);
            let norm_recorded = recorded_fp
                .as_deref()
                .map(|s| s.trim().to_ascii_lowercase());
            match norm_recorded.as_deref() {
                None if is_suppressive => {
                    suppressed_by_negative_memory += 1;
                    continue;
                }
                Some(prev_fp) if prev_fp == fp && is_suppressive => {
                    suppressed_by_negative_memory += 1;
                    continue;
                }
                Some(prev_fp) if prev_fp != fp => {
                    reopened = true;
                    prior_decision = Some(dec.clone());
                }
                _ => {
                    prior_decision = Some(dec.clone());
                }
            }
        }

        if reopened {
            reopened_questions += 1;
        }

        mentions.push(UnlinkedMention {
            question_id: cand.question_id,
            from: from_note.locator.clone(),
            to: to_note.locator.clone(),
            matched_phrase: phrase_texts[cand.phrase_id].clone(),
            phrase_df: cand.phrase_df,
            occurrence_count: cand.occurrence_count,
            graph_distance: dist,
            score: cand.score,
            evidence_fingerprint: fp,
            reopened,
            prior_decision,
            finding: GapFinding {
                cause_kind: "structural_opportunity".to_owned(),
                cause_label: "unlinked_mention".to_owned(),
                validity: "hypothesis".to_owned(),
                not_checked: vec![
                    "task_relevance".to_owned(),
                    "answerability".to_owned(),
                    "source_dependence".to_owned(),
                    "homonym_disambiguation".to_owned(),
                ],
                next_step: "review_or_record_decision".to_owned(),
            },
        });
    }

    Ok(UnlinkedMentionReport {
        schema_version: MENTIONS_SCHEMA_VERSION.to_owned(),
        notes_scanned,
        notes_excluded,
        dictionary_phrases,
        ambiguous_phrases_skipped,
        trie_nodes,
        trie_truncated,
        filtered_by_max_df,
        filtered_by_graph_distance,
        suppressed_by_negative_memory,
        reopened_questions,
        mentions,
    })
}

struct CandidateMention {
    question_id: String,
    src_idx: usize,
    target_idx: usize,
    phrase_id: usize,
    phrase_df: usize,
    occurrence_count: usize,
    score: f64,
}

fn compare_candidate(
    a: &CandidateMention,
    b: &CandidateMention,
    scoped_notes: &[MentionNote<'_>],
    phrase_texts: &[String],
) -> std::cmp::Ordering {
    b.score
        .total_cmp(&a.score)
        .then_with(|| {
            scoped_notes[a.src_idx]
                .locator
                .cmp(scoped_notes[b.src_idx].locator)
        })
        .then_with(|| {
            scoped_notes[a.target_idx]
                .locator
                .cmp(scoped_notes[b.target_idx].locator)
        })
        .then_with(|| phrase_texts[a.phrase_id].cmp(&phrase_texts[b.phrase_id]))
}

fn extract_target_phrases(note: &MentionNote<'_>) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = Vec::new();
    let mut seen: BTreeSet<Vec<String>> = BTreeSet::new();

    let mut try_push = |raw: &str| {
        if out.len() >= MAX_PHRASES_PER_TARGET {
            return;
        }
        let Some(tokens) = normalize_candidate_phrase(raw) else {
            return;
        };
        if seen.insert(tokens.clone()) {
            out.push(tokens);
        }
    };

    if let Some(title) = note.title {
        try_push(title);
    }
    let stem = file_stem_from_path(&note.locator.path);
    if !stem.is_empty() {
        try_push(stem);
    }
    for alias in note.aliases {
        try_push(alias);
    }
    out
}

fn file_stem_from_path(path: &str) -> &str {
    let file_name = path.rsplit('/').next().unwrap_or(path);
    file_name
        .strip_suffix(".md")
        .or_else(|| file_name.strip_suffix(".MD"))
        .unwrap_or(file_name)
}

fn normalize_candidate_phrase(raw: &str) -> Option<Vec<String>> {
    let tokens: Vec<String> = tokenize(raw).into_iter().map(|t| t.term).collect();
    if tokens.len() < MIN_PHRASE_TOKENS || tokens.len() > MAX_PHRASE_TOKENS {
        return None;
    }
    let meaningful = tokens
        .iter()
        .filter(|t| {
            t.chars().count() >= 2
                && !t.chars().all(|c| c.is_ascii_digit())
                && !is_mention_stopword(t)
        })
        .count();
    if meaningful < MIN_NON_STOPWORD_TOKENS {
        return None;
    }
    Some(tokens)
}

fn is_mention_stopword(term: &str) -> bool {
    matches!(
        term,
        // English stopwords & generic note boilerplate
        "the"
            | "and"
            | "for"
            | "with"
            | "from"
            | "that"
            | "this"
            | "into"
            | "onto"
            | "about"
            | "over"
            | "under"
            | "after"
            | "before"
            | "between"
            | "through"
            | "during"
            | "without"
            | "within"
            | "using"
            | "used"
            | "have"
            | "has"
            | "had"
            | "will"
            | "would"
            | "could"
            | "should"
            | "been"
            | "being"
            | "are"
            | "was"
            | "were"
            | "not"
            | "but"
            | "all"
            | "any"
            | "can"
            | "our"
            | "your"
            | "their"
            | "its"
            | "also"
            | "only"
            | "more"
            | "most"
            | "such"
            | "than"
            | "then"
            | "when"
            | "where"
            | "which"
            | "while"
            | "what"
            | "who"
            | "how"
            | "why"
            | "of"
            | "to"
            | "in"
            | "on"
            | "at"
            | "by"
            | "as"
            | "is"
            | "be"
            | "or"
            | "an"
            | "if"
            | "it"
            | "we"
            | "no"
            | "so"
            | "up"
            | "do"
            | "note"
            | "notes"
            | "readme"
            | "summary"
            | "overview"
            | "section"
            | "chapter"
            | "part"
            | "page"
            | "file"
            | "doc"
            | "docs"
            | "draft"
            | "todo"
            | "http"
            | "https"
            | "www"
            // Russian stopwords & generic note boilerplate
            | "для"
            | "при"
            | "под"
            | "над"
            | "без"
            | "про"
            | "через"
            | "между"
            | "после"
            | "перед"
            | "или"
            | "как"
            | "что"
            | "это"
            | "этот"
            | "эта"
            | "эти"
            | "этого"
            | "этой"
            | "этих"
            | "того"
            | "той"
            | "тех"
            | "все"
            | "всех"
            | "всё"
            | "его"
            | "её"
            | "их"
            | "она"
            | "они"
            | "оно"
            | "мы"
            | "вы"
            | "нас"
            | "вас"
            | "нам"
            | "вам"
            | "быть"
            | "был"
            | "была"
            | "были"
            | "будет"
            | "есть"
            | "нет"
            | "не"
            | "ни"
            | "но"
            | "да"
            | "же"
            | "ли"
            | "бы"
            | "уже"
            | "еще"
            | "ещё"
            | "так"
            | "также"
            | "тоже"
            | "только"
            | "очень"
            | "более"
            | "менее"
            | "где"
            | "когда"
            | "если"
            | "чтобы"
            | "потому"
            | "поэтому"
            | "который"
            | "которая"
            | "которое"
            | "которые"
            | "которого"
            | "которой"
            | "которых"
            | "свой"
            | "своя"
            | "свои"
            | "из"
            | "от"
            | "до"
            | "по"
            | "на"
            | "за"
            | "со"
            | "во"
            | "об"
            | "обо"
            | "ко"
            | "заметка"
            | "заметки"
            | "обзор"
            | "раздел"
    )
}

/// Scoped undirected BFS shortest distance strictly skipping any node outside `repo_filter`
/// (Rule #18 isolation: out-of-scope repos can never shorten path distances).
#[must_use]
pub fn shortest_undirected_distance_scoped(
    graph: &TypedLinkGraph,
    from: &Locator,
    to: &Locator,
    max_hops: usize,
    repo_filter: Option<&str>,
) -> Option<usize> {
    if repo_filter.is_some_and(|allowed| from.repo != allowed || to.repo != allowed) {
        return None;
    }
    if from == to {
        return Some(0);
    }
    if max_hops == 0 {
        return None;
    }
    let start = graph.node_id(from)?;
    let goal = graph.node_id(to)?;
    let mut visited = vec![false; graph.node_count()];
    let mut queue = VecDeque::new();
    visited[start.0 as usize] = true;
    queue.push_back((start, 0usize));

    while let Some((u, d)) = queue.pop_front() {
        if d >= max_hops {
            continue;
        }
        for &v in graph.undirected_neighbors(u) {
            if let Some(allowed) = repo_filter
                && !graph.locator(v).is_some_and(|loc| loc.repo == allowed)
            {
                continue;
            }
            if v == goal {
                return Some(d + 1);
            }
            let vi = v.0 as usize;
            if !visited[vi] {
                visited[vi] = true;
                queue.push_back((v, d + 1));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tb_syntax::EdgeKind;

    fn loc(repo: &str, path: &str) -> Locator {
        Locator::new(repo, path).unwrap()
    }

    fn note<'a>(
        locator: &'a Locator,
        title: Option<&'a str>,
        aliases: &'a [String],
        body: &'a str,
        content_digest: &'a str,
    ) -> MentionNote<'a> {
        MentionNote {
            locator,
            title,
            aliases,
            body,
            content_digest,
        }
    }

    #[test]
    fn t6_syntax_masked_en_ru_greedy_longest_match_and_caps() {
        let l_target_short = loc("v", "a/alpha-core.md");
        let l_target_long = loc("v", "a/alpha-core-engine.md");
        let l_ru = loc("v", "a/ru-guide.md");
        let l_dup1 = loc("v", "a/dup-1.md");
        let l_dup2 = loc("v", "a/dup-2.md");
        let l_src = loc("v", "b/source-note.md");

        let ru_aliases = vec!["векторный индекс".to_owned()];
        let empty_aliases: Vec<String> = Vec::new();
        let dup_aliases = vec!["shared concept".to_owned()];

        let src_body = "\
# Source Note

Prose mentions alpha core engine once and векторный индекс twice: векторный индекс.
Self mention: source note should not match itself.
Ambiguous mention: shared concept must be skipped.

```rust
// Fenced code block must be masked:
let x = \"alpha core\";
```

Inline `alpha core` and [[alpha-core]] must also be ignored.
Trailing block id must be masked too. ^alpha-core
";

        let notes = [
            note(
                &l_target_short,
                Some("Alpha Core"),
                &empty_aliases,
                "# Alpha Core\n\nBody.\n",
                "d1",
            ),
            note(
                &l_target_long,
                Some("Alpha Core Engine"),
                &empty_aliases,
                "# Alpha Core Engine\n\nBody.\n",
                "d2",
            ),
            note(
                &l_ru,
                Some("Руководство"),
                &ru_aliases,
                "# Руководство\n\nТекст.\n",
                "d3",
            ),
            note(&l_dup1, Some("Dup One"), &dup_aliases, "Body.\n", "d4"),
            note(&l_dup2, Some("Dup Two"), &dup_aliases, "Body.\n", "d5"),
            note(&l_src, Some("Source Note"), &empty_aliases, src_body, "d6"),
        ];

        let graph = TypedLinkGraph::build(
            vec![
                l_target_short.clone(),
                l_target_long.clone(),
                l_ru.clone(),
                l_dup1.clone(),
                l_dup2.clone(),
                l_src.clone(),
            ],
            &[],
        );

        let report = detect_unlinked_mentions(
            &graph,
            notes.iter().copied(),
            &UnlinkedMentionConfig::default(),
            &HashSet::new(),
            &BTreeMap::new(),
        )
        .expect("detect mentions");

        assert_eq!(report.schema_version, MENTIONS_SCHEMA_VERSION);
        assert_eq!(report.ambiguous_phrases_skipped, 1);
        assert!(!report.trie_truncated);
        // Must match `alpha core engine` (greedy longest match, NOT shorter `alpha core`)
        // and Russian alias `векторный индекс` with occurrence_count == 2.
        assert_eq!(report.mentions.len(), 2, "mentions: {:?}", report.mentions);
        let m_en = report
            .mentions
            .iter()
            .find(|m| m.to == l_target_long)
            .expect("longest EN match");
        assert_eq!(m_en.from, l_src);
        assert_eq!(m_en.matched_phrase, "alpha core engine");
        assert_eq!(m_en.occurrence_count, 1);
        assert_eq!(m_en.finding.cause_kind, "structural_opportunity");
        assert_eq!(m_en.finding.cause_label, "unlinked_mention");
        assert_eq!(m_en.finding.validity, "hypothesis");

        let m_ru = report
            .mentions
            .iter()
            .find(|m| m.to == l_ru)
            .expect("RU alias match");
        assert_eq!(m_ru.matched_phrase, "векторный индекс");
        assert_eq!(m_ru.occurrence_count, 2);

        // Verify `alpha core` did NOT fire via fenced code, inline code, wikilink, or sub-phrase.
        assert!(!report.mentions.iter().any(|m| m.to == l_target_short));
        // Verify self-mention did NOT fire.
        assert!(!report.mentions.iter().any(|m| m.to == l_src));

        // Verify MAX_TRIE_NODES truncation cap and MAX_MATCHES_PER_NOTE cap deterministically.
        let capped_trie = detect_unlinked_mentions_with_caps(
            &graph,
            notes.iter().copied(),
            &UnlinkedMentionConfig::default(),
            &HashSet::new(),
            &BTreeMap::new(),
            5, // tiny trie cap -> triggers trie_truncated
            MAX_MATCHES_PER_NOTE,
        )
        .expect("capped trie");
        assert!(capped_trie.trie_truncated);
        assert!(capped_trie.trie_nodes <= 5);

        let capped_matches = detect_unlinked_mentions_with_caps(
            &graph,
            notes.iter().copied(),
            &UnlinkedMentionConfig::default(),
            &HashSet::new(),
            &BTreeMap::new(),
            MAX_TRIE_NODES,
            1, // at most 1 unique target per source note
        )
        .expect("capped per-note matches");
        assert_eq!(capped_matches.mentions.len(), 1);
    }

    #[test]
    fn t7_anti_hub_collapse_and_rule18_repo_mask_before_longest_match() {
        let l_pub_src = loc("pub", "notes/src.md");
        let l_pub_short = loc("pub", "notes/quantum-mesh.md");
        let l_pub_d1 = loc("pub", "notes/direct-peer.md");
        let l_pub_moc = loc("pub", "notes/hub-moc.md");
        let l_pub_d2 = loc("pub", "notes/moc-sibling.md");
        let l_pub_mid1 = loc("pub", "notes/hop-one.md");
        let l_pub_mid2 = loc("pub", "notes/hop-two.md");
        let l_pub_d3 = loc("pub", "notes/far-bridge.md");
        let l_pub_hub = loc("pub", "notes/common-pattern.md");
        let l_pub_extra1 = loc("pub", "notes/extra-1.md");
        let l_pub_extra2 = loc("pub", "notes/extra-2.md");
        let l_tmpl = loc("pub", "templates/daily.md");
        let l_sess = loc("pub", "ops/sessions/2026-12-01.md");
        // Out-of-scope revoked repo has a LONGER phrase that extends `quantum mesh`
        // AND bridges `src` <-> `far-bridge` in 2 hops!
        let l_secret_long = loc("secret", "hidden/quantum-mesh-override.md");

        let empty: Vec<String> = Vec::new();
        let src_body = "\
Prose mentions quantum mesh override, direct peer, moc sibling, far bridge, and common pattern.
";

        let notes = [
            note(&l_pub_src, Some("Source Note"), &empty, src_body, "s0"),
            note(
                &l_pub_short,
                Some("Quantum Mesh"),
                &empty,
                "Target.\n",
                "s1",
            ),
            note(&l_pub_d1, Some("Direct Peer"), &empty, "Direct.\n", "s2"),
            note(&l_pub_moc, Some("Hub Moc"), &empty, "MOC.\n", "s3"),
            note(&l_pub_d2, Some("Moc Sibling"), &empty, "Sibling.\n", "s4"),
            note(&l_pub_mid1, Some("Hop One"), &empty, "Mid1.\n", "s5"),
            note(&l_pub_mid2, Some("Hop Two"), &empty, "Mid2.\n", "s6"),
            note(&l_pub_d3, Some("Far Bridge"), &empty, "Far.\n", "s7"),
            note(&l_pub_hub, Some("Common Pattern"), &empty, "Hub.\n", "s8"),
            note(
                &l_pub_extra1,
                Some("Extra One"),
                &empty,
                "Uses common pattern.\n",
                "s9",
            ),
            note(
                &l_pub_extra2,
                Some("Extra Two"),
                &empty,
                "Also uses common pattern.\n",
                "s10",
            ),
            note(
                &l_tmpl,
                Some("Daily Template"),
                &empty,
                "Mentions quantum mesh.\n",
                "s11",
            ),
            note(
                &l_sess,
                Some("Session Log"),
                &empty,
                "Mentions quantum mesh.\n",
                "s12",
            ),
            note(
                &l_secret_long,
                Some("Quantum Mesh Override"),
                &empty,
                "Also uses common pattern.\n",
                "sec1",
            ),
        ];

        let graph = TypedLinkGraph::build(
            vec![
                l_pub_src.clone(),
                l_pub_short.clone(),
                l_pub_d1.clone(),
                l_pub_moc.clone(),
                l_pub_d2.clone(),
                l_pub_mid1.clone(),
                l_pub_mid2.clone(),
                l_pub_d3.clone(),
                l_pub_hub.clone(),
                l_pub_extra1.clone(),
                l_pub_extra2.clone(),
                l_tmpl.clone(),
                l_sess.clone(),
                l_secret_long.clone(),
            ],
            &[
                // d=1: src -> direct-peer
                (l_pub_src.clone(), l_pub_d1.clone(), EdgeKind::Navigational),
                // d=2: src -> moc -> moc-sibling
                (l_pub_src.clone(), l_pub_moc.clone(), EdgeKind::Navigational),
                (l_pub_moc.clone(), l_pub_d2.clone(), EdgeKind::Navigational),
                // d=3 in pub: src -> hop-one -> hop-two -> far-bridge
                (
                    l_pub_src.clone(),
                    l_pub_mid1.clone(),
                    EdgeKind::Navigational,
                ),
                (
                    l_pub_mid1.clone(),
                    l_pub_mid2.clone(),
                    EdgeKind::Navigational,
                ),
                (l_pub_mid2.clone(), l_pub_d3.clone(), EdgeKind::Navigational),
                // Secret repo shortcut (d=2 via secret): MUST be ignored under repo_filter="pub"!
                (
                    l_pub_src.clone(),
                    l_secret_long.clone(),
                    EdgeKind::Navigational,
                ),
                (
                    l_secret_long.clone(),
                    l_pub_d3.clone(),
                    EdgeKind::Navigational,
                ),
            ],
        );

        let cfg = UnlinkedMentionConfig {
            repo_filter: Some("pub".to_owned()),
            max_df: 2, // `common pattern` appears in 3 pub notes -> rejected by max_df!
            min_graph_distance: 3,
            limit: 20,
            exclude_prefixes: DEFAULT_MENTION_EXCLUDE_PREFIXES
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        };

        let report = detect_unlinked_mentions(
            &graph,
            notes.iter().copied(),
            &cfg,
            &HashSet::new(),
            &BTreeMap::new(),
        )
        .expect("scoped mentions");

        // templates/ + ops/sessions/ excluded; secret repo completely invisible (not even in notes_excluded).
        assert_eq!(report.notes_excluded, 2);
        assert_eq!(report.notes_scanned, 11);
        // `common pattern` has df=3 > max_df=2 -> filtered_by_max_df >= 3.
        assert_eq!(report.filtered_by_max_df, 3);
        // `direct peer` (d=1) and `moc sibling` (d=2) excluded by min_graph_distance=3.
        assert_eq!(report.filtered_by_graph_distance, 2);
        // Rule #18: secret's longer phrase `quantum mesh override` did NOT shadow `quantum mesh`!
        let m_qm = report
            .mentions
            .iter()
            .find(|m| m.to == l_pub_short)
            .expect("in-scope shorter phrase must match despite longer revoked-repo phrase");
        assert_eq!(m_qm.matched_phrase, "quantum mesh");
        assert_eq!(m_qm.phrase_df, 1);
        assert_eq!(m_qm.graph_distance, None);

        // Rule #18: secret's 2-hop shortcut did NOT hide `far bridge` at scoped distance 3!
        let m_far = report
            .mentions
            .iter()
            .find(|m| m.to == l_pub_d3)
            .expect("d=3 in-scope pair must be admitted");
        assert_eq!(m_far.graph_distance, Some(3));
        assert_eq!(report.mentions.len(), 2);
    }

    #[test]
    fn t8_r12_negative_memory_suppression_and_reopening() {
        let l_a = loc("v", "a/kernel-bridge.md");
        let l_b = loc("v", "b/observer.md");
        let empty: Vec<String> = Vec::new();
        let graph = TypedLinkGraph::build(vec![l_a.clone(), l_b.clone()], &[]);

        let notes_v1 = [
            note(
                &l_a,
                Some("Kernel Bridge"),
                &empty,
                "Bridge spec.\n",
                "rev-a-1",
            ),
            note(
                &l_b,
                Some("Observer"),
                &empty,
                "Mentions kernel bridge clearly.\n",
                "rev-b-1",
            ),
        ];

        let cfg = UnlinkedMentionConfig::default();
        let r1 = detect_unlinked_mentions(
            &graph,
            notes_v1.iter().copied(),
            &cfg,
            &HashSet::new(),
            &BTreeMap::new(),
        )
        .expect("v1");
        assert_eq!(r1.mentions.len(), 1);
        let qid = r1.mentions[0].question_id.clone();
        let fp1 = r1.mentions[0].evidence_fingerprint.clone();
        assert_eq!(qid, question_id(&l_a, &l_b));
        assert_eq!(
            fp1,
            gap_evidence_fingerprint(&l_a, "rev-a-1", &l_b, "rev-b-1")
        );
        assert!(!r1.mentions[0].reopened);

        // Dismiss with matching fingerprint -> suppressed!
        let mut prior = BTreeMap::new();
        prior.insert(qid.clone(), ("dismiss".to_owned(), Some(fp1.clone())));
        let r2 = detect_unlinked_mentions(
            &graph,
            notes_v1.iter().copied(),
            &cfg,
            &HashSet::new(),
            &prior,
        )
        .expect("suppressed");
        assert!(r2.mentions.is_empty());
        assert_eq!(r2.suppressed_by_negative_memory, 1);

        // Edit either endpoint -> fingerprint changes -> reopened with prior_decision!
        let notes_v2 = [
            note(
                &l_a,
                Some("Kernel Bridge"),
                &empty,
                "Bridge spec updated.\n",
                "rev-a-2",
            ),
            note(
                &l_b,
                Some("Observer"),
                &empty,
                "Mentions kernel bridge clearly.\n",
                "rev-b-1",
            ),
        ];
        let r3 = detect_unlinked_mentions(
            &graph,
            notes_v2.iter().copied(),
            &cfg,
            &HashSet::new(),
            &prior,
        )
        .expect("reopened");
        assert_eq!(r3.mentions.len(), 1);
        assert_eq!(r3.reopened_questions, 1);
        assert!(r3.mentions[0].reopened);
        assert_eq!(r3.mentions[0].prior_decision.as_deref(), Some("dismiss"));
        assert_ne!(r3.mentions[0].evidence_fingerprint, fp1);
    }

    #[test]
    fn config_validation_fails_closed() {
        let bad_df = UnlinkedMentionConfig {
            max_df: 0,
            ..Default::default()
        };
        assert!(bad_df.validate().is_err());

        let bad_dist = UnlinkedMentionConfig {
            min_graph_distance: 0,
            ..Default::default()
        };
        assert!(bad_dist.validate().is_err());

        let bad_prefix = UnlinkedMentionConfig {
            exclude_prefixes: vec!["///".to_owned()],
            ..Default::default()
        };
        assert!(bad_prefix.validate().is_err());
    }

    #[test]
    fn t4_keep_separate_suppresses_and_reopens_unlinked_mentions() {
        let a = loc("vault", "quantum-router.md");
        let b = loc("vault", "observer.md");
        let graph = TypedLinkGraph::build(vec![a.clone(), b.clone()], &[]);
        let cfg = UnlinkedMentionConfig::default();

        let empty: Vec<String> = Vec::new();
        let notes_v1 = [
            note(&a, Some("Quantum Router"), &empty, "Design.\n", "rev-a-1"),
            note(
                &b,
                Some("Observer"),
                &empty,
                "Observed quantum router behavior.\n",
                "rev-b-1",
            ),
        ];
        let r1 = detect_unlinked_mentions(
            &graph,
            notes_v1.iter().copied(),
            &cfg,
            &HashSet::new(),
            &BTreeMap::new(),
        )
        .expect("initial");
        assert_eq!(r1.mentions.len(), 1);
        let qid = r1.mentions[0].question_id.clone();
        let fp1 = r1.mentions[0].evidence_fingerprint.clone();

        let mut prior = BTreeMap::new();
        prior.insert(qid.clone(), ("keep_separate".to_owned(), Some(fp1.clone())));
        let r2 = detect_unlinked_mentions(
            &graph,
            notes_v1.iter().copied(),
            &cfg,
            &HashSet::new(),
            &prior,
        )
        .expect("suppressed");
        assert!(r2.mentions.is_empty());
        assert_eq!(r2.suppressed_by_negative_memory, 1);

        let notes_v2 = [
            note(
                &a,
                Some("Quantum Router"),
                &empty,
                "Updated design.\n",
                "rev-a-2",
            ),
            note(
                &b,
                Some("Observer"),
                &empty,
                "Observed quantum router behavior.\n",
                "rev-b-1",
            ),
        ];
        let r3 = detect_unlinked_mentions(
            &graph,
            notes_v2.iter().copied(),
            &cfg,
            &HashSet::new(),
            &prior,
        )
        .expect("reopened");
        assert_eq!(r3.mentions.len(), 1);
        assert_eq!(r3.reopened_questions, 1);
        assert!(r3.mentions[0].reopened);
        assert_eq!(
            r3.mentions[0].prior_decision.as_deref(),
            Some("keep_separate")
        );
        assert_ne!(r3.mentions[0].evidence_fingerprint, fp1);
    }
}
