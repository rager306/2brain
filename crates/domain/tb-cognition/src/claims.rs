//! Pure-domain Claim Layer (`D03`), Temporal Validity (`R14`), and Polysingularity
//! Contradiction Audit (`0` I/O, Miri-clean).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tb_contracts::{FxHashSet, Locator, fx_hash_set};

/// Epistemic polarity of a claim.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Polarity {
    Positive,
    Negative,
    Neutral,
    Conditional,
}

impl Polarity {
    #[must_use]
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("positive" | "supports" | "affirm" | "true" | "for") => Self::Positive,
            Some("negative" | "refutes" | "deny" | "false" | "against") => Self::Negative,
            Some("conditional" | "scoped" | "depends") => Self::Conditional,
            _ => Self::Neutral,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Positive => "positive",
            Self::Negative => "negative",
            Self::Neutral => "neutral",
            Self::Conditional => "conditional",
        }
    }
}

/// Epistemic modality of a claim (`D03`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Modality {
    Fact,
    Hypothesis,
    Decision,
    Norm,
    Open,
}

impl Modality {
    #[must_use]
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("fact" | "observation" | "measurement" | "evidence") => Self::Fact,
            Some("hypothesis" | "conjecture" | "speculation") => Self::Hypothesis,
            Some("decision" | "adr" | "commitment") => Self::Decision,
            Some("norm" | "rule" | "policy" | "principle" | "invariant") => Self::Norm,
            _ => Self::Open,
        }
    }
}

/// Temporal validity classification of a claim at an `as_of` date (`R14`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TemporalStatus {
    Active,
    Expired,
    NotYetValid,
    /// Claim was observed (`observed_at` / `known_time`) strictly after `as_of` (`R14`/`AE14`).
    NotYetKnown,
    Superseded,
    UnknownWindow,
}

/// One ambiguous frontmatter reference (`supersedes` or `conflicts_with`) that matched
/// multiple notes by stem and therefore cannot be resolved unambiguously.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AmbiguousClaimRef {
    pub field: String,
    pub raw_target: String,
    pub candidates: Vec<Locator>,
}

/// Normalized claim record extracted from a note's frontmatter.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ClaimRecord {
    pub locator: Locator,
    pub sha256: String,
    pub kind: Option<String>,
    pub status: Option<String>,
    /// Optional normalized subject/key used to detect implicit polarity clashes.
    pub claim_key: Option<String>,
    pub polarity: Polarity,
    pub modality: Modality,
    pub valid_from: Option<String>,
    pub valid_to: Option<String>,
    pub observed_at: Option<String>,
    /// Optional explicit provenance origin/source family (`R14`/`AE14` ten-copy dedup).
    /// When omitted, origin deduplication falls back to `content_sha256:<sha256>`.
    #[serde(default)]
    pub origin: Option<String>,
    pub supersedes: Vec<Locator>,
    pub conflicts_with: Vec<Locator>,
    #[serde(default)]
    pub ambiguous_references: Vec<AmbiguousClaimRef>,
    pub summary: Option<String>,
}

/// Kind of epistemic or temporal anomaly surfaced by [`audit_contradictions`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContradictionKind {
    ExplicitConflict,
    ImplicitPolarityClash,
    SupersessionAnomaly,
    ExpiredActiveClaim,
    AmbiguousReference,
}

impl ContradictionKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExplicitConflict => "explicit_conflict",
            Self::ImplicitPolarityClash => "implicit_polarity_clash",
            Self::SupersessionAnomaly => "supersession_anomaly",
            Self::ExpiredActiveClaim => "expired_active_claim",
            Self::AmbiguousReference => "ambiguous_reference",
        }
    }
}

/// One preserved pole of a contradiction (Polysingularity — never collapsed silently).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ContradictionPole {
    pub locator: Locator,
    pub sha256: String,
    pub polarity: Polarity,
    pub modality: Modality,
    pub temporal_status: TemporalStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    pub summary: Option<String>,
}

/// One surfaced epistemic contradiction or temporal anomaly with stable [`conflict_id`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ContradictionItem {
    pub conflict_id: String,
    pub kind: ContradictionKind,
    pub severity: String,
    pub claim_key: Option<String>,
    pub poles: Vec<ContradictionPole>,
    /// Count of independent provenance origins across `poles` (`AE14`: 10 copies = 1 origin).
    #[serde(default)]
    pub unique_origins: usize,
    /// Multiplicity per canonical origin key across `poles`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub origin_counts: BTreeMap<String, usize>,
    pub explanation: String,
}

/// Aggregate temporal distribution across inspected claims.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TemporalSummary {
    pub total_claims: usize,
    pub active: usize,
    pub expired: usize,
    pub not_yet_valid: usize,
    #[serde(default)]
    pub not_yet_known: usize,
    pub superseded: usize,
    pub unknown_window: usize,
    pub as_of: Option<String>,
}

/// Full deterministic contradiction and temporal validity audit report.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ContradictionAuditReport {
    pub temporal_summary: TemporalSummary,
    pub total_conflicts: usize,
    pub conflicts: Vec<ContradictionItem>,
}

