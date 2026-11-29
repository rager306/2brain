//! Conservative per-session token-savings ledger for MCP read deduplication (`ResponseRing`)
//! and `tb_context` `ETag` `not_modified` hits.
//!
//! Anti-gaming & honesty invariants:
//! - Isolated per session (`TwoBrainMcp::for_session()` allocates a fresh ledger).
//! - **Once-per-note-per-session cap:** each `(repo, path)` is credited at most ONCE per session
//!   for `tb_content` dedup and at most ONCE per session for `tb_context` `not_modified` ETag hits
//!   (keyed by underlying `(repo, path)` locators so query whitespace or `max_chars` jitter cannot
//!   mint duplicate credits or grow state unbounded).
//! - **Per-call file cap:** at most `MAX_FILES_CREDITED_PER_CALL = 8` notes credited per call.
//! - **Saturating `u128` accounting (Rule #20)** and **Rule #18 repo-filtered reporting** so
//!   revoked repositories can never leak counts through the ledger.

use std::collections::{BTreeMap, HashSet};

use serde_json::{Value, json};

pub const MAX_FILES_CREDITED_PER_CALL: usize = 8;

#[derive(Clone, Debug, Default)]
struct RepoSavings {
    credited_saved_tokens: u128,
    credited_saved_bytes: u128,
    content_dedup_credits: u64,
    context_etag_credits: u64,
    repeat_hits_uncapped: u64,
}

/// Conservative per-session savings ledger.
#[derive(Clone, Debug, Default)]
pub struct SavingsLedger {
    credited_content_notes: HashSet<(String, String)>,
    credited_context_notes: HashSet<(String, String)>,
    by_repo: BTreeMap<String, RepoSavings>,
}

impl SavingsLedger {
    /// Credit a `ResponseRing` `tb_content(dedup=true)` hit for `(repo, path)`.
    /// Returns `true` if newly credited (first time this note was deduped in this session),
    /// or `false` if already credited (recorded only in `repeat_hits_uncapped`).
    pub fn record_content_dedup(&mut self, repo: &str, path: &str, saved_bytes: usize) -> bool {
        if saved_bytes == 0 {
            return false;
        }
        let entry = self.by_repo.entry(repo.to_owned()).or_default();
        let key = (repo.to_owned(), path.to_owned());
        if !self.credited_content_notes.insert(key) {
            entry.repeat_hits_uncapped = entry.repeat_hits_uncapped.saturating_add(1);
            return false;
        }
        let bytes = saved_bytes as u128;
        let tokens = (saved_bytes.div_ceil(4)) as u128;
        entry.credited_saved_bytes = entry.credited_saved_bytes.saturating_add(bytes);
        entry.credited_saved_tokens = entry.credited_saved_tokens.saturating_add(tokens);
        entry.content_dedup_credits = entry.content_dedup_credits.saturating_add(1);
        true
    }

    /// Credit a `tb_context(if_none_match=...)` `not_modified: true` hit strictly per underlying
    /// note `(repo, path)` (at most once per note per session, at most `MAX_FILES_CREDITED_PER_CALL`
    /// notes per call). Immune to whitespace/parameter jitter on identical packs.
    pub fn record_context_etag(
        &mut self,
        scope_repo: Option<&str>,
        saved_tokens: usize,
        saved_locators: &[(String, String)],
    ) -> bool {
        if saved_tokens == 0 || saved_locators.is_empty() {
            return false;
        }
        let total_notes = saved_locators.len();
        let mut newly_credited_by_repo: BTreeMap<String, usize> = BTreeMap::new();
        let mut total_newly_credited = 0usize;

        for (note_repo, note_path) in saved_locators {
            if total_newly_credited >= MAX_FILES_CREDITED_PER_CALL {
                break;
            }
            if self
                .credited_context_notes
                .insert((note_repo.clone(), note_path.clone()))
            {
                let bucket = scope_repo.unwrap_or(note_repo.as_str()).to_owned();
                *newly_credited_by_repo.entry(bucket).or_insert(0) += 1;
                total_newly_credited += 1;
            }
        }

        if total_newly_credited == 0 {
            let bucket = scope_repo
                .unwrap_or_else(|| saved_locators[0].0.as_str())
                .to_owned();
            let entry = self.by_repo.entry(bucket).or_default();
            entry.repeat_hits_uncapped = entry.repeat_hits_uncapped.saturating_add(1);
            return false;
        }

        let mut credited_any = false;
        for (bucket, count) in newly_credited_by_repo {
            let share_tokens = (saved_tokens as u128)
                .saturating_mul(count as u128)
                .div_ceil(total_notes as u128);
            let share_bytes = share_tokens.saturating_mul(4);
            let entry = self.by_repo.entry(bucket).or_default();
            entry.credited_saved_tokens = entry.credited_saved_tokens.saturating_add(share_tokens);
            entry.credited_saved_bytes = entry.credited_saved_bytes.saturating_add(share_bytes);
            entry.context_etag_credits = entry.context_etag_credits.saturating_add(count as u64);
            credited_any = true;
        }
        credited_any
    }

