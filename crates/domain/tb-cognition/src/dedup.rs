//! Pure-domain 64-slot MinHash + Count-Min Sketch + 5-stratum Length-Stratified LSH
//! near-duplicate detector (0 I/O, Miri-clean; clean-room synthesis of CPU-only structural
//! clone detection for Markdown knowledge vaults).
//!
//! - **Count-Min Sketch (CMS):** `4 x 4096` `u32` counters (64 KiB) automatically filter out
//!   high-frequency boilerplate shingles (YAML frontmatter keys, Markdown templates, headers).
//! - **64-slot MinHash:** deterministic `u64` splitmix64/FNV-1a hash family over filtered word
//!   3-shingles (falling back to 2-shingles/tokens for very short notes).
//! - **5 Length-Stratified LSH tables:** `16` bands x `4` rows per stratum with `MAX_BUCKET_SIZE`
//!   anti-DoS cap so candidate lookup stays sub-millisecond on thousands of notes.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use tb_contracts::{FxHashMap, Locator, fx_hash_map};
use tb_syntax::tokenize;

pub const MINHASH_SLOTS: usize = 64;
pub const DUPLICATES_SCHEMA_VERSION: &str = "2brain.near-duplicates/v1";
pub const DEFAULT_MIN_DUPLICATE_JACCARD: f64 = 0.65;
pub const MAX_DUPLICATE_PAIRS_LIMIT: usize = 500;
const LSH_BANDS: usize = 16;
const LSH_ROWS_PER_BAND: usize = 4;
const CMS_ROWS: usize = 4;
const CMS_COLS: usize = 4_096;
const MAX_BUCKET_SIZE: usize = 256;
const LENGTH_STRATA: usize = 5;

const CMS_SEEDS: [u64; CMS_ROWS] = [
    0x9e37_79b9_7f4a_7c15,
    0xbf58_476d_1ce4_e5b9,
    0x94d0_49bb_1331_11eb,
    0xd6e8_feb8_6659_fd93,
];

/// Fixed 64-slot MinHash signature of a note's non-boilerplate shingles.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MinHashSignature {
    pub slots: [u64; MINHASH_SLOTS],
    pub shingle_count: usize,
    pub stratum: usize,
}

impl MinHashSignature {
    /// Estimate Jaccard similarity in `[0.0, 1.0]` between two 64-slot signatures.
    #[must_use]
    pub fn jaccard(&self, other: &Self) -> f64 {
        if self.shingle_count == 0 || other.shingle_count == 0 {
            return 0.0;
        }
        let matches = self
            .slots
            .iter()
            .zip(other.slots.iter())
            .filter(|(a, b)| a == b)
            .count();
        (matches as f64) / (MINHASH_SLOTS as f64)
    }
}

/// Ranked near-duplicate candidate returned by [`MinHashDedupIndex::query`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NearDupMatch {
    pub locator: Locator,
    pub jaccard: f64,
    pub shingle_count: usize,
}

/// Canonical near-duplicate note pair (`a < b`) returned by [`MinHashDedupIndex::find_all_pairs`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DuplicatePair {
    pub a: Locator,
    pub b: Locator,
    pub jaccard: f64,
    pub a_shingles: usize,
    pub b_shingles: usize,
}

/// Deterministic vault-wide or repo-scoped near-duplicate audit report (`2brain.near-duplicates/v1`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DuplicateAuditReport {
    pub schema_version: String,
    pub repo_filter: Option<String>,
    pub notes_indexed: usize,
    pub min_jaccard: f64,
    pub total_pairs_above_threshold: usize,
    pub truncated: bool,
    pub pairs: Vec<DuplicatePair>,
}

/// Compact Count-Min Sketch (64 KiB) for corpus-wide boilerplate shingle filtering.
#[derive(Clone, Debug)]
struct CountMinSketch {
    table: Vec<u32>,
    total_docs: usize,
}

impl CountMinSketch {
    fn new() -> Self {
        Self {
            table: vec![0u32; CMS_ROWS * CMS_COLS],
            total_docs: 0,
        }
    }

    fn increment_doc(&mut self, unique_shingles: &BTreeSet<u64>) {
        self.total_docs += 1;
        let col_mask = (CMS_COLS - 1) as u64;
        for &h in unique_shingles {
            for (r, &seed) in CMS_SEEDS.iter().enumerate() {
                let col = usize::try_from(splitmix64(h ^ seed) & col_mask).unwrap_or(0);
                let idx = r * CMS_COLS + col;
                self.table[idx] = self.table[idx].saturating_add(1);
            }
        }
    }