/// Validate and extract a canonical `YYYY-MM-DD` prefix from an ISO-8601 date/timestamp.
///
/// Accepts either exact 10-byte `YYYY-MM-DD` or `YYYY-MM-DD` followed by an ISO-8601 time
/// separator (`T`, `t`, or space); rejects arbitrary trailing garbage (`2026-03-01foo`).
#[must_use]
pub fn parse_iso_date_prefix(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.len() < 10 {
        return None;
    }
    if trimmed.len() > 10 && !matches!(trimmed.as_bytes()[10], b'T' | b't' | b' ') {
        return None;
    }
    let prefix = trimmed.get(..10)?;
    let bytes = prefix.as_bytes();
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes[0..4].iter().all(u8::is_ascii_digit)
        || !bytes[5..7].iter().all(u8::is_ascii_digit)
        || !bytes[8..10].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let year: u16 = prefix.get(0..4)?.parse().ok()?;
    let month: u8 = prefix.get(5..7)?.parse().ok()?;
    let day: u8 = prefix.get(8..10)?.parse().ok()?;
    if year < 1900 || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Verify day-of-month upper bound (conservative calendar check).
    let max_day = match month {
        2 => {
            let leap =
                (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400);
            if leap { 29 } else { 28 }
        }
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if day > max_day {
        return None;
    }
    Some(prefix)
}

/// Deterministic, order-independent, length-prefixed SHA-256 identifier for a contradiction.
#[must_use]
pub fn conflict_id(kind: ContradictionKind, poles: &[Locator], extra_key: Option<&str>) -> String {
    let mut sorted: Vec<String> = poles
        .iter()
        .map(|l| format!("{}/{}", l.repo, l.path))
        .collect();
    sorted.sort();
    sorted.dedup();

    let mut hasher = Sha256::new();
    hasher.update(b"2brain.conflict-id/v1\0");
    let kind_s = kind.as_str();
    hasher.update((kind_s.len() as u64).to_le_bytes());
    hasher.update(kind_s.as_bytes());
    if let Some(k) = extra_key {
        hasher.update([1u8]);
        hasher.update((k.len() as u64).to_le_bytes());
        hasher.update(k.as_bytes());
    } else {
        hasher.update([0u8]);
    }
    hasher.update((sorted.len() as u64).to_le_bytes());
    for p in &sorted {
        hasher.update((p.len() as u64).to_le_bytes());
        hasher.update(p.as_bytes());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(20);
    for byte in &digest[..8] {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    format!("c_{hex}")
}

/// Run the pure-domain Polysingularity Contradiction & Temporal Validity Audit (`D03` + `R14`).
#[must_use]
pub fn audit_contradictions(
    claims: &[ClaimRecord],
    as_of: Option<&str>,
    limit: usize,
) -> ContradictionAuditReport {
    let valid_as_of = as_of.and_then(parse_iso_date_prefix);
    let by_loc: BTreeMap<&Locator, usize> = claims
        .iter()
        .enumerate()
        .map(|(i, c)| (&c.locator, i))
        .collect();

    // First pass: temporal window evaluation (before supersession).
    let mut base_status = vec![TemporalStatus::Active; claims.len()];
    for (idx, c) in claims.iter().enumerate() {
        let from_parsed = match c.valid_from.as_deref() {
            Some(s) => match parse_iso_date_prefix(s) {
                Some(d) => Some(d),
                None => {
                    base_status[idx] = TemporalStatus::UnknownWindow;
                    continue;
                }
            },
            None => None,
        };
        let to_parsed = match c.valid_to.as_deref() {
            Some(s) => match parse_iso_date_prefix(s) {
                Some(d) => Some(d),
                None => {
                    base_status[idx] = TemporalStatus::UnknownWindow;
                    continue;
                }
            },
            None => None,
        };
        let observed_parsed = match c.observed_at.as_deref() {
            Some(s) => match parse_iso_date_prefix(s) {
                Some(d) => Some(d),
                None => {
                    base_status[idx] = TemporalStatus::UnknownWindow;
                    continue;
                }
            },
            None => None,
        };
        if let (Some(f), Some(t)) = (from_parsed, to_parsed)
            && f > t
        {
            base_status[idx] = TemporalStatus::UnknownWindow;
            continue;
        }
        if let Some(now) = valid_as_of {
            // Retrospective knowledge (`known_time` > `as_of`) cannot participate in an as-of
            // evaluation (`R14`/`AE14`).
            if let Some(obs) = observed_parsed
                && obs > now
            {
                base_status[idx] = TemporalStatus::NotYetKnown;
                continue;
            }
            if let Some(t) = to_parsed
                && t < now
            {
                base_status[idx] = TemporalStatus::Expired;
                continue;
            }
            if let Some(f) = from_parsed
                && f > now
            {
                base_status[idx] = TemporalStatus::NotYetValid;
                continue;
            }
        }
        if c.status
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("superseded"))
        {
            base_status[idx] = TemporalStatus::Superseded;
        }
    }

    // R14 point-in-time parity: if `as_of` is active and a claim is marked `status: superseded`
    // solely by superseding claims that were `NotYetKnown` as of `as_of`, keep it `Active` as of `as_of`.
    restore_future_superseded_claims(valid_as_of.is_some(), claims, &by_loc, &mut base_status);

    // Second pass: active supersession edges mark targets as Superseded, while tracking anomalies.
    let mut effective_status = base_status.clone();
    let mut supersedes_pairs: FxHashSet<(usize, usize)> = fx_hash_set();
    let mut conflicts: Vec<ContradictionItem> = Vec::new();
    let mut seen_conflict_ids: HashSet<String> = HashSet::new();

    for (src_idx, c) in claims.iter().enumerate() {
        // Retrospective claims observed strictly after `as_of` (`NotYetKnown`) cannot
        // participate in supersession, cycles, or missing-target anomalies as of `as_of` (B5).
        if base_status[src_idx] == TemporalStatus::NotYetKnown {
            continue;
        }
        for target in &c.supersedes {
            match by_loc.get(target).copied() {
                Some(dst_idx) => {
                    if base_status[dst_idx] == TemporalStatus::NotYetKnown {
                        continue;
                    }
                    supersedes_pairs.insert((src_idx, dst_idx));
                    if src_idx == dst_idx {
                        let cid = conflict_id(
                            ContradictionKind::SupersessionAnomaly,
                            std::slice::from_ref(&c.locator),
                            Some("self_supersede"),
                        );
                        if seen_conflict_ids.insert(cid.clone()) {
                            conflicts.push(ContradictionItem {
                                conflict_id: cid,
                                kind: ContradictionKind::SupersessionAnomaly,
                                severity: "warning".to_owned(),
                                claim_key: c.claim_key.clone(),
                                poles: vec![pole_of(c, effective_status[src_idx])],
                                unique_origins: 0,
                                origin_counts: BTreeMap::new(),
                                explanation: format!(
                                    "Claim '{}' declares self-supersession",
                                    c.locator.path
                                ),
                            });
                        }
                    } else if base_status[src_idx] == TemporalStatus::Active {
                        effective_status[dst_idx] = TemporalStatus::Superseded;
                    }
                }
                None => {
                    if base_status[src_idx] == TemporalStatus::Active {
                        let cid = conflict_id(
                            ContradictionKind::SupersessionAnomaly,
                            &[c.locator.clone(), target.clone()],
                            Some("missing_target"),
                        );
                        if seen_conflict_ids.insert(cid.clone()) {
                            conflicts.push(ContradictionItem {
                                conflict_id: cid,
                                kind: ContradictionKind::SupersessionAnomaly,
                                severity: "warning".to_owned(),
                                claim_key: c.claim_key.clone(),
                                poles: vec![pole_of(c, effective_status[src_idx])],
                                unique_origins: 0,
                                origin_counts: BTreeMap::new(),
                                explanation: format!(
                                    "Active claim '{}' supersedes missing target '{}/{}'",
                                    c.locator.path, target.repo, target.path
                                ),
                            });
                        }
                    }
                }
            }
        }
    }

    // Detect supersession cycles (A supersedes B and B supersedes A, or longer cycles).
    let cycle_nodes = find_supersession_cycles(claims.len(), &supersedes_pairs);
    for cyc in cycle_nodes {
        let locs: Vec<Locator> = cyc.iter().map(|&i| claims[i].locator.clone()).collect();
        let cid = conflict_id(
            ContradictionKind::SupersessionAnomaly,
            &locs,
            Some("supersession_cycle"),
        );
        if seen_conflict_ids.insert(cid.clone()) {
            let poles = cyc
                .iter()
                .map(|&i| pole_of(&claims[i], effective_status[i]))
                .collect();
            conflicts.push(ContradictionItem {
                conflict_id: cid,
                kind: ContradictionKind::SupersessionAnomaly,
                severity: "error".to_owned(),
                claim_key: None,
                poles,
                unique_origins: 0,
                origin_counts: BTreeMap::new(),
                explanation: format!(
                    "Cyclic supersedes chain across {} claims; cannot determine canonical successor",
                    cyc.len()
                ),
            });
        }
    }

    // Third pass: explicit `conflicts_with` edges (Polysingularity — preserve both poles).
    for (src_idx, c) in claims.iter().enumerate() {
        if effective_status[src_idx] != TemporalStatus::Active {
            continue;
        }
        for target in &c.conflicts_with {
            let Some(&dst_idx) = by_loc.get(target) else {
                continue;
            };
            if dst_idx == src_idx || effective_status[dst_idx] != TemporalStatus::Active {
                continue;
            }
            let (a, b) = if claims[src_idx].locator <= claims[dst_idx].locator {
                (src_idx, dst_idx)
            } else {
                (dst_idx, src_idx)
            };
            let cid = conflict_id(
                ContradictionKind::ExplicitConflict,
                &[claims[a].locator.clone(), claims[b].locator.clone()],
                None,
            );
            if seen_conflict_ids.insert(cid.clone()) {
                conflicts.push(ContradictionItem {
                    conflict_id: cid,
                    kind: ContradictionKind::ExplicitConflict,
                    severity: "error".to_owned(),
                    claim_key: claims[a]
                        .claim_key
                        .clone()
                        .or_else(|| claims[b].claim_key.clone()),
                    poles: vec![
                        pole_of(&claims[a], effective_status[a]),
                        pole_of(&claims[b], effective_status[b]),
                    ],
                    unique_origins: 0,
                    origin_counts: BTreeMap::new(),
                    explanation: format!(
                        "Active conflict between '{}' ({}) and '{}' ({}); both poles preserved",
                        claims[a].locator.path,
                        claims[a].polarity.as_str(),
                        claims[b].locator.path,
                        claims[b].polarity.as_str()
                    ),
                });
            }
        }
    }

    // Fourth pass: implicit polarity clashes on the same normalized `claim_key`.
    let mut by_key: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (idx, c) in claims.iter().enumerate() {
        if effective_status[idx] != TemporalStatus::Active {
            continue;
        }
        if let Some(key) = c.claim_key.as_deref() {
            let norm = key.trim().to_ascii_lowercase();
            if !norm.is_empty() {
                by_key.entry(norm).or_default().push(idx);
            }
        }
    }
    for (key, group) in &by_key {
        let positives: Vec<usize> = group
            .iter()
            .copied()
            .filter(|&i| claims[i].polarity == Polarity::Positive)
            .collect();
        let negatives: Vec<usize> = group
            .iter()
            .copied()
            .filter(|&i| claims[i].polarity == Polarity::Negative)
            .collect();
        for &pos_i in &positives {
            for &neg_i in &negatives {
                if supersedes_pairs.contains(&(pos_i, neg_i))
                    || supersedes_pairs.contains(&(neg_i, pos_i))
                {
                    continue;
                }
                let (a, b) = if claims[pos_i].locator <= claims[neg_i].locator {
                    (pos_i, neg_i)
                } else {
                    (neg_i, pos_i)
                };
                let cid = conflict_id(
                    ContradictionKind::ImplicitPolarityClash,
                    &[claims[a].locator.clone(), claims[b].locator.clone()],
                    Some(key),
                );
                if seen_conflict_ids.insert(cid.clone()) {
                    conflicts.push(ContradictionItem {
                        conflict_id: cid,
                        kind: ContradictionKind::ImplicitPolarityClash,
                        severity: "error".to_owned(),
                        claim_key: Some(key.clone()),
                        poles: vec![
                            pole_of(&claims[a], effective_status[a]),
                            pole_of(&claims[b], effective_status[b]),
                        ],
                        unique_origins: 0,
                        origin_counts: BTreeMap::new(),
                        explanation: format!(
                            "Opposing active claims on '{key}': '{}' ({}) vs '{}' ({}) without supersession",
                            claims[a].locator.path,
                            claims[a].polarity.as_str(),
                            claims[b].locator.path,
                            claims[b].polarity.as_str()
                        ),
                    });
                }
            }
        }
    }

    // Fifth pass: expired active claims (status explicitly says active, but valid_to < as_of).
    for (idx, c) in claims.iter().enumerate() {
        if effective_status[idx] == TemporalStatus::Expired
            && c.status
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case("active"))
        {
            let cid = conflict_id(
                ContradictionKind::ExpiredActiveClaim,
                std::slice::from_ref(&c.locator),
                c.valid_to.as_deref(),
            );
            if seen_conflict_ids.insert(cid.clone()) {
                conflicts.push(ContradictionItem {
                    conflict_id: cid,
                    kind: ContradictionKind::ExpiredActiveClaim,
                    severity: "warning".to_owned(),
                    claim_key: c.claim_key.clone(),
                    poles: vec![pole_of(c, effective_status[idx])],
                    unique_origins: 0,
                    origin_counts: BTreeMap::new(),
                    explanation: format!(
                        "Claim '{}' is still marked status=active past valid_to={} (as_of={})",
                        c.locator.path,
                        c.valid_to.as_deref().unwrap_or("?"),
                        valid_as_of.unwrap_or("?")
                    ),
                });
            }
        }
    }

    // Sixth pass: surface ambiguous `conflicts_with` / `supersedes` stem references explicitly
    // so contradiction poles are never silently lost (excluding retrospective `NotYetKnown` claims).
    for (idx, c) in claims.iter().enumerate() {
        if base_status[idx] == TemporalStatus::NotYetKnown {
            continue;
        }
        for amb in &c.ambiguous_references {
            let visible_cands: Vec<&Locator> = amb
                .candidates
                .iter()
                .filter(|cand| {
                    by_loc
                        .get(cand)
                        .is_none_or(|&ci| base_status[ci] != TemporalStatus::NotYetKnown)
                })
                .collect();
            if visible_cands.is_empty() {
                continue;
            }
            let mut key_locs = vec![c.locator.clone()];
            key_locs.extend(visible_cands.iter().map(|&l| l.clone()));
            let extra = format!("{}:{}", amb.field, amb.raw_target);
            let cid = conflict_id(
                ContradictionKind::AmbiguousReference,
                &key_locs,
                Some(&extra),
            );
            if seen_conflict_ids.insert(cid.clone()) {
                let mut poles = vec![pole_of(c, effective_status[idx])];
                for cand in &visible_cands {
                    if let Some(&cand_idx) = by_loc.get(cand) {
                        poles.push(pole_of(&claims[cand_idx], effective_status[cand_idx]));
                    }
                }
                let cand_list: Vec<String> = visible_cands
                    .iter()
                    .map(|l| format!("{}/{}", l.repo, l.path))
                    .collect();
                conflicts.push(ContradictionItem {
                    conflict_id: cid,
                    kind: ContradictionKind::AmbiguousReference,
                    severity: "warning".to_owned(),
                    claim_key: c.claim_key.clone(),
                    poles,
                    unique_origins: 0,
                    origin_counts: BTreeMap::new(),
                    explanation: format!(
                        "Ambiguous {} target '{}' in '{}' matches {} notes: [{}]; qualify by path to preserve contradiction poles",
                        amb.field,
                        amb.raw_target,
                        c.locator.path,
                        amb.candidates.len(),
                        cand_list.join(", ")
                    ),
                });
            }
        }
    }

    // Deterministic ordering: errors before warnings, then kind, then conflict_id.
    for item in &mut conflicts {
        let (unique_origins, origin_counts) = summarize_pole_origins(&item.poles);
        item.unique_origins = unique_origins;
        item.origin_counts = origin_counts;
    }
    conflicts.sort_by(|a, b| {
        let rank = |sev: &str| if sev == "error" { 0u8 } else { 1u8 };
        rank(&a.severity)
            .cmp(&rank(&b.severity))
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.conflict_id.cmp(&b.conflict_id))
    });

    let summary = build_temporal_summary(&effective_status, valid_as_of);

    let total_conflicts = conflicts.len();
    conflicts.truncate(limit.clamp(1, 200));

    ContradictionAuditReport {
        temporal_summary: summary,
        total_conflicts,
        conflicts,
    }
}

