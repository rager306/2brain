//! Pure-domain Scoped Feedback (`Combo` + `Keyword` + `skip-above` + `forceInjectCap <= 3`,
//! 0 I/O, Miri-clean; clean-room synthesis of non-poisonable query feedback).
//!
//! Safety invariants:
//! - Boosts are strictly bounded and clamped at `>= 0.0` (negative skip-above signals can reduce
//!   positive keyword affinity back to `0.0`, never below `0.0`, preventing negative-poisoning DoS).
//! - Keyword boosts merge with `max()` across matched query terms (never unbounded sum).
//! - Force-injected candidates are strictly capped at `MAX_FORCE_INJECT = 3` and filtered by `repo`.
//! - Bounded map sizes prevent unbounded heap growth in long-running daemons.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use tb_contracts::Locator;
use tb_syntax::tokenize;

/// Maximum positive boost from an exact `(normalized_query, locator)` combo match.
pub const MAX_COMBO_BOOST: f64 = 0.35;

/// Maximum positive boost from keyword-scoped affinity (merged via `max()` across terms).
pub const MAX_KEYWORD_BOOST: f64 = 0.25;

/// Maximum number of force-injected locators per query (`forceInjectCap <= 3`).
pub const MAX_FORCE_INJECT: usize = 3;

const MAX_COMBO_KEYS: usize = 2_048;
const MAX_KEYWORD_KEYS: usize = 4_096;
const MAX_LOCATORS_PER_KEY: usize = 16;

const FEEDBACK_STOPWORDS: &[&str] = &[
    "the",
    "and",
    "for",
    "with",
    "that",
    "this",
    "from",
    "into",
    "about",
    "how",
    "why",
    "what",
    "when",
    "where",
    "which",
    "who",
    "does",
    "not",
    "can",
    "are",
    "was",
    "were",
    "use",
    "как",
    "что",
    "где",
    "когда",
    "почему",
    "для",
    "при",
    "без",
    "или",
    "это",
    "все",
    "над",
    "под",
    "через",
    "чтобы",
    "если",
];

/// Summary counters for diagnostic inspection of a [`FeedbackLedger`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct FeedbackStats {
    pub events_recorded: u64,
    pub combo_keys: usize,
    pub keyword_keys: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct AffinityEntry {
    positives: u32,
    skips: u32,
}

impl AffinityEntry {
    fn net_score(&self, cap: f64, pos_step: f64, skip_step: f64) -> f64 {
        let pos = ((f64::from(self.positives) + 1.0).ln() * pos_step).min(cap);
        let neg = (f64::from(self.skips) * skip_step).min(cap);
        (pos - neg).clamp(0.0, cap)
    }
}

/// Pure-domain scoped feedback store (`Combo` + `Keyword` + `skip-above`).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FeedbackLedger {
    events_recorded: u64,
    /// Normalized query key -> locator -> positive combo affinity.
    combo: BTreeMap<String, BTreeMap<Locator, AffinityEntry>>,
    /// Individual non-stopword query term -> locator -> keyword affinity + skip-above counts.
    keywords: BTreeMap<String, BTreeMap<Locator, AffinityEntry>>,
}

