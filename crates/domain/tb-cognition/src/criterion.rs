//! Pure-domain Deterministic Criterion Assessor (`D04`, `U4`/`R4`/`R7`/`R8`/`R26`/`AE4`/`AE7`/`AE26`,
//! 0 I/O, Miri-clean).
//!
//! Evaluates a caller-supplied typed [`CriterionSpec`] (1–8 OR alternatives, each an AND of 1–8
//! `require`/`exclude` atoms with optional numeric `quantity: {value, unit, comparator}` checks)
//! against served evidence fragments without guessing semantic entailment.
//!
//! Core honesty invariants:
//! - An `exclude` atom matching a fragment is counterevidence and marks its alternative
//!   `Contradicted` even when the bundle is bounded/truncated.
//! - If ALL alternatives are `Contradicted`, sufficiency is `Insufficient`.
//! - Otherwise, if the bundle is bounded/truncated (`bundle_truncated = true`), sufficiency MUST
//!   remain `Unknown` (a truncated excerpt can never silently certify `Sufficient`, nor declare
//!   `Insufficient` merely because a required phrase was cut off).
//! - Without a caller-supplied criterion, no sufficiency claim is inferred from fragment count.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const CRITERION_SCHEMA_VERSION: &str = "2brain.criterion/v1";
pub const MAX_CRITERION_ALTERNATIVES: usize = 8;
pub const MAX_ATOMS_PER_ALTERNATIVE: usize = 8;
pub const MAX_ID_LEN: usize = 128;
pub const MAX_TEXT_LEN: usize = 256;
pub const MAX_UNIT_LEN: usize = 32;

/// Effect of an atom inside a conjunctive alternative (`require` = must be supported,
/// `exclude` = matching fragment acts as counterevidence contradicting the alternative).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AtomEffect {
    #[default]
    Require,
    Exclude,
}

impl AtomEffect {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Require => "require",
            Self::Exclude => "exclude",
        }
    }
}

/// Numeric comparison operator for [`QuantityConstraint`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuantityComparator {
    Eq,
    Lt,
    Lte,
    Gt,
    Gte,
}

impl QuantityComparator {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Eq => "eq",
            Self::Lt => "lt",
            Self::Lte => "lte",
            Self::Gt => "gt",
            Self::Gte => "gte",
        }
    }

    #[must_use]
    pub fn matches(self, observed: f64, target: f64) -> bool {
        if !observed.is_finite() || !target.is_finite() {
            return false;
        }
        match self {
            Self::Eq => (observed - target).abs() <= 1e-9 * target.abs().max(1.0),
            Self::Lt => observed < target,
            Self::Lte => observed <= target,
            Self::Gt => observed > target,
            Self::Gte => observed >= target,
        }
    }
}

/// Exact-unit numeric measurement constraint checked within the same served fragment.
///
/// Performs no implicit unit conversion or alias rewriting (Issue #7 R26/AE26: unknown units
/// never silently satisfy a criterion).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuantityConstraint {
    pub value: f64,
    pub unit: String,
    pub comparator: QuantityComparator,
}

/// One conjunctive atom inside a [`CriterionAlternative`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CriterionAtom {
    pub id: String,
    pub text: String,
    #[serde(default)]
    pub effect: AtomEffect,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quantity: Option<QuantityConstraint>,
}

/// One disjunctive alternative (AND of its atoms) inside a [`CriterionSpec`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CriterionAlternative {
    pub id: String,
    pub atoms: Vec<CriterionAtom>,
}

/// Caller-supplied versioned task criterion (`D04`/`R7`/`R26`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CriterionSpec {
    pub id: String,
    pub revision: String,
    pub alternatives: Vec<CriterionAlternative>,
}

/// Borrowed fragment view passed to [`evaluate_criterion`].
#[derive(Copy, Clone, Debug)]
pub struct CriterionFragment<'a> {
    pub repo: &'a str,
    pub path: &'a str,
    pub sha256: &'a str,
    pub text: &'a str,
}

/// Sufficiency verdict across all disjunctive alternatives (`CV2`/`R7`).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SufficiencyVerdict {
    Sufficient,
    Insufficient,
    Unknown,
}