fn build_temporal_summary(
    effective_status: &[TemporalStatus],
    valid_as_of: Option<&str>,
) -> TemporalSummary {
    let mut summary = TemporalSummary {
        total_claims: effective_status.len(),
        active: 0,
        expired: 0,
        not_yet_valid: 0,
        not_yet_known: 0,
        superseded: 0,
        unknown_window: 0,
        as_of: valid_as_of.map(str::to_owned),
    };
    for st in effective_status {
        match st {
            TemporalStatus::Active => summary.active += 1,
            TemporalStatus::Expired => summary.expired += 1,
            TemporalStatus::NotYetValid => summary.not_yet_valid += 1,
            TemporalStatus::NotYetKnown => summary.not_yet_known += 1,
            TemporalStatus::Superseded => summary.superseded += 1,
            TemporalStatus::UnknownWindow => summary.unknown_window += 1,
        }
    }
    summary
}

/// Canonical provenance origin key for a claim pole (`AE14` ten-copy deduplication).
#[must_use]
pub fn canonical_pole_origin(pole: &ContradictionPole) -> String {
    if let Some(ref orig) = pole.origin {
        let norm = orig.trim().to_ascii_lowercase();
        if !norm.is_empty() {
            return norm;
        }
    }
    format!("content_sha256:{}", pole.sha256.trim().to_ascii_lowercase())
}