    fn estimate_df(&self, shingle_hash: u64) -> u32 {
        let mut min_c = u32::MAX;
        let col_mask = (CMS_COLS - 1) as u64;
        for (r, &seed) in CMS_SEEDS.iter().enumerate() {
            let col = usize::try_from(splitmix64(shingle_hash ^ seed) & col_mask).unwrap_or(0);
            min_c = min_c.min(self.table[r * CMS_COLS + col]);
        }
        min_c
    }

    fn is_boilerplate(&self, shingle_hash: u64) -> bool {
        // Only filter boilerplate when corpus is large enough (>= 20 notes) and a shingle
        // appears in > 40% of documents.
        if self.total_docs < 20 {
            return false;
        }
        let cutoff = u32::try_from(((self.total_docs * 2) / 5).max(8)).unwrap_or(u32::MAX);
        self.estimate_df(shingle_hash) >= cutoff
    }
}

/// Pure-domain Length-Stratified LSH + CMS + MinHash index for CPU-only duplicate detection.
#[derive(Clone, Debug)]
pub struct MinHashDedupIndex {
    cms: CountMinSketch,
    signatures: BTreeMap<Locator, MinHashSignature>,
    /// `[stratum][band] -> band_hash -> doc locators` (capped at `MAX_BUCKET_SIZE`).
    /// Note: `band_hash` is a deterministic `u64` over local vault shingles (`MAX_BUCKET_SIZE = 256`
    /// bounds exact collisions); switch to a keyed hasher if serving untrusted multi-tenant ingest.
    buckets: Vec<Vec<FxHashMap<u64, Vec<Locator>>>>,
}