impl FeedbackLedger {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.events_recorded == 0
    }

    #[must_use]
    pub fn stats(&self) -> FeedbackStats {
        FeedbackStats {
            events_recorded: self.events_recorded,
            combo_keys: self.combo.len(),
            keyword_keys: self.keywords.len(),
        }
    }

    /// Record one retrieval feedback observation: `selected` fulfilled `query`, while
    /// `skipped_above` notes appeared above it and were skipped by the agent/user.
    pub fn record(&mut self, query: &str, selected: &Locator, skipped_above: &[Locator]) {
        self.record_raw(query, selected, skipped_above);
    }

    /// Aggregate total positive selection counts per locator across recorded feedback keywords.
    #[must_use]
    pub fn selection_counts(&self) -> BTreeMap<Locator, u32> {
        let mut counts: BTreeMap<Locator, u32> = BTreeMap::new();
        for bucket in self.combo.values() {
            for (loc, entry) in bucket {
                let cur = counts.entry(loc.clone()).or_insert(0);
                *cur = cur.saturating_add(entry.positives);
            }
        }
        counts
    }

    fn record_raw(&mut self, query: &str, selected: &Locator, skipped_above: &[Locator]) {
        let terms = significant_terms(query);
        if terms.is_empty() {
            return;
        }
        self.events_recorded = self.events_recorded.saturating_add(1);

        let combo_key = terms.join(" ");
        if self.combo.contains_key(&combo_key) || self.combo.len() < MAX_COMBO_KEYS {
            let bucket = self.combo.entry(combo_key).or_default();
            if bucket.contains_key(selected) || bucket.len() < MAX_LOCATORS_PER_KEY {
                let entry = bucket.entry(selected.clone()).or_default();
                entry.positives = entry.positives.saturating_add(1);
            }
            for skipped in skipped_above {
                if skipped == selected {
                    continue;
                }
                if let Some(entry) = bucket.get_mut(skipped) {
                    entry.skips = entry.skips.saturating_add(1);
                }
            }
        }

        for term in &terms {
            if !self.keywords.contains_key(term) && self.keywords.len() >= MAX_KEYWORD_KEYS {
                continue;
            }
            let bucket = self.keywords.entry(term.clone()).or_default();
            if bucket.contains_key(selected) || bucket.len() < MAX_LOCATORS_PER_KEY {
                let entry = bucket.entry(selected.clone()).or_default();
                entry.positives = entry.positives.saturating_add(1);
            }
            // Skip-above penalties apply ONLY to existing keyword-scoped entries (never poisoning
            // global note scores or creating unbounded negative entries).
            for skipped in skipped_above {
                if skipped == selected {
                    continue;
                }
                if let Some(entry) = bucket.get_mut(skipped) {
                    entry.skips = entry.skips.saturating_add(1);
                }
            }
        }
    }

    /// Compute non-negative bounded feedback boost in `[0.0, MAX_COMBO_BOOST + MAX_KEYWORD_BOOST]`
    /// for `(query, locator)` using `max()` merge over keyword terms.
    #[must_use]
    pub fn boost_for(&self, query: &str, locator: &Locator) -> f64 {
        if self.events_recorded == 0 {
            return 0.0;
        }
        let terms = significant_terms(query);
        if terms.is_empty() {
            return 0.0;
        }
        let combo_key = terms.join(" ");
        let combo_boost = self
            .combo
            .get(&combo_key)
            .and_then(|b| b.get(locator))
            .map_or(0.0, |e| e.net_score(MAX_COMBO_BOOST, 0.22, 0.08));

        let kw_boost = terms
            .iter()
            .filter_map(|t| self.keywords.get(t).and_then(|b| b.get(locator)))
            .map(|e| e.net_score(MAX_KEYWORD_BOOST, 0.14, 0.06))
            .fold(0.0f64, f64::max);

        (combo_boost + kw_boost).clamp(0.0, MAX_COMBO_BOOST + MAX_KEYWORD_BOOST)
    }

    /// Return up to `cap.min(MAX_FORCE_INJECT)` confirmed locators for `query` (strictly within
    /// `repo_filter` when set) to rescue first-stage recall misses, deterministically ordered by
    /// boost descending then `Locator` ascending.
    #[must_use]
    pub fn force_inject_candidates(
        &self,
        query: &str,
        repo_filter: Option<&str>,
        cap: usize,
    ) -> Vec<(Locator, f64)> {
        let limit = cap.min(MAX_FORCE_INJECT);
        if limit == 0 || self.events_recorded == 0 {
            return Vec::new();
        }
        let terms = significant_terms(query);
        if terms.is_empty() {
            return Vec::new();
        }
        let combo_key = terms.join(" ");
        let mut cands: BTreeSet<Locator> = BTreeSet::new();
        if let Some(bucket) = self.combo.get(&combo_key) {
            for (loc, entry) in bucket {
                if entry.positives > 0 && repo_filter.is_none_or(|r| loc.repo == r) {
                    cands.insert(loc.clone());
                }
            }
        }
        for t in &terms {
            if let Some(bucket) = self.keywords.get(t) {
                for (loc, entry) in bucket {
                    if entry.positives >= 2 && repo_filter.is_none_or(|r| loc.repo == r) {
                        cands.insert(loc.clone());
                    }
                }
            }
        }
        let mut scored: Vec<(Locator, f64)> = cands
            .into_iter()
            .filter_map(|loc| {
                let b = self.boost_for(query, &loc);
                (b > 0.05).then_some((loc, b))
            })
            .collect();
        scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        scored.truncate(limit);
        scored
    }
}

fn significant_terms(query: &str) -> Vec<String> {
    let mut set = BTreeSet::new();
    for tok in tokenize(query) {
        if tok.term.chars().count() >= 3 && !FEEDBACK_STOPWORDS.contains(&tok.term.as_str()) {
            set.insert(tok.term);
        }
    }
    set.into_iter().take(12).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loc(repo: &str, path: &str) -> Locator {
        Locator::new(repo, path).unwrap()
    }

    #[test]
    fn scoped_feedback_boosts_combo_clamps_skips_at_zero_and_caps_force_inject() {
        let mut fb = FeedbackLedger::new();
        let a = loc("vault", "patterns/a.md");
        let b = loc("vault", "patterns/b.md");
        let c = loc("vault", "patterns/c.md");
        let d = loc("vault", "patterns/d.md");
        let revoked = loc("revoked", "secret.md");

        assert_eq!(fb.boost_for("backoff jitter", &a), 0.0);

        fb.record("backoff jitter", &a, &[]);
        let b1 = fb.boost_for("backoff jitter", &a);
        assert!(b1 > 0.1 && b1 <= MAX_COMBO_BOOST + MAX_KEYWORD_BOOST);

        // Repeated skip-above on `a` reduces keyword boost back toward 0, NEVER negative.
        for _ in 0..20 {
            fb.record("backoff retry", &b, std::slice::from_ref(&a));
        }
        let after_skips = fb.boost_for("backoff retry", &a);
        assert!(
            after_skips >= 0.0,
            "skip-above penalty must clamp at >= 0.0"
        );
        assert_eq!(after_skips, 0.0);

        // Force-inject respects MAX_FORCE_INJECT=3 and strict repo_filter isolation.
        for target in [&a, &b, &c, &d, &revoked] {
            fb.record("backoff jitter", target, &[]);
        }
        let injected = fb.force_inject_candidates("backoff jitter", Some("vault"), 10);
        assert_eq!(injected.len(), MAX_FORCE_INJECT);
        assert!(injected.iter().all(|(l, _)| l.repo == "vault"));

        // Selecting a note across distinct queries accumulates counts in selection_counts().
        fb.record("exponential backoff", &a, &[]);
        fb.record("retry storm", &a, &[]);
        let counts = fb.selection_counts();
        assert_eq!(counts.get(&a).copied(), Some(4));
    }
}