fn restore_future_superseded_claims(
    has_as_of: bool,
    claims: &[ClaimRecord],
    by_loc: &BTreeMap<&Locator, usize>,
    base_status: &mut [TemporalStatus],
) {
    if !has_as_of {
        return;
    }
    let (has_future, has_known) = collect_superseder_presence(claims, by_loc, base_status);
    for (idx, status) in base_status.iter_mut().enumerate() {
        let only_future = has_future[idx] && !has_known[idx];
        if *status == TemporalStatus::Superseded && only_future {
            *status = TemporalStatus::Active;
        }
    }
}

fn collect_superseder_presence(
    claims: &[ClaimRecord],
    by_loc: &BTreeMap<&Locator, usize>,
    base_status: &[TemporalStatus],
) -> (Vec<bool>, Vec<bool>) {
    let mut has_future = vec![false; claims.len()];
    let mut has_known = vec![false; claims.len()];
    let resolved_edges = claims.iter().enumerate().flat_map(|(src_idx, c)| {
        let src_status = base_status[src_idx];
        c.supersedes
            .iter()
            .filter_map(move |t| by_loc.get(t).map(|&dst| (src_status, dst)))
    });
    for (src_status, dst_idx) in resolved_edges {
        match src_status {
            TemporalStatus::NotYetKnown => has_future[dst_idx] = true,
            TemporalStatus::Active | TemporalStatus::Superseded => has_known[dst_idx] = true,
            _ => {}
        }
    }
    (has_future, has_known)
}