impl MinHashDedupIndex {
    /// Build a length-stratified LSH near-duplicate index from `(Locator, body_text)` pairs.
    #[must_use]
    pub fn build<'a>(docs: impl IntoIterator<Item = (Locator, &'a str)>) -> Self {
        let mut raw: Vec<(Locator, BTreeSet<u64>)> = docs
            .into_iter()
            .map(|(loc, text)| (loc, extract_shingle_hashes(text)))
            .collect();
        raw.sort_by(|a, b| a.0.cmp(&b.0));

        let mut cms = CountMinSketch::new();
        for (_, shingles) in &raw {
            cms.increment_doc(shingles);
        }

        let mut buckets: Vec<Vec<FxHashMap<u64, Vec<Locator>>>> = (0..LENGTH_STRATA)
            .map(|_| (0..LSH_BANDS).map(|_| fx_hash_map()).collect())
            .collect();
        let mut signatures = BTreeMap::new();

        for (loc, shingles) in raw {
            let sig = compute_signature(&shingles, &cms);
            if sig.shingle_count == 0 {
                continue;
            }
            for (band, band_map) in buckets[sig.stratum].iter_mut().enumerate() {
                let bh = band_hash(&sig.slots, band);
                let bucket = band_map.entry(bh).or_default();
                if bucket.len() < MAX_BUCKET_SIZE {
                    bucket.push(loc.clone());
                }
            }
            signatures.insert(loc, sig);
        }

        Self {
            cms,
            signatures,
            buckets,
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.signatures.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.signatures.is_empty()
    }

    /// Query for near-duplicates of `text` with estimated Jaccard similarity `>= min_jaccard`,
    /// probing the candidate's length stratum and adjacent strata (`stratum +/- 1`), excluding
    /// `exclude_locator` (e.g. during `--refresh`), and sorting deterministically by
    /// `jaccard desc`, `Locator asc`.
    #[must_use]
    pub fn query(
        &self,
        text: &str,
        min_jaccard: f64,
        exclude_locator: Option<&Locator>,
        limit: usize,
    ) -> Vec<NearDupMatch> {
        if limit == 0 || self.signatures.is_empty() {
            return Vec::new();
        }
        let threshold = if min_jaccard.is_finite() {
            min_jaccard.clamp(0.0, 1.0)
        } else {
            0.5
        };
        let shingles = extract_shingle_hashes(text);
        let qsig = compute_signature(&shingles, &self.cms);
        if qsig.shingle_count == 0 {
            return Vec::new();
        }

        let mut candidates: BTreeSet<&Locator> = BTreeSet::new();
        let lo_s = qsig.stratum.saturating_sub(1);
        let hi_s = (qsig.stratum + 1).min(LENGTH_STRATA - 1);
        for stratum_bands in &self.buckets[lo_s..=hi_s] {
            for (band, band_map) in stratum_bands.iter().enumerate() {
                let bh = band_hash(&qsig.slots, band);
                if let Some(locs) = band_map.get(&bh) {
                    for loc in locs {
                        if exclude_locator != Some(loc) {
                            candidates.insert(loc);
                        }
                    }
                }
            }
        }

        let mut matches: Vec<NearDupMatch> = candidates
            .into_iter()
            .filter_map(|loc| {
                let sig = self.signatures.get(loc)?;
                let sim = qsig.jaccard(sig);
                (sim >= threshold).then_some(NearDupMatch {
                    locator: loc.clone(),
                    jaccard: sim,
                    shingle_count: sig.shingle_count,
                })
            })
            .collect();
        matches.sort_by(|a, b| {
            b.jaccard
                .total_cmp(&a.jaccard)
                .then_with(|| a.locator.cmp(&b.locator))
        });
        matches.truncate(limit);
        matches
    }

    /// Discover all canonical near-duplicate pairs (`a < b`) with estimated Jaccard similarity
    /// `>= min_jaccard` via length-stratified LSH band probes (zero $O(N^2)$ scan), returning
    /// `(pairs, total_pairs_above_threshold)` deterministically sorted by
    /// `jaccard desc, a asc, b asc` and truncated to `limit`.
    #[must_use]
    pub fn find_all_pairs_with_total(
        &self,
        min_jaccard: f64,
        limit: usize,
    ) -> (Vec<DuplicatePair>, usize) {
        if limit == 0
            || self.signatures.len() < 2
            || !min_jaccard.is_finite()
            || !(0.0..=1.0).contains(&min_jaccard)
        {
            return (Vec::new(), 0);
        }

        // `self.signatures` is a `BTreeMap`, so `entries` is strictly ordered by `Locator`
        // and any canonical pair `(lo, hi)` with `lo < hi` satisfies `entries[lo].0 < entries[hi].0`.
        let entries: Vec<(&Locator, &MinHashSignature)> = self.signatures.iter().collect();
        let loc_to_idx: BTreeMap<&Locator, usize> = entries
            .iter()
            .enumerate()
            .map(|(i, (loc, _))| (*loc, i))
            .collect();

        let mut seen: BTreeSet<(usize, usize)> = BTreeSet::new();
        let mut pairs: Vec<DuplicatePair> = Vec::new();

        for (idx_a, (_, sig_a)) in entries.iter().enumerate() {
            let lo_s = sig_a.stratum.saturating_sub(1);
            let hi_s = (sig_a.stratum + 1).min(LENGTH_STRATA - 1);
            for stratum_bands in &self.buckets[lo_s..=hi_s] {
                for (band, band_map) in stratum_bands.iter().enumerate() {
                    let bh = band_hash(&sig_a.slots, band);
                    if let Some(locs) = band_map.get(&bh) {
                        for loc_b in locs {
                            let Some(&idx_b) = loc_to_idx.get(loc_b) else {
                                continue;
                            };
                            if idx_b == idx_a {
                                continue;
                            }
                            let (lo, hi) = (idx_a.min(idx_b), idx_a.max(idx_b));
                            if !seen.insert((lo, hi)) {
                                continue;
                            }
                            let sim = entries[lo].1.jaccard(entries[hi].1);
                            if sim >= min_jaccard {
                                pairs.push(DuplicatePair {
                                    a: entries[lo].0.clone(),
                                    b: entries[hi].0.clone(),
                                    jaccard: sim,
                                    a_shingles: entries[lo].1.shingle_count,
                                    b_shingles: entries[hi].1.shingle_count,
                                });
                            }
                        }
                    }
                }
            }
        }

        pairs.sort_by(|x, y| {
            y.jaccard
                .total_cmp(&x.jaccard)
                .then_with(|| x.a.cmp(&y.a))
                .then_with(|| x.b.cmp(&y.b))
        });
        let total = pairs.len();
        pairs.truncate(limit);
        (pairs, total)
    }

    /// Discover up to `limit` canonical near-duplicate pairs (`a < b`) with estimated Jaccard
    /// similarity `>= min_jaccard`.
    #[must_use]
    pub fn find_all_pairs(&self, min_jaccard: f64, limit: usize) -> Vec<DuplicatePair> {
        self.find_all_pairs_with_total(min_jaccard, limit).0
    }
}

fn length_stratum(shingle_count: usize) -> usize {
    match shingle_count {
        0..=15 => 0,
        16..=63 => 1,
        64..=255 => 2,
        256..=1_023 => 3,
        _ => 4,
    }
}

