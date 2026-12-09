//! Bounded `ReTree` (`<= 140`-word) summarization, canonical `^ev-<sha8>-p<NN>` passage
//! anchoring, and untrusted web-content sanitization (`0` I/O, Miri-clean).

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::spec::{MAX_RETREE_WORDS, ResearchError, hex_digest};

/// Execution status of one parallel Phase 3 / Phase 4 branch.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum BranchStatus {
    Completed,
    StragglerCutoff {
        completed_ops: u32,
        remaining_ops: u32,
    },
    Failed {
        reason: String,
    },
}

/// One raw external passage fetched by an adapter before sanitization and `ReTree` compression.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RawPassage {
    pub url: String,
    pub title: String,
    pub raw_text: String,
    #[serde(default)]
    pub truncated: bool,
    pub step_seq: u32,
    #[serde(default)]
    pub tokens_used: u64,
    #[serde(default)]
    pub cost_microusd: u64,
}

/// Complete outcome reported by one read-only branch track.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BranchOutcome {
    pub branch_id: String,
    pub status: BranchStatus,
    pub passages: Vec<RawPassage>,
    pub ops_executed: u32,
    pub tokens_used: u64,
    pub cost_microusd: u64,
}

/// Bounded compressed `ReTree` evidence node (`<= 140` words, $O(1)$ per-step context growth).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReTreeNode {
    pub node_id: String,
    pub branch_id: String,
    pub phase: u8,
    pub step_seq: u32,
    pub canonical_url: String,
    pub title: String,
    pub content_sha256: String,
    pub passage_anchor: String,
    pub summary: String,
    pub word_count: usize,
    pub truncated: bool,
}

fn is_html_tag_boundary(b: u8) -> bool {
    matches!(b, b'>' | b'/') || b.is_ascii_whitespace()
}

struct SanitizerInput<'a>(&'a str);

impl<'a> SanitizerInput<'a> {
    fn validate_url_envelope(&self) -> Result<&'a str, ResearchError> {
        let trimmed = self.0.trim();
        if !trimmed.starts_with("https://") {
            return Err(ResearchError::InvalidEvidence(format!(
                "evidence URL must start with https:// (got '{trimmed}')"
            )));
        }
        if trimmed.len() > 2048 {
            return Err(ResearchError::InvalidEvidence(
                "evidence URL exceeds 2048 bytes".to_owned(),
            ));
        }
        if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(ResearchError::InvalidEvidence(
                "evidence URL contains whitespace or control characters".to_owned(),
            ));
        }
        if trimmed.contains("[[") || trimmed.contains("]]") {
            return Err(ResearchError::InvalidEvidence(
                "evidence URL must not contain wikilink delimiters".to_owned(),
            ));
        }
        Ok(trimmed)
    }

    fn canonicalize_https_url(&self) -> Result<String, ResearchError> {
        let trimmed = self.validate_url_envelope()?;
        let no_frag = trimmed.split('#').next().unwrap_or(trimmed);
        let after_scheme = no_frag.strip_prefix("https://").unwrap_or("");
        let authority = after_scheme
            .split('/')
            .next()
            .unwrap_or("")
            .split('?')
            .next()
            .unwrap_or("");
        let host_part = authority.split(':').next().unwrap_or("");
        if authority.is_empty() || host_part.is_empty() {
            return Err(ResearchError::InvalidEvidence(
                "evidence URL has empty host".to_owned(),
            ));
        }
        if authority.contains('@') {
            return Err(ResearchError::InvalidEvidence(
                "evidence URL contains forbidden userinfo '@'".to_owned(),
            ));
        }
        let rest = &no_frag["https://".len() + authority.len()..];
        let norm_auth = authority.to_ascii_lowercase();
        let norm_rest = if rest.is_empty() { "/" } else { rest };
        Ok(format!("https://{norm_auth}{norm_rest}"))
    }

    fn strip_html(&self) -> String {
        let bytes = self.0.as_bytes();
        let mut out = String::with_capacity(self.0.len());
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'<'
                && let Some(next_i) = self.skip_tag_at(i)
            {
                out.push(' ');
                i = next_i;
                continue;
            }
            let Some(ch) = self.0[i..].chars().next() else {
                break;
            };
            out.push(ch);
            i += ch.len_utf8();
        }
        out
    }

    fn skip_tag_at(&self, start: usize) -> Option<usize> {
        if let Some(end) = self.skip_script_or_style(start) {
            return Some(end);
        }
        self.0[start..].find('>').map(|gt| start + gt + 1)
    }

    fn skip_script_or_style(&self, start: usize) -> Option<usize> {
        let rest = self.0.get(start..)?;
        let lower_rest = rest.to_ascii_lowercase();
        let (open_len, close_prefix) = if lower_rest.starts_with("<script") {
            (7, "</script")
        } else if lower_rest.starts_with("<style") {
            (6, "</style")
        } else {
            return None;
        };
        let boundary = lower_rest.as_bytes().get(open_len).copied();
        if !boundary.is_none_or(is_html_tag_boundary) {
            return None;
        }
        let mut search_from = open_len;
        while let Some(rel) = lower_rest[search_from..].find(close_prefix) {
            let after_name = search_from + rel + close_prefix.len();
            let tail = &lower_rest[after_name..];
            let ws_len = tail.bytes().take_while(u8::is_ascii_whitespace).count();
            if tail.as_bytes().get(ws_len) == Some(&b'>') {
                return Some(start + after_name + ws_len + 1);
            }
            search_from = after_name;
        }
        Some(self.0.len())
    }

    fn decode_entities(&self) -> String {
        let mut out = String::with_capacity(self.0.len());
        let mut rest = self.0;
        while let Some(amp) = rest.find('&') {
            out.push_str(&rest[..amp]);
            let after = &rest[amp + 1..];
            if let Some((decoded, tail)) = Self::try_decode_entity_prefix(after) {
                out.push_str(&decoded);
                rest = tail;
            } else {
                out.push('&');
                rest = after;
            }
        }
        out.push_str(rest);
        out
    }

    fn try_decode_entity_prefix(after: &'a str) -> Option<(String, &'a str)> {
        let semi = after.find(';').filter(|&p| p <= 10)?;
        let decoded = SanitizerInput(&after[..semi]).decode_single_entity()?;
        Some((decoded, &after[semi + 1..]))
    }

    fn decode_single_entity(&self) -> Option<String> {
        match self.0 {
            "amp" => Some("&".to_owned()),
            "lt" => Some("<".to_owned()),
            "gt" => Some(">".to_owned()),
            "quot" => Some("\"".to_owned()),
            "apos" | "#39" => Some("'".to_owned()),
            "nbsp" | "#160" => Some(" ".to_owned()),
            _ => self.decode_numeric_entity(),
        }
    }

    fn decode_numeric_entity(&self) -> Option<String> {
        let digits = self.0.strip_prefix('#')?;
        let code = digits
            .strip_prefix('x')
            .or_else(|| digits.strip_prefix('X'))
            .map_or_else(
                || digits.parse::<u32>().ok(),
                |hex| u32::from_str_radix(hex, 16).ok(),
            )?;
        let ch = char::from_u32(code)?;
        (!ch.is_control()).then(|| ch.to_string())
    }

    fn defang_markdown(&self) -> String {
        let mut cleaned = String::with_capacity(self.0.len());
        for ch in self.0.chars() {
            if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}' | '<' | '>') {
                cleaned.push(' ');
            } else {
                cleaned.push(ch);
            }
        }
        // Unconditionally strip `^`-prefixed tokens so scalar truncation cannot resurrect `^block-id`.
        cleaned
            .replace("[[", "(")
            .replace("]]", ")")
            .replace("```", " ")
            .replace("~~~", " ")
            .replace("---", " - ")
            .split_whitespace()
            .filter(|tok| !tok.starts_with('^'))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Validate and canonicalize an external evidence URL inside pure domain logic so offline
