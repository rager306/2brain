//! Pure-domain Code-Anchor verification types, path/SHA validators, and deterministic
//! token-boundary identifier matching (`ADR-0015` / `spec/04` C2, `0` I/O, Miri-clean).

use serde::{Deserialize, Serialize};
use tb_contracts::Locator;

/// Maximum source file size read when checking a code-anchor symbol (`2 MiB`, `spec/04` §5.1).
pub const MAX_CODE_ANCHOR_BYTES: usize = 2 * 1024 * 1024;
/// Maximum allowed byte length of a code-anchor relative path.
pub const MAX_CODE_ANCHOR_PATH_BYTES: usize = 4_096;

/// One code anchor extracted from a note's `code_refs` frontmatter field.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct CodeAnchorRef {
    /// Note that declares this code reference.
    pub locator: Locator,
    /// Relative POSIX path under the member's `code_root`.
    pub path: String,
    /// Optional symbol identifier expected to appear in the referenced source file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Optional Git commit SHA against which drift is checked (`<sha>..HEAD -- <path>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
    /// Optional 1-based line hint carried for diagnostics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_hint: Option<u32>,
}

impl CodeAnchorRef {
    /// Validate and return the normalized `code_root`-relative path for this anchor.
    pub fn normalized_path(&self) -> Result<String, String> {
        validate_code_anchor_path(&self.path)
    }

    /// Validate and return the normalized lowercase hex commit SHA if declared.
    pub fn normalized_commit_sha(&self) -> Result<Option<String>, String> {
        self.commit_sha
            .as_deref()
            .map(validate_commit_sha_hex)
            .transpose()
    }
}

/// Deterministic verification verdict for a [`CodeAnchorRef`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodeAnchorState {
    /// File exists inside confined `code_root`, optional symbol matches, optional commit has no diff.
    Verified,
    /// Referenced file does not exist inside `code_root`.
    MissingFile,
    /// Referenced file exists, but the declared `symbol` was not found at token boundaries.
    MissingSymbol,
    /// Referenced file changed in Git between `commit_sha` and `HEAD`.
    CommitChanged,
    /// Declared `commit_sha` is unreachable in the local Git object database (e.g. shallow clone).
    UnreachableCommit,
    /// Path escapes `code_root`, traverses a symlink, exceeds `2 MiB`, is binary/non-UTF-8, or has invalid SHA.
    InvalidRef,
}

impl CodeAnchorState {
    /// Return `true` iff this anchor passed verification cleanly.
    #[must_use]
    pub fn is_verified(self) -> bool {
        self == Self::Verified
    }

    /// Return `true` iff this anchor represents a fatal drift/missing/invalid condition.
    #[must_use]
    pub fn is_drift(self) -> bool {
        matches!(
            self,
            Self::MissingFile | Self::MissingSymbol | Self::CommitChanged | Self::InvalidRef
        )
    }
}

/// Result of verifying one [`CodeAnchorRef`] against confined repository state.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CodeAnchorCheck {
    pub anchor: CodeAnchorRef,
    pub state: CodeAnchorState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl CodeAnchorCheck {
    #[must_use]
    pub fn is_verified(&self) -> bool {
        self.state.is_verified()
    }
}

fn is_ident_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn is_forbidden_anchor_byte(b: u8) -> bool {
    matches!(b, b'\\' | b'\0')
}

fn collect_anchor_segments<'a>(trimmed: &'a str, raw: &str) -> Result<Vec<&'a str>, String> {
    let mut segs = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(format!(
                "code_ref path '{raw}' must not contain '..' parent traversal"
            ));
        }
        segs.push(seg);
    }
    Ok(segs)
}

/// Validate and normalize a code-anchor path relative to `code_root`.
///
/// Rejects empty paths, absolute paths, backslashes, NUL bytes, `..` traversal,
/// oversized paths (`> 4096` bytes), and `.git` internal paths.
pub fn validate_code_anchor_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("code_ref path must not be empty".to_owned());
    }
    if trimmed.len() > MAX_CODE_ANCHOR_PATH_BYTES {
        return Err(format!(
            "code_ref path exceeds {MAX_CODE_ANCHOR_PATH_BYTES}-byte limit"
        ));
    }
    if trimmed.starts_with('/') || trimmed.bytes().any(is_forbidden_anchor_byte) {
        return Err(format!(
            "code_ref path '{raw}' must be a relative POSIX path without backslashes or NUL"
        ));
    }
    let segs = collect_anchor_segments(trimmed, raw)?;
    let Some(&first) = segs.first() else {
        return Err(format!("code_ref path '{raw}' resolves to empty path"));
    };
    if first.eq_ignore_ascii_case(".git") {
        return Err(format!(
            "code_ref path '{raw}' must not target '.git' internals"
        ));
    }
    Ok(segs.join("/"))
}