    /// Render a conservative JSON report, filtering strictly to repositories authorized by
    /// `repo_allowed` (when `restricted` is `true`, workspace-wide `""` bucket is excluded).
    #[must_use]
    pub fn report(&self, restricted: bool, repo_allowed: impl Fn(&str) -> bool) -> Value {
        let mut total_tokens: u128 = 0;
        let mut total_bytes: u128 = 0;
        let mut content_credits: u64 = 0;
        let mut context_credits: u64 = 0;
        let mut repeat_hits: u64 = 0;

        for (repo, stats) in &self.by_repo {
            if repo.is_empty() {
                if restricted {
                    continue;
                }
            } else if !repo_allowed(repo) {
                continue;
            }
            total_tokens = total_tokens.saturating_add(stats.credited_saved_tokens);
            total_bytes = total_bytes.saturating_add(stats.credited_saved_bytes);
            content_credits = content_credits.saturating_add(stats.content_dedup_credits);
            context_credits = context_credits.saturating_add(stats.context_etag_credits);
            repeat_hits = repeat_hits.saturating_add(stats.repeat_hits_uncapped);
        }

        json!({
            "credited_saved_tokens": u64::try_from(total_tokens).unwrap_or(u64::MAX),
            "credited_saved_bytes": u64::try_from(total_bytes).unwrap_or(u64::MAX),
            "credited_events": content_credits.saturating_add(context_credits),
            "content_dedup_credits": content_credits,
            "context_etag_credits": context_credits,
            "repeat_hits_uncapped": repeat_hits,
            "policy": {
                "once_per_note_per_session": true,
                "max_files_credited_per_call": MAX_FILES_CREDITED_PER_CALL,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn savings_enforces_once_per_note_cap_per_call_cap_and_repo_isolation() {
        let mut ledger = SavingsLedger::default();
        assert!(ledger.record_content_dedup("allowed", "a.md", 400));
        // Second dedup on same note must NOT inflate credited tokens.
        assert!(!ledger.record_content_dedup("allowed", "a.md", 400));
        assert!(ledger.record_content_dedup("revoked", "secret.md", 4000));

        // Context ETag credited strictly per underlying note (<= 8 per call), immune to ETag jitter.
        let locs_16: Vec<(String, String)> = (0..16)
            .map(|i| ("allowed".to_owned(), format!("n{i}.md")))
            .collect();
        assert!(ledger.record_context_etag(Some("allowed"), 1600, &locs_16));
        // Repeating first 8 notes (even with different query whitespace/ETag) credits 0 new tokens!
        assert!(!ledger.record_context_etag(Some("allowed"), 1600, &locs_16[..8]));

        let scoped = ledger.report(true, |r| r == "allowed");
        // 100 tokens from a.md + 800 tokens (1600 * 8 / 16) from first 8 notes = 900 tokens.
        assert_eq!(scoped["credited_saved_tokens"], json!(900));
        assert_eq!(scoped["content_dedup_credits"], json!(1));
        assert_eq!(scoped["context_etag_credits"], json!(8));
        assert_eq!(scoped["repeat_hits_uncapped"], json!(2));
    }
}