/// Evaluation status of a single alternative.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlternativeStatus {
    Satisfied,
    Incomplete,
    Contradicted,
    Unknown,
}

/// Evaluation status of a single atom.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AtomStatus {
    Supported,
    Missing,
    Clear,
    Contradicted,
}

/// Evidence binding an atom match (or counterevidence) to an exact served fragment revision.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AtomEvidence {
    pub repo: String,
    pub path: String,
    pub sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_unit: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AtomAssessment {
    pub id: String,
    pub effect: AtomEffect,
    pub status: AtomStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantity: Option<QuantityConstraint>,
    pub evidence: Vec<AtomEvidence>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AlternativeAssessment {
    pub id: String,
    pub status: AlternativeStatus,
    pub missing_atoms: Vec<String>,
    pub contradicted_atoms: Vec<String>,
    pub atoms: Vec<AtomAssessment>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CriterionAssessment {
    pub version: String,
    pub id: String,
    pub revision: String,
    pub criterion_sha256: String,
    pub method: String,
    pub sufficiency: SufficiencyVerdict,
    pub satisfied: bool,
    pub bundle_truncated: bool,
    pub satisfied_alternatives: Vec<String>,
    pub alternatives: Vec<AlternativeAssessment>,
}

impl CriterionSpec {
    /// Fail-closed structural validation executed BEFORE any snapshot/engine read.
    pub fn validate(&self) -> Result<(), String> {
        if self.id.len() > MAX_ID_LEN || self.id.trim().is_empty() {
            return Err(format!(
                "criterion 'id' must be 1..={MAX_ID_LEN} non-empty characters"
            ));
        }
        if self.revision.len() > MAX_ID_LEN || self.revision.trim().is_empty() {
            return Err(format!(
                "criterion 'revision' must be 1..={MAX_ID_LEN} non-empty characters"
            ));
        }
        if self.alternatives.is_empty() || self.alternatives.len() > MAX_CRITERION_ALTERNATIVES {
            return Err(format!(
                "criterion 'alternatives' must contain 1..={MAX_CRITERION_ALTERNATIVES} items (got {})",
                self.alternatives.len()
            ));
        }
        let mut seen_alts = BTreeSet::new();
        for (alt_idx, alt) in self.alternatives.iter().enumerate() {
            let alt_id = alt.id.trim();
            if alt.id.len() > MAX_ID_LEN || alt_id.is_empty() {
                return Err(format!(
                    "criterion.alternatives[{alt_idx}].id must be 1..={MAX_ID_LEN} non-empty characters"
                ));
            }
            if !seen_alts.insert(alt_id) {
                return Err(format!("duplicate criterion alternative id '{alt_id}'"));
            }
            if alt.atoms.is_empty() || alt.atoms.len() > MAX_ATOMS_PER_ALTERNATIVE {
                return Err(format!(
                    "criterion alternative '{alt_id}' must contain 1..={MAX_ATOMS_PER_ALTERNATIVE} atoms (got {})",
                    alt.atoms.len()
                ));
            }
            let mut seen_atoms = BTreeSet::new();
            for (atom_idx, atom) in alt.atoms.iter().enumerate() {
                let atom_id = atom.id.trim();
                if atom.id.len() > MAX_ID_LEN || atom_id.is_empty() {
                    return Err(format!(
                        "criterion alternative '{alt_id}' atom[{atom_idx}].id must be 1..={MAX_ID_LEN} non-empty characters"
                    ));
                }
                if !seen_atoms.insert(atom_id) {
                    return Err(format!(
                        "duplicate atom id '{atom_id}' in criterion alternative '{alt_id}'"
                    ));
                }
                if atom.text.len() > MAX_TEXT_LEN || atom.text.trim().is_empty() {
                    return Err(format!(
                        "criterion atom '{atom_id}' text must be 1..={MAX_TEXT_LEN} non-empty characters"
                    ));
                }
                if let Some(ref q) = atom.quantity {
                    if !q.value.is_finite() {
                        return Err(format!(
                            "criterion atom '{atom_id}' quantity.value must be finite"
                        ));
                    }
                    let unit = q.unit.trim();
                    if q.unit.len() > MAX_UNIT_LEN
                        || unit.is_empty()
                        || !unit.chars().all(is_unit_char)
                    {
                        return Err(format!(
                            "criterion atom '{atom_id}' quantity.unit must be 1..={MAX_UNIT_LEN} valid unit characters"
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// Deterministic length-prefixed SHA-256 digest of the normalized criterion specification.
    ///
    /// Explicit `effect: "require"` and omitted default `effect` hash identically, and
    /// `-0.0` is canonicalized to `+0.0`.
    #[must_use]
    pub fn canonical_sha256(&self) -> String {
        let mut h = Sha256::new();
        h.update(b"2brain.criterion-spec/v1\0");
        hash_str(&mut h, self.id.trim());
        hash_str(&mut h, self.revision.trim());
        h.update((self.alternatives.len() as u64).to_le_bytes());
        for alt in &self.alternatives {
            hash_str(&mut h, alt.id.trim());
            h.update((alt.atoms.len() as u64).to_le_bytes());
            for atom in &alt.atoms {
                hash_str(&mut h, atom.id.trim());
                hash_str(&mut h, atom.text.trim());
                hash_str(&mut h, atom.effect.as_str());
                match &atom.quantity {
                    None => h.update([0u8]),
                    Some(q) => {
                        h.update([1u8]);
                        let v = if q.value == 0.0 { 0.0 } else { q.value };
                        h.update(v.to_bits().to_le_bytes());
                        hash_str(&mut h, &q.unit.trim().to_lowercase());
                        hash_str(&mut h, q.comparator.as_str());
                    }
                }
            }
        }
        let digest = h.finalize();
        let mut hex = String::with_capacity(64);
        for b in digest {
            let _ = write!(&mut hex, "{b:02x}");
        }
        hex
    }
}

/// Evaluate a validated [`CriterionSpec`] against served evidence fragments (`D04`/`R7`/`R26`).
pub fn evaluate_criterion(
    spec: &CriterionSpec,
    fragments: &[CriterionFragment<'_>],
    bundle_truncated: bool,
) -> Result<CriterionAssessment, String> {
    spec.validate()?;
    let criterion_sha256 = spec.canonical_sha256();
    let lower_texts: Vec<String> = fragments.iter().map(|f| f.text.to_lowercase()).collect();

    let mut alt_assessments = Vec::with_capacity(spec.alternatives.len());
    let mut satisfied_alternatives = Vec::new();
    let mut all_contradicted = true;

    for alt in &spec.alternatives {
        let mut atom_assessments = Vec::with_capacity(alt.atoms.len());
        let mut missing_atoms = Vec::new();
        let mut contradicted_atoms = Vec::new();

        for atom in &alt.atoms {
            let needle = atom.text.trim().to_lowercase();
            let mut evidence = Vec::new();

            for (frag, lower) in fragments.iter().zip(&lower_texts) {
                if !lower.contains(&needle) {
                    continue;
                }
                match &atom.quantity {
                    None => {
                        evidence.push(AtomEvidence {
                            repo: frag.repo.to_owned(),
                            path: frag.path.to_owned(),
                            sha256: frag.sha256.to_owned(),
                            observed_value: None,
                            observed_unit: None,
                        });
                    }
                    Some(q) => {
                        if let Some((obs_val, obs_unit)) = find_matching_quantity(frag.text, q) {
                            evidence.push(AtomEvidence {
                                repo: frag.repo.to_owned(),
                                path: frag.path.to_owned(),
                                sha256: frag.sha256.to_owned(),
                                observed_value: Some(obs_val),
                                observed_unit: Some(obs_unit),
                            });
                        }
                    }
                }
            }

            let status = match atom.effect {
                AtomEffect::Require => {
                    if evidence.is_empty() {
                        missing_atoms.push(atom.id.trim().to_owned());
                        AtomStatus::Missing
                    } else {
                        AtomStatus::Supported
                    }
                }
                AtomEffect::Exclude => {
                    if evidence.is_empty() {
                        AtomStatus::Clear
                    } else {
                        contradicted_atoms.push(atom.id.trim().to_owned());
                        AtomStatus::Contradicted
                    }
                }
            };

            atom_assessments.push(AtomAssessment {
                id: atom.id.trim().to_owned(),
                effect: atom.effect,
                status,
                quantity: atom.quantity.as_ref().map(|q| QuantityConstraint {
                    value: if q.value == 0.0 { 0.0 } else { q.value },
                    unit: q.unit.trim().to_owned(),
                    comparator: q.comparator,
                }),
                evidence,
            });
        }

        let alt_status = if !contradicted_atoms.is_empty() {
            AlternativeStatus::Contradicted
        } else if bundle_truncated {
            all_contradicted = false;
            AlternativeStatus::Unknown
        } else if missing_atoms.is_empty() {
            all_contradicted = false;
            satisfied_alternatives.push(alt.id.trim().to_owned());
            AlternativeStatus::Satisfied
        } else {
            all_contradicted = false;
            AlternativeStatus::Incomplete
        };

        alt_assessments.push(AlternativeAssessment {
            id: alt.id.trim().to_owned(),
            status: alt_status,
            missing_atoms,
            contradicted_atoms,
            atoms: atom_assessments,
        });
    }

    let sufficiency = if all_contradicted {
        SufficiencyVerdict::Insufficient
    } else if bundle_truncated {
        SufficiencyVerdict::Unknown
    } else if !satisfied_alternatives.is_empty() {
        SufficiencyVerdict::Sufficient
    } else {
        SufficiencyVerdict::Insufficient
    };

    Ok(CriterionAssessment {
        version: CRITERION_SCHEMA_VERSION.to_owned(),
        id: spec.id.trim().to_owned(),
        revision: spec.revision.trim().to_owned(),
        criterion_sha256,
        method: "deterministic_phrases".to_owned(),
        sufficiency,
        satisfied: sufficiency == SufficiencyVerdict::Sufficient,
        bundle_truncated,
        satisfied_alternatives,
        alternatives: alt_assessments,
    })
}

fn is_unit_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '%' | '/' | '-' | '_' | '°' | 'µ' | 'μ')
}

/// Scan `text` for a `<number> <unit>` (or `<number><unit>`) token where the unit matches
/// `constraint.unit` case-insensitively on a token boundary and the numeric value satisfies
/// `constraint.comparator`.
///
/// Comma-grouped numbers (`10,000 ms`, `1,500 ms`) and comma decimals (`10,5 ms`) are rejected
/// rather than split into misleading trailing fragments (`000 ms` -> `0.0 ms`, Rule #34).
fn find_matching_quantity(text: &str, constraint: &QuantityConstraint) -> Option<(f64, String)> {
    let target_unit = constraint.unit.trim().to_lowercase();
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        // Require a non-alphanumeric boundary before the start of a number so tokens like `v2ms`,
        // `sha256`, or comma-grouped numbers (`10,000 ms` / `10,5 ms`) do not spuriously parse
        // embedded or trailing digit groups.
        let prev_ok = i == 0 || {
            let prefix = &text[..i];
            let prev = prefix.chars().next_back()?;
            let comma_after_digit = prev == ','
                && prefix[..prefix.len() - prev.len_utf8()]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_ascii_digit());
            !prev.is_alphanumeric() && prev != '_' && prev != '.' && !comma_after_digit
        };
        if !prev_ok {
            let ch_len = text[i..].chars().next()?.len_utf8();
            i += ch_len;
            continue;
        }

        let num_start = i;
        let mut j = i;
        if j < len && (bytes[j] == b'+' || bytes[j] == b'-') {
            j += 1;
        }
        let digit_start = j;
        while j < len && bytes[j].is_ascii_digit() {
            j += 1;
        }
        let mut saw_dot = false;
        if j < len && bytes[j] == b'.' && j + 1 < len && bytes[j + 1].is_ascii_digit() {
            saw_dot = true;
            j += 1;
            while j < len && bytes[j].is_ascii_digit() {
                j += 1;
            }
        }
        let has_digits = j > digit_start && (!saw_dot || digit_start < j - 1);
        if !has_digits {
            let ch_len = text[i..].chars().next()?.len_utf8();
            i += ch_len;
            continue;
        }
        // Reject numbers followed immediately by `,` + digit (comma-grouped or European decimals).
        if j + 1 < len && bytes[j] == b',' && bytes[j + 1].is_ascii_digit() {
            i = j + 1;
            continue;
        }
        let num_slice = &text[num_start..j];

        // Optional horizontal whitespace between number and unit (never cross newlines).
        let mut u_start = j;
        while u_start < len && matches!(bytes[u_start], b' ' | b'\t') {
            u_start += 1;
        }
        // Scan unit token up to whitespace or delimiter.
        let mut u_end = u_start;
        for ch in text[u_start..].chars() {
            if is_unit_char(ch) {
                u_end += ch.len_utf8();
            } else {
                break;
            }
        }
        if u_end > u_start {
            let raw_unit = &text[u_start..u_end];
            if raw_unit.to_lowercase() == target_unit
                && let Ok(val) = num_slice.parse::<f64>()
                && constraint.comparator.matches(val, constraint.value)
            {
                return Some((val, raw_unit.to_owned()));
            }
        }
        i = j;
    }
    None
}

fn hash_str(h: &mut Sha256, s: &str) {
    h.update((s.len() as u64).to_le_bytes());
    h.update(s.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frag<'a>(path: &'a str, text: &'a str) -> CriterionFragment<'a> {
        CriterionFragment {
            repo: "vault",
            path,
            sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            text,
        }
    }

    #[test]
    fn criterion_evaluates_and_or_require_exclude_and_quantity() {
        let spec = CriterionSpec {
            id: "deploy-rule".into(),
            revision: "r1".into(),
            alternatives: vec![
                CriterionAlternative {
                    id: "normal-path".into(),
                    atoms: vec![
                        CriterionAtom {
                            id: "rule".into(),
                            text: "requires two approvals".into(),
                            effect: AtomEffect::Require,
                            quantity: None,
                        },
                        CriterionAtom {
                            id: "no-hotfix".into(),
                            text: "emergency hotfix".into(),
                            effect: AtomEffect::Exclude,
                            quantity: None,
                        },
                    ],
                },
                CriterionAlternative {
                    id: "hotfix-path".into(),
                    atoms: vec![CriterionAtom {
                        id: "hotfix".into(),
                        text: "emergency hotfix".into(),
                        effect: AtomEffect::Require,
                        quantity: Some(QuantityConstraint {
                            value: 15.0,
                            unit: "min".into(),
                            comparator: QuantityComparator::Lte,
                        }),
                    }],
                },
            ],
        };

        // 1. Only rule + hotfix exception (10 min <= 15 min) -> normal-path contradicted, hotfix-path satisfied!
        let frags = [
            frag("rule.md", "Production deploy requires two approvals."),
            frag(
                "exception.md",
                "An emergency hotfix bypasses within 10 min.",
            ),
        ];
        let res = evaluate_criterion(&spec, &frags, false).unwrap();
        assert_eq!(res.sufficiency, SufficiencyVerdict::Sufficient);
        assert!(res.satisfied);
        assert_eq!(res.alternatives[0].status, AlternativeStatus::Contradicted);
        assert_eq!(res.alternatives[1].status, AlternativeStatus::Satisfied);
        assert_eq!(res.satisfied_alternatives, vec!["hotfix-path"]);
        assert_eq!(
            res.alternatives[1].atoms[0].evidence[0].observed_value,
            Some(10.0)
        );
        assert_eq!(
            res.alternatives[1].atoms[0].evidence[0]
                .observed_unit
                .as_deref(),
            Some("min")
        );

        // 2. Wrong unit ("hours" vs "min") must NOT silently satisfy the criterion (AE26).
        let wrong_unit = [
            frag("rule.md", "Production deploy requires two approvals."),
            frag(
                "exception.md",
                "An emergency hotfix bypasses within 10 hours.",
            ),
        ];
        let res_bad = evaluate_criterion(&spec, &wrong_unit, false).unwrap();
        assert_eq!(res_bad.sufficiency, SufficiencyVerdict::Insufficient);
        assert!(!res_bad.satisfied);

        // 3. Bounded/truncated bundle cannot claim Sufficient even if all visible atoms match!
        let res_trunc = evaluate_criterion(&spec, &frags, true).unwrap();
        assert_eq!(res_trunc.sufficiency, SufficiencyVerdict::Unknown);
        assert!(!res_trunc.satisfied);
        assert_eq!(
            res_trunc.alternatives[0].status,
            AlternativeStatus::Contradicted
        );
        assert_eq!(res_trunc.alternatives[1].status, AlternativeStatus::Unknown);
    }

    #[test]
    fn all_contradicted_is_insufficient_even_when_truncated() {
        let spec = CriterionSpec {
            id: "no-secrets".into(),
            revision: "r1".into(),
            alternatives: vec![CriterionAlternative {
                id: "clean".into(),
                atoms: vec![CriterionAtom {
                    id: "no-prod-key".into(),
                    text: "prod_secret_key".into(),
                    effect: AtomEffect::Exclude,
                    quantity: None,
                }],
            }],
        };
        let frags = [frag("leak.md", "contains prod_secret_key in body")];
        let res = evaluate_criterion(&spec, &frags, true).unwrap();
        assert_eq!(res.sufficiency, SufficiencyVerdict::Insufficient);
        assert!(!res.satisfied);
        assert_eq!(res.alternatives[0].status, AlternativeStatus::Contradicted);
    }

    #[test]
    fn validation_rejects_empty_nonfinite_and_duplicate_ids_and_canonicalizes_hash() {
        let bad_nan = CriterionSpec {
            id: "c1".into(),
            revision: "r1".into(),
            alternatives: vec![CriterionAlternative {
                id: "a1".into(),
                atoms: vec![CriterionAtom {
                    id: "x".into(),
                    text: "latency".into(),
                    effect: AtomEffect::Require,
                    quantity: Some(QuantityConstraint {
                        value: f64::NAN,
                        unit: "ms".into(),
                        comparator: QuantityComparator::Lt,
                    }),
                }],
            }],
        };
        assert!(bad_nan.validate().is_err());

        // -0.0 and +0.0 hash identically; case-insensitive unit hashes identically.
        let mut s1 = bad_nan.clone();
        s1.alternatives[0].atoms[0].quantity.as_mut().unwrap().value = -0.0;
        let mut s2 = s1.clone();
        s2.alternatives[0].atoms[0].quantity.as_mut().unwrap().value = 0.0;
        s2.alternatives[0].atoms[0].quantity.as_mut().unwrap().unit = "MS".into();
        assert_eq!(s1.canonical_sha256(), s2.canonical_sha256());

        // Word-boundary unit check: "10msft" must not match unit "ms".
        let q = QuantityConstraint {
            value: 10.0,
            unit: "ms".into(),
            comparator: QuantityComparator::Eq,
        };
        assert!(find_matching_quantity("ticker 10msft", &q).is_none());
        assert!(find_matching_quantity("sha256ms", &q).is_none());
        assert_eq!(
            find_matching_quantity("p99 is 10ms on CPU", &q),
            Some((10.0, "ms".into()))
        );

        // B1 regression: comma-grouped numbers and comma decimals must NEVER split into "000 ms" / "5 ms".
        let q_lte = QuantityConstraint {
            value: 15.0,
            unit: "ms".into(),
            comparator: QuantityComparator::Lte,
        };
        assert!(find_matching_quantity("timeout is 10,000 ms", &q_lte).is_none());
        assert!(find_matching_quantity("timeout is 1,005 ms", &q_lte).is_none());
        assert!(find_matching_quantity("latency is 10,5 ms", &q_lte).is_none());
        // Comma separating prose clauses before an independent number still works!
        assert_eq!(
            find_matching_quantity("on fast path, 10 ms budget", &q_lte),
            Some((10.0, "ms".into()))
        );
    }
}