/// Validate a Git commit SHA (`7..=64` ASCII hex characters, never starting with `-`).
pub fn validate_commit_sha_hex(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let valid_len = (7..=64).contains(&trimmed.len());
    let valid_hex = trimmed.bytes().all(|b| b.is_ascii_hexdigit());
    if !valid_len || !valid_hex {
        return Err(format!(
            "commit_sha '{raw}' must be 7..=64 ASCII hexadecimal characters"
        ));
    }
    Ok(trimmed.to_ascii_lowercase())
}

fn boundary_ok(
    source: &str,
    (start, end): (usize, usize),
    (check_left, check_right): (bool, bool),
) -> bool {
    let left_ok = !check_left
        || !source[..start]
            .chars()
            .next_back()
            .is_some_and(is_ident_char);
    let right_ok = !check_right || !source[end..].chars().next().is_some_and(is_ident_char);
    left_ok && right_ok
}

fn has_symbol_control_byte(b: u8) -> bool {
    matches!(b, b'\0' | b'\n' | b'\r')
}

/// Deterministic Unicode token-boundary identifier match (0 regex, Miri-clean).
///
/// Matches `symbol` inside `source` while ensuring identifier edges do not merge into
/// adjacent alphanumeric or `_` characters (ASCII or Unicode), so `bar` matches `fn bar()`
/// and `foo::bar`, but never `foobar`, `bar_baz`, or `cafébar`.
#[must_use]
pub fn contains_symbol_identifier(source: &str, symbol: &str) -> bool {
    let sym = symbol.trim();
    if sym.is_empty() || sym.bytes().any(has_symbol_control_byte) {
        return false;
    }
    let check_left = sym.chars().next().is_some_and(is_ident_char);
    let check_right = sym.chars().next_back().is_some_and(is_ident_char);

    let mut offset = 0usize;
    while let Some(rel) = source[offset..].find(sym) {
        let start = offset + rel;
        let end = start + sym.len();
        if boundary_ok(source, (start, end), (check_left, check_right)) {
            return true;
        }
        let step = source[start..].chars().next().map_or(1, char::len_utf8);
        offset = start + step;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_code_anchor_path_normalizes_and_rejects_escapes() {
        assert_eq!(
            validate_code_anchor_path("./src//auth/login.rs").unwrap(),
            "src/auth/login.rs"
        );
        assert!(validate_code_anchor_path("").is_err());
        assert!(validate_code_anchor_path("/etc/passwd").is_err());
        assert!(validate_code_anchor_path("../secret.rs").is_err());
        assert!(validate_code_anchor_path("src/../secret.rs").is_err());
        assert!(validate_code_anchor_path("src\\win.rs").is_err());
        assert!(validate_code_anchor_path(".git/config").is_err());
        assert!(validate_code_anchor_path(".GIT/HEAD").is_err());
        assert!(validate_code_anchor_path("src/a\0b.rs").is_err());
    }

    #[test]
    fn validate_commit_sha_hex_enforces_bounds_and_hex() {
        assert_eq!(validate_commit_sha_hex("  ABCDEF12  ").unwrap(), "abcdef12");
        assert!(validate_commit_sha_hex("abc123").is_err());
        assert!(validate_commit_sha_hex("-abcdef12").is_err());
        assert!(validate_commit_sha_hex("zzzzzzz").is_err());
        assert!(validate_commit_sha_hex(&"a".repeat(65)).is_err());
    }

    #[test]
    fn contains_symbol_identifier_respects_ascii_and_unicode_boundaries() {
        let src = "pub fn verify_token(x: Foo::Bar) -> bool { let verify_token_v2 = 1; true }";
        assert!(contains_symbol_identifier(src, "verify_token"));
        assert!(contains_symbol_identifier(src, "Foo::Bar"));
        assert!(!contains_symbol_identifier(src, "verify"));
        assert!(!contains_symbol_identifier(src, "token"));
        assert!(!contains_symbol_identifier(src, ""));
        assert!(!contains_symbol_identifier(src, "foo\nbar"));
        assert!(contains_symbol_identifier("end_ident", "end_ident"));
        assert!(!contains_symbol_identifier("let cafébar = 1;", "bar"));
        assert!(!contains_symbol_identifier("претест2", "тест"));
        assert!(contains_symbol_identifier("fn тест() {}", "тест"));
    }
}
