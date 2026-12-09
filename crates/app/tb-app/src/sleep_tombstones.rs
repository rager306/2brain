//! Single-SSOT Negative Memory routing (`review-decisions.jsonl`) and external
//! delta-signature tombstone port (`sleep-tombstones.jsonl`, `ADR-0015` / `spec/04` C4).
//!
//! Pure 0-I/O application contracts:
//! - Rejections anchored to a vault note / actualization item MUST go to
//!   `WorkspaceStore::record_review_decision` (`review-decisions.jsonl`) via
//!   [`build_sleep_r12_review_decision`].
//! - Unpromoted external signal rejections (no vault `Locator`) use [`SleepTombstoneStorePort`]
//!   keyed strictly by [`SleepTombstoneKey`] (citation, normalized text SHA-256, or error signature).

use serde::{Deserialize, Serialize};
use tb_contracts::Locator;

use crate::{AppError, ReviewDecision};

/// Schema identifier for persisted delta-signature tombstone records.
pub const SLEEP_TOMBSTONE_SCHEMA_VERSION: &str = "2brain.sleep-tombstone/v1";
/// Maximum bounded number of delta-signature tombstones retained per member (`spec/04` §4.4).
pub const MAX_SLEEP_TOMBSTONES: usize = 2_000;
const MAX_TOMBSTONE_FIELD_BYTES: usize = 512;

fn validate_clean_field(label: &str, raw: &str, max_bytes: usize) -> Result<(), String> {
    if raw.is_empty() || raw.len() > max_bytes {
        return Err(format!("{label} must be 1..={max_bytes} bytes"));
    }
    if raw.trim() != raw {
        return Err(format!("{label} must not have leading/trailing whitespace"));
    }
    if raw.bytes().any(|b| b.is_ascii_control()) {
        return Err(format!("{label} must not contain control characters"));
    }
    Ok(())
}

fn is_lower_hex_64(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Key identifying an unpromoted external sleep signal (never a vault `Locator`).
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SleepTombstoneKey {
    /// Transcript step citation `<cid>:<step>`.
    Citation { citation: String },
    /// 64 lowercase hex SHA-256 of normalized unpromoted evidence text.
    NormalizedTextSha256 { sha256: String },
    /// Canonical normalized error signature from `2brain extract error-fixes`.
    ErrorSignature { error_signature: String },
}

impl SleepTombstoneKey {
    /// Validate key structure fail-closed on raw (untrimmed) strings.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Citation { citation } => {
                validate_clean_field(
                    "citation tombstone key",
                    citation,
                    MAX_TOMBSTONE_FIELD_BYTES,
                )?;
                let Some((cid, step)) = citation.split_once(':') else {
                    return Err("citation tombstone key must have '<cid>:<step>' format".into());
                };
                if cid.is_empty() || step.is_empty() {
                    return Err("citation tombstone key must have non-empty cid and step".into());
                }
                Ok(())
            }
            Self::NormalizedTextSha256 { sha256 } => {
                if !is_lower_hex_64(sha256) {
                    return Err(format!(
                        "invalid normalized_text_sha256 '{sha256}': expected 64 lowercase hex chars"
                    ));
                }
                Ok(())
            }
            Self::ErrorSignature { error_signature } => validate_clean_field(
                "error_signature tombstone key",
                error_signature,
                MAX_TOMBSTONE_FIELD_BYTES,
            ),
        }
    }
}

/// One persisted external delta-signal tombstone (`<member>/.2brain/engine/sleep-tombstones.jsonl`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SleepTombstoneRecord {
    pub schema_version: String,
    pub key: SleepTombstoneKey,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cycle_id: Option<String>,
    pub recorded_unix_ms: u64,
}

impl SleepTombstoneRecord {
    /// Validate schema, key, reason, and optional cycle_id fail-closed.
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != SLEEP_TOMBSTONE_SCHEMA_VERSION {
            return Err(format!(
                "unsupported sleep tombstone schema_version '{}' (expected '{SLEEP_TOMBSTONE_SCHEMA_VERSION}')",
                self.schema_version
            ));
        }
        self.key.validate()?;
        validate_clean_field(
            "sleep tombstone reason",
            &self.reason,
            MAX_TOMBSTONE_FIELD_BYTES,
        )?;
        if let Some(ref cid) = self.cycle_id {
            validate_clean_field("sleep tombstone cycle_id", cid, 128)?;
        }
        Ok(())
    }
}