fn extract_shingle_hashes(text: &str) -> BTreeSet<u64> {
    let tokens: Vec<String> = tokenize(text).into_iter().map(|t| t.term).collect();
    let mut out = BTreeSet::new();
    if tokens.len() >= 3 {
        for win in tokens.windows(3) {
            out.insert(hash_shingle(&[
                win[0].as_str(),
                win[1].as_str(),
                win[2].as_str(),
            ]));
        }
    } else if tokens.len() == 2 {
        out.insert(hash_shingle(&[tokens[0].as_str(), tokens[1].as_str()]));
    } else if tokens.len() == 1 {
        out.insert(hash_shingle(&[tokens[0].as_str()]));
    }
    out
}

fn compute_signature(shingles: &BTreeSet<u64>, cms: &CountMinSketch) -> MinHashSignature {
    let filtered: Vec<u64> = shingles
        .iter()
        .copied()
        .filter(|&h| !cms.is_boilerplate(h))
        .collect();
    let effective: Vec<u64> = if filtered.is_empty() {
        shingles.iter().copied().collect()
    } else {
        filtered
    };
    if effective.is_empty() {
        return MinHashSignature {
            slots: [u64::MAX; MINHASH_SLOTS],
            shingle_count: 0,
            stratum: 0,
        };
    }

    let mut slots = [u64::MAX; MINHASH_SLOTS];
    for &h in &effective {
        for (i, slot) in slots.iter_mut().enumerate() {
            let salt = splitmix64(
                (i as u64)
                    .wrapping_add(1)
                    .wrapping_mul(0x9e37_79b9_7f4a_7c15),
            );
            let perm = splitmix64(h ^ salt);
            if perm < *slot {
                *slot = perm;
            }
        }
    }

    MinHashSignature {
        slots,
        shingle_count: effective.len(),
        stratum: length_stratum(effective.len()),
    }
}

