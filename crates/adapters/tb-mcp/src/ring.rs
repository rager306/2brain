//! Bounded per-session `ResponseRing` for read deduplication and slice/grep inspection
//! without re-sending unchanged note bodies over MCP.
//!
//! Security & SEM-02 invariants:
//! - Isolated per session (`TwoBrainMcp::for_session()` allocates a fresh ring).
//! - Always bound to live-verified `(repo, path, sha256)`; stale/mutated notes are invalidated
//!   immediately and never returned as deduplicated hits.
//! - Hard caps on entry count (`MAX_RING_ENTRIES = 32`) and total bytes (`MAX_RING_BYTES = 2 MiB`).

use std::collections::VecDeque;

use serde_json::{Value, json};

fn literal_grep_lines(text: &str, needle: &str, limit: usize) -> Vec<Value> {
    let needle_lower = needle.to_lowercase();
    let mut out = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        if let Some(col) = line.to_lowercase().find(&needle_lower) {
            out.push(json!({
                "line": idx + 1,
                "column": col + 1,
                "snippet": line.chars().take(240).collect::<String>(),
            }));
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

pub const MAX_RING_ENTRIES: usize = 32;
pub const MAX_RING_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct RingEntry {
    pub id: u64,
    pub repo: String,
    pub path: String,
    pub sha256: String,
    pub short_hash: String,
    pub content: String,
}

#[derive(Default, Debug)]
pub struct ResponseRing {
    next_id: u64,
    total_bytes: usize,
    entries: VecDeque<RingEntry>,
}

impl ResponseRing {
    /// Check if this session already transmitted `(repo, path)` at exact `sha256`.
    #[must_use]
    pub fn find_exact(&self, repo: &str, path: &str, sha256: &str) -> Option<&RingEntry> {
        self.entries
            .iter()
            .rev()
            .find(|e| e.repo == repo && e.path == path && e.sha256 == sha256)
    }

    /// Lookup an entry by numeric `ring_id` (returning repo, path, sha256) for live-disk verification.
    #[must_use]
    pub fn lookup_meta(&self, ring_id: u64) -> Option<(String, String, String)> {
        self.entries
            .iter()
            .find(|e| e.id == ring_id)
            .map(|e| (e.repo.clone(), e.path.clone(), e.sha256.clone()))
    }

    /// Record a freshly transmitted complete `tb_content` payload, evicting oldest entries to
    /// stay within `MAX_RING_ENTRIES` and `MAX_RING_BYTES`.
    pub fn record(
        &mut self,
        repo: &str,
        path: &str,
        sha256: &str,
        short_hash: &str,
        content: &str,
    ) -> Option<u64> {
        // Always invalidate any stale prior revision of (repo, path) BEFORE checking size cap.
        self.invalidate(repo, path);
        if content.len() > MAX_RING_BYTES {
            return None;
        }
        while self.entries.len() >= MAX_RING_ENTRIES
            || self.total_bytes.saturating_add(content.len()) > MAX_RING_BYTES
        {
            let Some(oldest) = self.entries.pop_front() else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(oldest.content.len());
        }
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        self.total_bytes = self.total_bytes.saturating_add(content.len());
        self.entries.push_back(RingEntry {
            id,
            repo: repo.to_owned(),
            path: path.to_owned(),
            sha256: sha256.to_owned(),
            short_hash: short_hash.to_owned(),
            content: content.to_owned(),
        });
        Some(id)
    }

    /// Invalidate cached entries for `(repo, path)` after a mutation or mismatch.
    pub fn invalidate(&mut self, repo: &str, path: &str) {
        let mut i = 0;
        while i < self.entries.len() {
            if self.entries[i].repo == repo && self.entries[i].path == path {
                if let Some(removed) = self.entries.remove(i) {
                    self.total_bytes = self.total_bytes.saturating_sub(removed.content.len());
                }
            } else {
                i += 1;
            }
        }
    }

    /// Invalidate all cached entries belonging to `repo` (e.g. after repo-wide `tb_rename_type`).
    pub fn invalidate_repo(&mut self, repo: &str) {
        let mut i = 0;
        while i < self.entries.len() {
            if self.entries[i].repo == repo {
                if let Some(removed) = self.entries.remove(i) {
                    self.total_bytes = self.total_bytes.saturating_sub(removed.content.len());
                }
            } else {
                i += 1;
            }
        }
    }

    /// Inspect ring entries (`peek` summary, `slice` char range, or literal `grep`), filtering
    /// strictly to repositories allowed by `repo_allowed`.
    pub fn inspect(
        &self,
        op: &str,
        ring_id: Option<u64>,
        offset_chars: usize,
        max_chars: usize,
        pattern: Option<&str>,
        repo_allowed: impl Fn(&str) -> bool,
    ) -> Result<Value, String> {
        match op {
            "peek" | "list" => {
                let mut filtered_bytes = 0usize;
                let items: Vec<Value> = self
                    .entries
                    .iter()
                    .filter(|e| repo_allowed(&e.repo))
                    .map(|e| {
                        filtered_bytes = filtered_bytes.saturating_add(e.content.len());
                        json!({
                            "ring_id": e.id,
                            "repo": e.repo,
                            "path": e.path,
                            "sha256": e.sha256,
                            "hash": e.short_hash,
                            "bytes": e.content.len(),
                        })
                    })
                    .collect();
                Ok(json!({
                    "response_ring": {
                        "op": "peek",
                        "total_entries": items.len(),
                        "total_bytes": filtered_bytes,
                        "entries": items,
                    }
                }))
            }
            "slice" => {
                let id = ring_id.ok_or_else(|| "'ring_id' is required for slice".to_owned())?;
                let entry = self
                    .entries
                    .iter()
                    .find(|e| e.id == id && repo_allowed(&e.repo))
                    .ok_or_else(|| format!("ring entry {id} not found"))?;
                let cap = max_chars.clamp(1, 32_000);
                let text: String = entry.content.chars().skip(offset_chars).take(cap).collect();
                let total_chars = entry.content.chars().count();
                Ok(json!({
                    "response_ring": {
                        "op": "slice",
                        "ring_id": entry.id,
                        "repo": entry.repo,
                        "path": entry.path,
                        "sha256": entry.sha256,
                        "offset_chars": offset_chars,
                        "returned_chars": text.chars().count(),
                        "total_chars": total_chars,
                        "text": text,
                    }
                }))
            }
            "grep" => {
                let id = ring_id.ok_or_else(|| "'ring_id' is required for grep".to_owned())?;
                let pat = pattern
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "'pattern' is required for grep".to_owned())?;
                let entry = self
                    .entries
                    .iter()
                    .find(|e| e.id == id && repo_allowed(&e.repo))
                    .ok_or_else(|| format!("ring entry {id} not found"))?;
                let matches = literal_grep_lines(&entry.content, pat, 50);
                Ok(json!({
                    "response_ring": {
                        "op": "grep",
                        "ring_id": entry.id,
                        "repo": entry.repo,
                        "path": entry.path,
                        "pattern": pat,
                        "matches": matches,
                    }
                }))
            }
            other => Err(format!(
                "invalid response_ring op '{other}' (expected 'peek', 'slice', or 'grep')"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_deduplicates_slices_greps_invalidates_and_enforces_repo_filter() {
        let mut ring = ResponseRing::default();
        let id = ring
            .record(
                "vault",
                "a.md",
                "sha1",
                "h1",
                "line one\nalpha needle\nline three",
            )
            .unwrap();
        assert_eq!(ring.find_exact("vault", "a.md", "sha1").unwrap().id, id);
        assert!(ring.find_exact("vault", "a.md", "sha2").is_none());

        let sliced = ring
            .inspect("slice", Some(id), 9, 12, None, |r| r == "vault")
            .unwrap();
        assert_eq!(sliced["response_ring"]["text"], json!("alpha needle"));

        let grepped = ring
            .inspect("grep", Some(id), 0, 100, Some("needle"), |r| r == "vault")
            .unwrap();
        assert_eq!(
            grepped["response_ring"]["matches"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        // Revoked repository cannot inspect ring entry.
        assert!(
            ring.inspect("slice", Some(id), 0, 10, None, |_| false)
                .is_err()
        );

        // Mutation invalidates cached body.
        ring.invalidate("vault", "a.md");
        assert!(ring.find_exact("vault", "a.md", "sha1").is_none());
    }
}