/// Driven port for CRC-32 framed, `O_NOFOLLOW`-confined delta-signature tombstones (`tb-journal`).
pub trait SleepTombstoneStorePort: Send + Sync {
    /// Read-only integrity & confinement pre-check (`Ok(())` on `ENOENT`, fail-closed on corruption/symlink).
    fn check_ready(&self) -> Result<(), AppError>;
    /// Load and CRC-verify all persisted delta-signature tombstones (`Ok(vec![])` strictly on `ENOENT`).
    fn load_tombstones(&self) -> Result<Vec<SleepTombstoneRecord>, AppError>;
    /// Atomically persist one tombstone, updating matching keys and enforcing [`MAX_SLEEP_TOMBSTONES`].
    fn record_tombstone(&self, record: SleepTombstoneRecord) -> Result<(), AppError>;
    /// Return `true` iff `key` is suppressed in the tombstone store.
    fn contains_key(&self, key: &SleepTombstoneKey) -> Result<bool, AppError> {
        Ok(self.load_tombstones()?.iter().any(|r| &r.key == key))
    }
}

/// Parameters for [`build_sleep_r12_review_decision`] (routes vault rejections to R12 SSOT).
pub struct SleepR12DecisionInput<'a> {
    pub locator: &'a Locator,
    pub target_kind: &'a str,
    pub rationale: &'a str,
    pub evidence_fingerprint: Option<&'a str>,
    pub decided_at: &'a str,
}

fn normalize_r12_fingerprint(raw: Option<&str>) -> Result<Option<String>, AppError> {
    let Some(s) = raw else {
        return Ok(None);
    };
    let fp = s.trim().to_ascii_lowercase();
    if fp.len() != 16 || !fp.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(AppError::InvalidArguments(format!(
            "invalid evidence_fingerprint '{s}': expected 16 hex chars"
        )));
    }
    Ok(Some(fp))
}

/// Build an R12 [`ReviewDecision`] routing vault-anchored sleep rejections directly into the
/// single-SSOT workspace `review-decisions.jsonl` (Amendment #4).
pub fn build_sleep_r12_review_decision(
    input: &SleepR12DecisionInput<'_>,
) -> Result<ReviewDecision, AppError> {
    let norm_kind = input.target_kind.trim().to_ascii_lowercase();
    if !matches!(norm_kind.as_str(), "actualization" | "note") {
        return Err(AppError::InvalidArguments(format!(
            "unsupported R12 sleep target_kind '{}' (expected actualization|note)",
            input.target_kind
        )));
    }
    let trimmed_rationale = input.rationale.trim();
    if trimmed_rationale.is_empty() {
        return Err(AppError::InvalidArguments(
            "sleep reject rationale must not be empty".into(),
        ));
    }
    let norm_fp = normalize_r12_fingerprint(input.evidence_fingerprint)?;
    Ok(ReviewDecision {
        id: format!("{}::{}", input.locator.repo, input.locator.path),
        target_kind: norm_kind,
        decision: "dismiss".to_owned(),
        rationale: trimmed_rationale.to_owned(),
        decided_at: input.decided_at.to_owned(),
        principal: Some("2brain-sleep".to_owned()),
        evidence_fingerprint: norm_fp,
        wording_revision: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sleep_tombstone_key_and_r12_decision_validate_strictly() {
        assert!(
            SleepTombstoneKey::Citation {
                citation: "conv-123:step-4".into()
            }
            .validate()
            .is_ok()
        );
        assert!(
            SleepTombstoneKey::Citation {
                citation: ":".into()
            }
            .validate()
            .is_err()
        );
        assert!(
            SleepTombstoneKey::Citation {
                citation: " conv:1\n".into()
            }
            .validate()
            .is_err()
        );
        assert!(
            SleepTombstoneKey::NormalizedTextSha256 {
                sha256: "a".repeat(64)
            }
            .validate()
            .is_ok()
        );
        assert!(
            SleepTombstoneKey::NormalizedTextSha256 {
                sha256: "A".repeat(64)
            }
            .validate()
            .is_err()
        );

        let loc = Locator::new("svc", "facts/auth.md").unwrap();
        let dec = build_sleep_r12_review_decision(&SleepR12DecisionInput {
            locator: &loc,
            target_kind: "actualization",
            rationale: "false positive code drift",
            evidence_fingerprint: Some("0123456789ABCDEF"),
            decided_at: "2026-12-09",
        })
        .unwrap();
        assert_eq!(dec.id, "svc::facts/auth.md");
        assert_eq!(dec.decision, "dismiss");
        assert_eq!(
            dec.evidence_fingerprint.as_deref(),
            Some("0123456789abcdef")
        );

        assert!(
            build_sleep_r12_review_decision(&SleepR12DecisionInput {
                locator: &loc,
                target_kind: "question",
                rationale: "wrong target kind",
                evidence_fingerprint: None,
                decided_at: "2026-12-09",
            })
            .is_err()
        );
    }
}