fn summarize_pole_origins(poles: &[ContradictionPole]) -> (usize, BTreeMap<String, usize>) {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for p in poles {
        *counts.entry(canonical_pole_origin(p)).or_insert(0) += 1;
    }
    (counts.len(), counts)
}

fn pole_of(c: &ClaimRecord, temporal_status: TemporalStatus) -> ContradictionPole {
    ContradictionPole {
        locator: c.locator.clone(),
        sha256: c.sha256.clone(),
        polarity: c.polarity,
        modality: c.modality,
        temporal_status,
        origin: c.origin.clone(),
        summary: c.summary.clone(),
    }
}

/// Deterministic iterative cycle detector over `supersedes` edges (SCCs of size >= 2).
fn find_supersession_cycles(n: usize, edges: &FxHashSet<(usize, usize)>) -> Vec<Vec<usize>> {
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for &(u, v) in edges {
        if u < n && v < n && u != v {
            adj[u].push(v);
        }
    }
    for list in &mut adj {
        list.sort_unstable();
        list.dedup();
    }

    // Iterative Tarjan SCC.
    let mut index = 0usize;
    let mut indices = vec![usize::MAX; n];
    let mut lowlink = vec![0usize; n];
    let mut on_stack = vec![false; n];
    let mut tarjan_stack: Vec<usize> = Vec::new();
    let mut call_stack: Vec<(usize, usize)> = Vec::new();
    let mut cycles: Vec<Vec<usize>> = Vec::new();

    for start in 0..n {
        if indices[start] != usize::MAX || adj[start].is_empty() {
            continue;
        }
        indices[start] = index;
        lowlink[start] = index;
        index += 1;
        tarjan_stack.push(start);
        on_stack[start] = true;
        call_stack.push((start, 0));

        while let Some((v, next_i)) = call_stack.last_mut() {
            let v_node = *v;
            if *next_i < adj[v_node].len() {
                let w = adj[v_node][*next_i];
                *next_i += 1;
                if indices[w] == usize::MAX {
                    indices[w] = index;
                    lowlink[w] = index;
                    index += 1;
                    tarjan_stack.push(w);
                    on_stack[w] = true;
                    call_stack.push((w, 0));
                } else if on_stack[w] {
                    lowlink[v_node] = lowlink[v_node].min(indices[w]);
                }
            } else {
                call_stack.pop();
                if let Some(&(parent, _)) = call_stack.last() {
                    lowlink[parent] = lowlink[parent].min(lowlink[v_node]);
                }
                if lowlink[v_node] == indices[v_node] {
                    let mut comp = Vec::new();
                    while let Some(w) = tarjan_stack.pop() {
                        on_stack[w] = false;
                        comp.push(w);
                        if w == v_node {
                            break;
                        }
                    }
                    if comp.len() >= 2 {
                        comp.sort_unstable();
                        cycles.push(comp);
                    }
                }
            }
        }
    }

    let mut unique: BTreeSet<Vec<usize>> = BTreeSet::new();
    for c in cycles {
        unique.insert(c);
    }
    unique.into_iter().collect()
}