fn band_hash(slots: &[u64; MINHASH_SLOTS], band: usize) -> u64 {
    let start = band * LSH_ROWS_PER_BAND;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ (band as u64);
    for &v in &slots[start..start + LSH_ROWS_PER_BAND] {
        h ^= splitmix64(v);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn hash_shingle(parts: &[&str]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for p in parts {
        for &b in p.as_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loc(name: &str) -> Locator {
        Locator::new("vault", format!("{name}.md")).unwrap()
    }

    #[test]
    fn minhash_lsh_detects_near_duplicate_ignores_unrelated_and_filters_cms_boilerplate() {
        let orig = "Acquire an exclusive flock on socket lock before unlinking any stale Unix domain socket path. Set directory permissions to 0700 and bound socket mode to 0600 so concurrent startups never clobber a live listener.";
        let near_dup = "Acquire an exclusive flock on socket lock before unlinking any stale Unix domain socket path. Set directory permissions to 0700 and bound socket mode to 0600 so concurrent daemon startups never clobber a live listener.";
        let unrelated = "Quantum phase estimation uses inverse Fourier transforms over ancilla qubits to estimate eigenvalues of unitary operators.";

        let mut docs = vec![(loc("socket-lock"), orig), (loc("quantum"), unrelated)];
        // Add 24 notes sharing identical boilerplate footer so CMS filters it out.
        let boilerplate = "standard vault template footer license mit all rights reserved";
        let filler_bodies: Vec<String> = (0..24)
            .map(|i| format!("Unique topic number {i} covering subsystem module alpha_{i} beta_{i}. {boilerplate}"))
            .collect();
        for (i, body) in filler_bodies.iter().enumerate() {
            docs.push((loc(&format!("filler-{i:02}")), body.as_str()));
        }

        let idx = MinHashDedupIndex::build(docs);
        let hits = idx.query(near_dup, 0.50, None, 5);
        assert!(!hits.is_empty(), "must detect near-duplicate socket note");
        assert_eq!(hits[0].locator, loc("socket-lock"));
        assert!(
            hits[0].jaccard >= 0.70,
            "expected high Jaccard for near-duplicate, got {}",
            hits[0].jaccard
        );

        // Pure boilerplate-only draft should not falsely match all 24 filler notes.
        let bp_hits = idx.query(
            &format!("completely distinct topic omega zeta. {boilerplate}"),
            0.50,
            None,
            5,
        );
        assert!(
            bp_hits.is_empty(),
            "CMS boilerplate filtering must prevent false clone matches: {bp_hits:?}"
        );

        // Exclude self locator during refresh.
        let self_excl = idx.query(orig, 0.50, Some(&loc("socket-lock")), 5);
        assert!(self_excl.iter().all(|m| m.locator != loc("socket-lock")));
    }

    #[test]
    fn t5_minhash_find_all_pairs_detects_strata_dups_ignores_boilerplate_and_handles_edge_cases() {
        // Pair 1 (same stratum, very high similarity ~1.0):
        let p1_a = "Acquire an exclusive flock on socket lock before unlinking any stale Unix domain socket path. Set directory permissions to 0700 and bound socket mode to 0600 so concurrent startups never clobber a live listener.";
        let p1_b = "Acquire an exclusive flock on socket lock before unlinking any stale Unix domain socket path. Set directory permissions to 0700 and bound socket mode to 0600 so concurrent daemon startups never clobber a live listener.";

        // Pair 2 (adjacent length strata: stratum 0 <= 15 shingles vs stratum 1 >= 16 shingles):
        // 15 unique 3-shingles (17 words) vs 18 unique 3-shingles (20 words) sharing 15/18 = 0.833 Jaccard.
        let p2_short = "alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima mike november oscar papa quebec";
        let p2_long = "alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima mike november oscar papa quebec romeo sierra tango";

        let unrelated = "Quantum phase estimation uses inverse Fourier transforms over ancilla qubits to estimate eigenvalues of unitary operators.";

        let boilerplate = "standard vault template footer license mit all rights reserved";
        let filler_bodies: Vec<String> = (0..24)
            .map(|i| {
                format!(
                    "Unique topic number {i} covering subsystem module alpha_{i} beta_{i} gamma_{i} delta_{i}. {boilerplate}"
                )
            })
            .collect();

        let mut docs = vec![
            (loc("z-socket-b"), p1_b),
            (loc("a-socket-a"), p1_a),
            (loc("m-strata-long"), p2_long),
            (loc("b-strata-short"), p2_short),
            (loc("quantum"), unrelated),
        ];
        for (i, body) in filler_bodies.iter().enumerate() {
            docs.push((loc(&format!("filler-{i:02}")), body.as_str()));
        }

        let idx = MinHashDedupIndex::build(docs);
        // Verify pair 2 actually spans adjacent strata (0 and 1).
        assert_eq!(idx.signatures[&loc("b-strata-short")].stratum, 0);
        assert_eq!(idx.signatures[&loc("m-strata-long")].stratum, 1);

        let (pairs, total) = idx.find_all_pairs_with_total(0.60, 50);
        assert_eq!(total, pairs.len());
        assert_eq!(
            pairs.len(),
            2,
            "expected exactly 2 near-duplicate pairs (no CMS boilerplate false positives): {pairs:?}"
        );

        // Verify canonical ordering a < b and deterministic sort: jaccard DESC, a ASC, b ASC.
        for pair in &pairs {
            assert!(pair.a < pair.b, "pair must be canonical a < b: {pair:?}");
            assert!(pair.jaccard >= 0.60);
            assert!(pair.a_shingles > 0 && pair.b_shingles > 0);
        }
        assert!(pairs[0].jaccard >= pairs[1].jaccard);

        let pair_locs: BTreeSet<(Locator, Locator)> =
            pairs.iter().map(|p| (p.a.clone(), p.b.clone())).collect();
        assert!(pair_locs.contains(&(loc("a-socket-a"), loc("z-socket-b"))));
        assert!(pair_locs.contains(&(loc("b-strata-short"), loc("m-strata-long"))));

        // Truncation reports exact total while limiting returned slice.
        let (trunc_pairs, trunc_total) = idx.find_all_pairs_with_total(0.60, 1);
        assert_eq!(trunc_pairs.len(), 1);
        assert_eq!(trunc_total, 2);
        assert_eq!(trunc_pairs[0], pairs[0]);
        assert_eq!(idx.find_all_pairs(0.60, 1), trunc_pairs);

        // Edge cases: limit == 0, NaN / out-of-range thresholds, 0-note and 1-note indexes.
        assert_eq!(idx.find_all_pairs_with_total(0.60, 0), (Vec::new(), 0));
        assert_eq!(idx.find_all_pairs_with_total(f64::NAN, 10), (Vec::new(), 0));
        assert_eq!(
            idx.find_all_pairs_with_total(f64::INFINITY, 10),
            (Vec::new(), 0)
        );
        assert_eq!(idx.find_all_pairs_with_total(-0.1, 10), (Vec::new(), 0));
        assert_eq!(idx.find_all_pairs_with_total(1.1, 10), (Vec::new(), 0));

        let empty = MinHashDedupIndex::build(std::iter::empty::<(Locator, &str)>());
        assert_eq!(empty.find_all_pairs_with_total(0.5, 10), (Vec::new(), 0));

        let single = MinHashDedupIndex::build(vec![(loc("only"), p1_a)]);
        assert_eq!(single.find_all_pairs_with_total(0.5, 10), (Vec::new(), 0));
    }
}