/// fixtures cannot bypass transport-layer URL safety checks.
pub fn validate_evidence_url(raw: &str) -> Result<String, ResearchError> {
    SanitizerInput(raw).canonicalize_https_url()
}

/// Sanitize untrusted external HTML/Markdown prose:
/// 1. Strip `<script>`/`<style>` blocks and HTML tags
/// 2. Decode HTML entities
/// 3. Re-strip tags (prevents entity-encoded `<script>` reintroduction)
/// 4. Defang `[[`/`]]`, code fences (`` ``` `` / `~~~`), forged `^block-id`s, and control chars.
#[must_use]
pub fn sanitize_untrusted_text(raw: &str) -> String {
    let pass1 = SanitizerInput(raw).strip_html();
    let decoded = SanitizerInput(&pass1).decode_entities();
    let pass2 = SanitizerInput(&decoded).strip_html();
    SanitizerInput(&pass2).defang_markdown()
}

/// Sanitize an untrusted single-line scalar destined for YAML frontmatter (`title`, `description`).
#[must_use]
pub fn sanitize_untrusted_scalar(raw: &str, max_chars: usize) -> String {
    sanitize_untrusted_text(raw)
        .chars()
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Compress sanitized prose to strictly `<= max_words` words, returning `(summary, was_truncated)`.
#[must_use]
pub fn compress_to_word_limit(text: &str, max_words: usize) -> (String, bool) {
    let limit = max_words.max(1);
    let mut words = Vec::with_capacity(limit.min(MAX_RETREE_WORDS));
    let mut truncated = false;
    for word in text.split_whitespace() {
        if words.len() >= limit {
            truncated = true;
            break;
        }
        words.push(word);
    }
    (words.join(" "), truncated)
}

/// Compile one raw external passage into a bounded, sanitized [`ReTreeNode`].
pub fn build_retree_node(
    branch_id: &str,
    phase: u8,
    passage: &RawPassage,
) -> Result<ReTreeNode, ResearchError> {
    let canonical_url = validate_evidence_url(&passage.url)?;
    let content_sha256 = hex_digest(Sha256::digest(passage.raw_text.as_bytes()));
    let sha8 = content_sha256.get(..8).unwrap_or("00000000");
    let clean_title = sanitize_untrusted_scalar(&passage.title, 160);
    let title = if clean_title.is_empty() {
        canonical_url.clone()
    } else {
        clean_title
    };
    let sanitized = sanitize_untrusted_text(&passage.raw_text);
    let (summary, word_truncated) = compress_to_word_limit(&sanitized, MAX_RETREE_WORDS);
    let word_count = summary.split_whitespace().count();
    let passage_anchor = format!("^ev-{sha8}-p{:02}", passage.step_seq.min(99));
    let node_id = format!("rt-{branch_id}-p{phase}-s{:02}-{sha8}", passage.step_seq);
    Ok(ReTreeNode {
        node_id,
        branch_id: branch_id.to_owned(),
        phase,
        step_seq: passage.step_seq,
        canonical_url,
        title,
        content_sha256,
        passage_anchor,
        summary,
        word_count,
        truncated: passage.truncated || word_truncated,
    })
}