/// Extract a [`ClaimRecord`] from generic key-value frontmatter fields (used by `tb-app`).
#[must_use]
pub fn is_claim_relevant(
    kind: Option<&str>,
    has_polarity: bool,
    has_valid_window: bool,
    has_supersedes_or_conflicts: bool,
) -> bool {
    let kind_is_claim = kind.is_some_and(|k| {
        matches!(
            k.to_ascii_lowercase().as_str(),
            "claim" | "decision" | "adr" | "hypothesis" | "fact" | "principle" | "rule"
        )
    });
    kind_is_claim || has_polarity || has_valid_window || has_supersedes_or_conflicts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loc(path: &str) -> Locator {
        Locator::new("vault", path).unwrap()
    }

    #[test]
    fn polysingularity_preserves_both_poles_for_explicit_and_implicit_clashes() {
        let claims = vec![
            ClaimRecord {
                locator: loc("claims/a.md"),
                sha256: "aaa".into(),
                kind: Some("claim".into()),
                status: Some("active".into()),
                claim_key: Some("use-wal-mode".into()),
                polarity: Polarity::Positive,
                modality: Modality::Decision,
                valid_from: Some("2026-01-01".into()),
                valid_to: Some("2026-12-31".into()),
                observed_at: None,
                origin: None,
                supersedes: vec![],
                conflicts_with: vec![],
                ambiguous_references: vec![],
                summary: Some("WAL improves read concurrency".into()),
            },
            ClaimRecord {
                locator: loc("claims/b.md"),
                sha256: "bbb".into(),
                kind: Some("claim".into()),
                status: Some("active".into()),
                claim_key: Some("use-wal-mode".into()),
                polarity: Polarity::Negative,
                modality: Modality::Decision,
                valid_from: Some("2026-02-01".into()),
                valid_to: None,
                observed_at: None,
                origin: None,
                supersedes: vec![],
                conflicts_with: vec![],
                ambiguous_references: vec![],
                summary: Some("WAL fails on NFS mounts".into()),
            },
            ClaimRecord {
                locator: loc("claims/c.md"),
                sha256: "ccc".into(),
                kind: Some("claim".into()),
                status: Some("active".into()),
                claim_key: Some("old-claim".into()),
                polarity: Polarity::Positive,
                modality: Modality::Fact,
                valid_from: Some("2025-01-01".into()),
                valid_to: Some("2025-12-31".into()),
                observed_at: None,
                origin: None,
                supersedes: vec![],
                conflicts_with: vec![],
                ambiguous_references: vec![],
                summary: Some("Expired fact still marked active".into()),
            },
        ];

        let report = audit_contradictions(&claims, Some("2026-06-01"), 50);
        assert_eq!(report.temporal_summary.active, 2);
        assert_eq!(report.temporal_summary.expired, 1);
        assert!(
            report.conflicts.iter().any(|c| {
                c.kind == ContradictionKind::ImplicitPolarityClash && c.poles.len() == 2
            })
        );
        assert!(report.conflicts.iter().any(|c| {
            c.kind == ContradictionKind::ExpiredActiveClaim
                && c.poles[0].locator.path == "claims/c.md"
        }));
    }

    #[test]
    fn supersession_resolves_polarity_clash_and_detects_cycles() {
        let resolved = vec![
            ClaimRecord {
                locator: loc("claims/v1.md"),
                sha256: "111".into(),
                kind: Some("decision".into()),
                status: Some("active".into()),
                claim_key: Some("storage".into()),
                polarity: Polarity::Positive,
                modality: Modality::Decision,
                valid_from: None,
                valid_to: None,
                observed_at: None,
                origin: None,
                supersedes: vec![],
                conflicts_with: vec![],
                ambiguous_references: vec![],
                summary: None,
            },
            ClaimRecord {
                locator: loc("claims/v2.md"),
                sha256: "222".into(),
                kind: Some("decision".into()),
                status: Some("active".into()),
                claim_key: Some("storage".into()),
                polarity: Polarity::Negative,
                modality: Modality::Decision,
                valid_from: None,
                valid_to: None,
                observed_at: None,
                origin: None,
                supersedes: vec![loc("claims/v1.md")],
                conflicts_with: vec![],
                ambiguous_references: vec![],
                summary: None,
            },
        ];
        let rep = audit_contradictions(&resolved, Some("2026-11-28"), 50);
        assert_eq!(rep.temporal_summary.superseded, 1);
        assert_eq!(rep.temporal_summary.active, 1);
        assert!(rep.conflicts.is_empty());

        // Cyclic supersession must be flagged.
        let mut cyclic = resolved;
        cyclic[0].supersedes.push(loc("claims/v2.md"));
        let cyc_rep = audit_contradictions(&cyclic, Some("2026-11-28"), 50);
        assert!(
            cyc_rep
                .conflicts
                .iter()
                .any(|c| c.kind == ContradictionKind::SupersessionAnomaly)
        );
    }

    #[test]
    fn conflict_id_is_order_independent_and_collision_free() {
        let a = Locator::new("r1", "a/b.md").unwrap();
        let b = Locator::new("r2", "c.md").unwrap();
        let id1 = conflict_id(
            ContradictionKind::ExplicitConflict,
            &[a.clone(), b.clone()],
            None,
        );
        let id2 = conflict_id(ContradictionKind::ExplicitConflict, &[b, a], None);
        assert_eq!(id1, id2);
        assert!(id1.starts_with("c_"));
    }

    #[test]
    fn observed_at_blocks_retrospective_claims_and_deduplicates_ten_copy_origins() {
        let claims = vec![
            ClaimRecord {
                locator: loc("claims/old.md"),
                sha256: "aaa".into(),
                kind: Some("claim".into()),
                status: Some("active".into()),
                claim_key: Some("deploy-window".into()),
                polarity: Polarity::Positive,
                modality: Modality::Fact,
                valid_from: Some("2026-01-01".into()),
                valid_to: None,
                observed_at: Some("2026-01-05".into()),
                origin: Some("sensor-alpha".into()),
                supersedes: vec![],
                conflicts_with: vec![],
                ambiguous_references: vec![],
                summary: None,
            },
            ClaimRecord {
                locator: loc("claims/retro.md"),
                sha256: "bbb".into(),
                kind: Some("claim".into()),
                status: Some("active".into()),
                claim_key: Some("deploy-window".into()),
                polarity: Polarity::Negative,
                modality: Modality::Fact,
                valid_from: Some("2026-01-01".into()),
                valid_to: None,
                observed_at: Some("2026-06-01".into()),
                origin: Some("sensor-alpha".into()),
                supersedes: vec![loc("claims/old.md")],
                conflicts_with: vec![],
                ambiguous_references: vec![],
                summary: None,
            },
            ClaimRecord {
                locator: loc("claims/bad-obs.md"),
                sha256: "ccc".into(),
                kind: Some("claim".into()),
                status: Some("active".into()),
                claim_key: None,
                polarity: Polarity::Neutral,
                modality: Modality::Fact,
                valid_from: None,
                valid_to: None,
                observed_at: Some("not-a-date".into()),
                origin: None,
                supersedes: vec![],
                conflicts_with: vec![],
                ambiguous_references: vec![],
                summary: None,
            },
        ];

        // As of 2026-03-01: retro.md is NotYetKnown and must NOT supersede old.md!
        let early = audit_contradictions(&claims, Some("2026-03-01"), 50);
        assert_eq!(early.temporal_summary.active, 1);
        assert_eq!(early.temporal_summary.not_yet_known, 1);
        assert_eq!(early.temporal_summary.unknown_window, 1);
        assert_eq!(early.temporal_summary.superseded, 0);

        // As of 2026-07-01: retro.md is known and supersedes old.md.
        let late = audit_contradictions(&claims, Some("2026-07-01"), 50);
        assert_eq!(late.temporal_summary.active, 1);
        assert_eq!(late.temporal_summary.superseded, 1);
        assert_eq!(late.temporal_summary.not_yet_known, 0);

        // Ten-copy origin dedup: two opposing claims sharing the exact same origin report unique_origins == 1.
        let mut same_origin = vec![claims[0].clone(), claims[1].clone()];
        same_origin[1].supersedes.clear();
        let clash = audit_contradictions(&same_origin, Some("2026-07-01"), 50);
        assert_eq!(clash.conflicts.len(), 1);
        assert_eq!(clash.conflicts[0].unique_origins, 1);
        assert_eq!(
            clash.conflicts[0].origin_counts.get("sensor-alpha"),
            Some(&2)
        );

        // B5/B4 regression: NotYetKnown claims must NOT participate in cycles, supersession, or ambiguity,
        // and trailing garbage or signed non-digit date components (`+1`) on ISO dates must be rejected.
        assert!(parse_iso_date_prefix("2026-03-01garbage").is_none());
        assert!(parse_iso_date_prefix("2026-+1-+1").is_none());
        assert!(parse_iso_date_prefix("+202-01-01").is_none());
        assert!(parse_iso_date_prefix("2026-01-+5").is_none());
        assert_eq!(
            parse_iso_date_prefix("2026-03-01T12:00:00Z"),
            Some("2026-03-01")
        );
        let mut future_cycle = vec![claims[0].clone(), claims[1].clone()];
        future_cycle[0].supersedes = vec![loc("claims/retro.md")];
        future_cycle[1].supersedes = vec![loc("claims/old.md")];
        let as_of_early = audit_contradictions(&future_cycle, Some("2026-03-01"), 50);
        assert_eq!(as_of_early.temporal_summary.not_yet_known, 1);
        assert_eq!(as_of_early.temporal_summary.superseded, 0);
        assert!(
            as_of_early.conflicts.is_empty(),
            "NotYetKnown claim must not trigger cycles or overwrite NotYetKnown status: {:?}",
            as_of_early.conflicts
        );
    }

    #[test]
    fn w48a_restore_future_superseded_distinguishes_future_not_yet_valid_and_known_active() {
        let mk = |path: &str, status: &str, obs: &str, vf: Option<&str>, sup: Vec<Locator>| {
            ClaimRecord {
                locator: loc(path),
                sha256: path.to_owned(),
                kind: Some("decision".into()),
                status: Some(status.into()),
                claim_key: Some("auth-mode".into()),
                polarity: Polarity::Positive,
                modality: Modality::Fact,
                valid_from: vf.map(str::to_owned),
                valid_to: None,
                observed_at: Some(obs.into()),
                origin: None,
                supersedes: sup,
                conflicts_with: vec![],
                ambiguous_references: vec![],
                summary: None,
            }
        };
        let old = mk("decisions/v1.md", "superseded", "2026-01-10", None, vec![]);
        let future_sup = mk(
            "decisions/v2.md",
            "accepted",
            "2026-06-15",
            None,
            vec![loc("decisions/v1.md")],
        );
        let not_yet_valid_sup = mk(
            "decisions/v2-scheduled.md",
            "accepted",
            "2026-02-01",
            Some("2026-05-01"),
            vec![loc("decisions/v1.md")],
        );
        // Future + NotYetValid superseders must NOT block restoration of v1 as of 2026-03-01.
        let r_restored = audit_contradictions(
            &[old.clone(), future_sup.clone(), not_yet_valid_sup],
            Some("2026-03-01"),
            25,
        );
        assert_eq!(r_restored.temporal_summary.active, 1);
        assert_eq!(r_restored.temporal_summary.superseded, 0);

        // Once a known active superseder exists as of 2026-03-01, v1 stays Superseded.
        let known_active = mk(
            "decisions/v1b.md",
            "accepted",
            "2026-02-15",
            Some("2026-02-15"),
            vec![loc("decisions/v1.md")],
        );
        let r_sup = audit_contradictions(&[old, future_sup, known_active], Some("2026-03-01"), 25);
        assert_eq!(r_sup.temporal_summary.active, 1);
        assert_eq!(r_sup.temporal_summary.superseded, 1);
    }
}
