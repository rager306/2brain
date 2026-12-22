//! Pure-domain deterministic numeric claim grounding gate (`Issue #12`, `0` LLM, `0` I/O, Miri-clean).
//!
//! Extracts literal numeric measures from candidate consolidated note drafts and verifies that
//! every claim appears in either the existing note content or cited source delta/evidence records:
//! - Durations: `ms`, `s`, `m`, `h` (`2200 ms` == `2200ms`)
//! - Sizes: `B`, `KB`, `KiB`, `MB`, `MiB`, `GB`, `GiB`
//! - Percentages: `%` (`95 %` == `95%`)
//! - Ports: `port <N>`, `port=<N>`, `port:<N>`, and guarded host/URL `:<N>` (`1..=65535`)
//! - Octal modes: standalone 4-digit `0[0-7]{3}` or `0o[0-7]{3}` (`0600`, `0755`)
//!
//! Uses a hand-written Unicode character-boundary scanner (`char::is_alphabetic()` /
//! `char::is_alphanumeric()`) with zero `regex-automata` lookaround dependencies so `"100 steps"`
//! never matches `"100 s"`, `"10,000 ms"` never splits into `"000 ms"`, timestamps (`12:30`) and
//! transcript citations (`cid:42`) never false-positive as ports, and `cargo miri test` stays fast.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use tb_syntax::{FrontmatterValue, parse_document};

/// Canonical error prefix returned when `--strict-grounding` or `SleepPolicy.strict_grounding`
/// rejects a consolidation plan containing ungrounded numeric claims.
pub const ERR_UNGROUNDED_CLAIMS: &str = "E_UNGROUNDED_CLAIMS";

/// Category of a literal numeric claim extracted for grounding verification.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimMeasureKind {
    Duration,
    Size,
    Percentage,
    Port,
    OctalMode,
}

/// One extracted literal numeric measure with its normalized canonical key.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct GroundedClaim {
    pub kind: ClaimMeasureKind,
    pub canonical: String,
    pub raw: String,
}

/// Result of verifying a candidate draft's numeric claims against source witnesses.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ClaimGroundingReport {
    pub checked_claims: usize,
    pub grounded_claims: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ungrounded: Vec<GroundedClaim>,
}

impl ClaimGroundingReport {
    #[must_use]
    pub fn is_grounded(&self) -> bool {
        self.ungrounded.is_empty()
    }
}

const STRUCTURAL_FM_KEYS: &[&str] = &[
    "type",
    "kind",
    "status",
    "freshness",
    "created",
    "updated",
    "observed_at",
    "rejected_at",
    "valid_from",
    "valid_to",
    "sha256",
    "quote_sha256",
    "provenance",
    "citation",
    "citations",
    "family",
    "code_refs",
    "path_globs",
    "module",
    "supersedes",
    "conflicts_with",
    "superseded_by",
    "source_url",
    "content_sha256",
];

fn is_structural_fm_key(k: &str) -> bool {
    let trimmed = k.trim();
    STRUCTURAL_FM_KEYS
        .iter()
        .any(|sk| trimmed.eq_ignore_ascii_case(sk))
}

fn collect_map_claim_strings(
    map: &std::collections::BTreeMap<String, FrontmatterValue>,
    out: &mut String,
) {
    for (k, v) in map {
        if !is_structural_fm_key(k) {
            collect_fm_claim_strings(v, out);
        }
    }
}

fn collect_fm_claim_strings(val: &FrontmatterValue, out: &mut String) {
    match val {
        FrontmatterValue::String(s) if !s.trim().is_empty() => {
            out.push_str(s);
            out.push('\n');
        }
        FrontmatterValue::Seq(items) => items.iter().for_each(|i| collect_fm_claim_strings(i, out)),
        FrontmatterValue::Map(map) => collect_map_claim_strings(map, out),
        FrontmatterValue::String(_)
        | FrontmatterValue::Int(_)
        | FrontmatterValue::Float(_)
        | FrontmatterValue::Bool(_)
        | FrontmatterValue::Null => {}
    }
}

/// Extract text surface to scan from a Markdown note: all claim-bearing frontmatter string values
/// (recursively excluding explicit structural/provenance metadata keys) plus the full body.
#[must_use]
pub fn claim_scan_surface(markdown: &str) -> String {
    let Ok(doc) = parse_document(markdown.as_bytes()) else {
        return markdown.to_owned();
    };
    let mut surface = String::new();
    if let Some(fm) = doc.frontmatter.as_ref() {
        for (k, v) in fm {
            if !is_structural_fm_key(k) {
                collect_fm_claim_strings(v, &mut surface);
            }
        }
    }
    if let Some(body) = markdown.get(doc.body_offset..) {
        surface.push_str(body);
    }
    surface
}

/// Extract deduplicated literal numeric measures from arbitrary text in deterministic order.
#[must_use]
pub fn extract_numeric_claims(text: &str) -> Vec<GroundedClaim> {
    let mut seen = BTreeSet::new();
    let mut claims = Vec::new();
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut i = 0usize;

    while i < chars.len() {
        if let Some((claim, next_i)) = try_parse_claim_at(text, &chars, i) {
            push_unique(&mut seen, &mut claims, claim);
            i = next_i;
        } else {
            i += 1;
        }
    }
    claims
}

fn try_parse_claim_at(
    text: &str,
    chars: &[(usize, char)],
    i: usize,
) -> Option<(GroundedClaim, usize)> {
    let (byte_pos, ch) = chars[i];
    if let Some(found) = try_parse_port_keyword(text, chars, i) {
        return Some(found);
    }
    if ch == ':' {
        return try_parse_colon_port(text, chars, i);
    }
    if !ch.is_ascii_digit() || !is_valid_number_left_boundary(chars, i) {
        return None;
    }
    if ch == '0'
        && let Some(found) = try_parse_octal_mode(text, chars, i)
    {
        return Some(found);
    }
    try_parse_quantity(text, chars, i, byte_pos)
}

fn insert_extracted_canonicals(text: &str, canonicals: &mut BTreeSet<String>) {
    for c in extract_numeric_claims(text) {
        canonicals.insert(c.canonical);
    }
}

fn collect_witness_canonicals(witness_texts: &[&str]) -> BTreeSet<String> {
    let mut canonicals = BTreeSet::new();
    for &witness in witness_texts {
        insert_extracted_canonicals(witness, &mut canonicals);
        let surface = claim_scan_surface(witness);
        if surface != witness {
            insert_extracted_canonicals(&surface, &mut canonicals);
        }
    }
    canonicals
}

/// Verify that every literal numeric claim in `draft_markdown` appears in at least one witness
/// inside `witness_texts` (existing note content + cited delta evidence).
#[must_use]
pub fn verify_claim_grounding(
    draft_markdown: &str,
    witness_texts: &[&str],
) -> ClaimGroundingReport {
    let draft_surface = claim_scan_surface(draft_markdown);
    let draft_claims = extract_numeric_claims(&draft_surface);
    if draft_claims.is_empty() {
        return ClaimGroundingReport::default();
    }
    let witness_canonicals = collect_witness_canonicals(witness_texts);
    let ungrounded: Vec<GroundedClaim> = draft_claims
        .iter()
        .filter(|claim| !witness_canonicals.contains(&claim.canonical))
        .cloned()
        .collect();
    let checked = draft_claims.len();
    ClaimGroundingReport {
        checked_claims: checked,
        grounded_claims: checked.saturating_sub(ungrounded.len()),
        ungrounded,
    }
}

fn push_unique(seen: &mut BTreeSet<String>, out: &mut Vec<GroundedClaim>, claim: GroundedClaim) {
    if seen.insert(claim.canonical.clone()) {
        out.push(claim);
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_horizontal_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\u{00A0}')
}

fn is_digit_continuation_sep(chars: &[(usize, char)], idx: usize) -> bool {
    if idx < 2 {
        return false;
    }
    matches!(chars[idx - 1].1, ',' | '.') && chars[idx - 2].1.is_ascii_digit()
}

fn is_valid_number_left_boundary(chars: &[(usize, char)], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = chars[idx - 1].1;
    if is_word_char(prev) || prev == ':' {
        return false;
    }
    !is_digit_continuation_sep(chars, idx)
}

fn is_valid_unit_right_boundary(chars: &[(usize, char)], end_idx: usize) -> bool {
    let Some(&(_, next)) = chars.get(end_idx) else {
        return true;
    };
    !next.is_alphabetic() && !next.is_ascii_digit() && next != '_'
}

fn trim_leading_zeros(int_part: &str) -> &str {
    let trimmed = int_part.trim_start_matches('0');
    if trimmed.is_empty() { "0" } else { trimmed }
}

fn normalize_number_str(raw: &str) -> String {
    let Some((int_part, frac_part)) = raw.split_once('.') else {
        return trim_leading_zeros(raw).to_owned();
    };
    let norm_int = trim_leading_zeros(int_part);
    let trimmed_frac = frac_part.trim_end_matches('0');
    if trimmed_frac.is_empty() {
        norm_int.to_owned()
    } else {
        format!("{norm_int}.{trimmed_frac}")
    }
}

fn advance_ascii_digits(chars: &[(usize, char)], mut i: usize) -> usize {
    while i < chars.len() && chars[i].1.is_ascii_digit() {
        i += 1;
    }
    i
}

fn has_sep_followed_by_digit(chars: &[(usize, char)], idx: usize, sep: char) -> bool {
    chars.get(idx).is_some_and(|&(_, c)| c == sep)
        && chars.get(idx + 1).is_some_and(|&(_, c)| c.is_ascii_digit())
}

fn scan_number_literal(chars: &[(usize, char)], start: usize) -> Option<(usize, usize)> {
    let mut i = advance_ascii_digits(chars, start);
    if i == start {
        return None;
    }
    if has_sep_followed_by_digit(chars, i, '.') {
        i = advance_ascii_digits(chars, i + 1);
    }
    if has_sep_followed_by_digit(chars, i, ',') || has_sep_followed_by_digit(chars, i, '.') {
        return None;
    }
    Some((start, i))
}

fn skip_horizontal_spaces(chars: &[(usize, char)], mut i: usize) -> usize {
    while i < chars.len() && is_horizontal_space(chars[i].1) {
        i += 1;
    }
    i
}

fn slice_end_byte(text: &str, chars: &[(usize, char)], idx: usize) -> usize {
    chars.get(idx).map_or(text.len(), |&(b, _)| b)
}

fn try_parse_percent_unit(
    text: &str,
    chars: &[(usize, char)],
    unit_start: usize,
    (start_byte, num_raw): (usize, &str),
) -> Option<(GroundedClaim, usize)> {
    let end_idx = unit_start + 1;
    if !is_valid_unit_right_boundary(chars, end_idx) {
        return None;
    }
    let end_byte = slice_end_byte(text, chars, end_idx);
    Some((
        GroundedClaim {
            kind: ClaimMeasureKind::Percentage,
            canonical: format!("{}%", normalize_number_str(num_raw)),
            raw: text[start_byte..end_byte].to_owned(),
        },
        end_idx,
    ))
}

fn try_parse_alpha_unit(
    text: &str,
    chars: &[(usize, char)],
    unit_start: usize,
    (start_byte, num_raw): (usize, &str),
) -> Option<(GroundedClaim, usize)> {
    let unit_byte = chars[unit_start].0;
    let mut unit_end = unit_start;
    while unit_end < chars.len() && chars[unit_end].1.is_ascii_alphabetic() {
        unit_end += 1;
    }
    if !is_valid_unit_right_boundary(chars, unit_end) {
        return None;
    }
    let unit_end_byte = slice_end_byte(text, chars, unit_end);
    let (kind, canon_unit) = classify_unit(&text[unit_byte..unit_end_byte])?;
    Some((
        GroundedClaim {
            kind,
            canonical: format!("{}{canon_unit}", normalize_number_str(num_raw)),
            raw: text[start_byte..unit_end_byte].to_owned(),
        },
        unit_end,
    ))
}

fn try_parse_quantity(
    text: &str,
    chars: &[(usize, char)],
    start: usize,
    start_byte: usize,
) -> Option<(GroundedClaim, usize)> {
    let (_, num_end) = scan_number_literal(chars, start)?;
    let num_raw = &text[start_byte..slice_end_byte(text, chars, num_end)];
    let unit_start = skip_horizontal_spaces(chars, num_end);
    let &(_, first_u) = chars.get(unit_start)?;
    if first_u == '%' {
        return try_parse_percent_unit(text, chars, unit_start, (start_byte, num_raw));
    }
    if first_u.is_ascii_alphabetic() {
        return try_parse_alpha_unit(text, chars, unit_start, (start_byte, num_raw));
    }
    None
}

fn classify_unit(unit_raw: &str) -> Option<(ClaimMeasureKind, &'static str)> {
    // Reject mixed-case bit units (`Kb`, `Mb`, `Gb`) so megabits never normalize to megabytes.
    match unit_raw {
        "ms" | "MS" | "Ms" => Some((ClaimMeasureKind::Duration, "ms")),
        "s" | "S" => Some((ClaimMeasureKind::Duration, "s")),
        "m" | "M" => Some((ClaimMeasureKind::Duration, "m")),
        "h" | "H" => Some((ClaimMeasureKind::Duration, "h")),
        "B" | "b" => Some((ClaimMeasureKind::Size, "b")),
        "KB" | "kb" => Some((ClaimMeasureKind::Size, "kb")),
        "KiB" | "KIB" | "kib" => Some((ClaimMeasureKind::Size, "kib")),
        "MB" | "mb" => Some((ClaimMeasureKind::Size, "mb")),
        "MiB" | "MIB" | "mib" => Some((ClaimMeasureKind::Size, "mib")),
        "GB" | "gb" => Some((ClaimMeasureKind::Size, "gb")),
        "GiB" | "GIB" | "gib" => Some((ClaimMeasureKind::Size, "gib")),
        _ => None,
    }
}

fn try_parse_octal_prefixed(
    text: &str,
    chars: &[(usize, char)],
    start: usize,
) -> Option<(GroundedClaim, usize)> {
    if !chars
        .get(start + 1)
        .is_some_and(|&(_, c)| matches!(c, 'o' | 'O'))
    {
        return None;
    }
    let mut i = start + 2;
    while i < chars.len() && matches!(chars[i].1, '0'..='7') {
        i += 1;
    }
    if !(3..=4).contains(&(i - (start + 2))) || !is_valid_unit_right_boundary(chars, i) {
        return None;
    }
    let end_byte = slice_end_byte(text, chars, i);
    let digits = &text[chars[start + 2].0..end_byte];
    let canon = if digits.len() == 3 {
        format!("octal:0{digits}")
    } else {
        format!("octal:{digits}")
    };
    Some((
        GroundedClaim {
            kind: ClaimMeasureKind::OctalMode,
            canonical: canon,
            raw: text[chars[start].0..end_byte].to_owned(),
        },
        i,
    ))
}

fn has_spaced_quantity_unit(text: &str, chars: &[(usize, char)], u_start: usize) -> bool {
    let Some(&(_, first_u)) = chars.get(u_start) else {
        return false;
    };
    if first_u == '%' {
        return true;
    }
    if !first_u.is_ascii_alphabetic() {
        return false;
    }
    let mut u_end = u_start;
    while u_end < chars.len() && chars[u_end].1.is_ascii_alphabetic() {
        u_end += 1;
    }
    is_valid_unit_right_boundary(chars, u_end)
        && classify_unit(&text[chars[u_start].0..slice_end_byte(text, chars, u_end)]).is_some()
}

fn is_followed_by_quantity_suffix(text: &str, chars: &[(usize, char)], end_idx: usize) -> bool {
    let Some(&(_, next)) = chars.get(end_idx) else {
        return false;
    };
    let is_numeric_tail = has_sep_followed_by_digit(chars, end_idx, '.')
        || has_sep_followed_by_digit(chars, end_idx, ',');
    if next == '%' || is_numeric_tail {
        return true;
    }
    if !is_horizontal_space(next) {
        return false;
    }
    has_spaced_quantity_unit(text, chars, skip_horizontal_spaces(chars, end_idx + 1))
}

fn is_four_digit_octal(chars: &[(usize, char)], start: usize) -> bool {
    start + 4 <= chars.len()
        && chars[start].1 == '0'
        && chars[start + 1..start + 4]
            .iter()
            .all(|&(_, c)| matches!(c, '0'..='7'))
}

fn try_parse_octal_mode(
    text: &str,
    chars: &[(usize, char)],
    start: usize,
) -> Option<(GroundedClaim, usize)> {
    if let Some(found) = try_parse_octal_prefixed(text, chars, start) {
        return Some(found);
    }
    if !is_four_digit_octal(chars, start) {
        return None;
    }
    let end_idx = start + 4;
    let raw = &text[chars[start].0..slice_end_byte(text, chars, end_idx)];
    if raw == "0000" && !has_permission_keyword_left_context(text, chars, start) {
        return None;
    }
    if !is_valid_unit_right_boundary(chars, end_idx)
        || is_followed_by_quantity_suffix(text, chars, end_idx)
    {
        return None;
    }
    Some((
        GroundedClaim {
            kind: ClaimMeasureKind::OctalMode,
            canonical: format!("octal:{raw}"),
            raw: raw.to_owned(),
        },
        end_idx,
    ))
}

fn scan_left_word<'a>(text: &'a str, chars: &[(usize, char)], end_idx: usize) -> Option<&'a str> {
    let mut w_start = end_idx;
    while w_start > 0 && is_word_char(chars[w_start - 1].1) {
        w_start -= 1;
    }
    (w_start < end_idx).then(|| &text[chars[w_start].0..chars[end_idx].0])
}

fn has_permission_keyword_left_context(text: &str, chars: &[(usize, char)], start: usize) -> bool {
    let mut w_end = start;
    while w_end > 0 && matches!(chars[w_end - 1].1, ' ' | '\t' | '=' | ':' | '`') {
        w_end -= 1;
    }
    scan_left_word(text, chars, w_end).is_some_and(|kw| {
        matches!(
            kw.to_ascii_lowercase().as_str(),
            "chmod" | "mode" | "perm" | "perms" | "permissions" | "umask"
        )
    })
}

fn skip_port_keyword_sep(chars: &[(usize, char)], idx: usize) -> Option<usize> {
    let &(_, sep) = chars.get(idx)?;
    if !matches!(sep, ' ' | '\t' | '=' | ':') {
        return None;
    }
    let mut i = idx + 1;
    while i < chars.len() && matches!(chars[i].1, ' ' | '\t') {
        i += 1;
    }
    Some(i)
}

fn try_parse_port_keyword(
    text: &str,
    chars: &[(usize, char)],
    start: usize,
) -> Option<(GroundedClaim, usize)> {
    if start > 0 && is_word_char(chars[start - 1].1) {
        return None;
    }
    if start + 4 > chars.len() {
        return None;
    }
    let start_byte = chars[start].0;
    let kw = &text[start_byte..slice_end_byte(text, chars, start + 4)];
    if !kw.eq_ignore_ascii_case("port") {
        return None;
    }
    let num_start = skip_port_keyword_sep(chars, start + 4)?;
    let num_end = advance_ascii_digits(chars, num_start);
    if num_end == num_start || !is_valid_unit_right_boundary(chars, num_end) {
        return None;
    }
    let end_byte = slice_end_byte(text, chars, num_end);
    let port_num: u16 = text[chars[num_start].0..end_byte].parse().ok()?;
    (port_num != 0).then(|| {
        (
            GroundedClaim {
                kind: ClaimMeasureKind::Port,
                canonical: format!("port:{port_num}"),
                raw: text[start_byte..end_byte].to_owned(),
            },
            num_end,
        )
    })
}

fn is_valid_colon_port_right_boundary(chars: &[(usize, char)], end_idx: usize) -> bool {
    let Some(&(_, after)) = chars.get(end_idx) else {
        return true;
    };
    let decimal_after = has_sep_followed_by_digit(chars, end_idx, '.');
    !is_word_char(after) && after != ':' && !decimal_after
}

fn try_parse_colon_port(
    text: &str,
    chars: &[(usize, char)],
    colon_idx: usize,
) -> Option<(GroundedClaim, usize)> {
    let num_start = colon_idx + 1;
    let num_end = advance_ascii_digits(chars, num_start);
    if !(2..=5).contains(&(num_end - num_start))
        || !is_valid_colon_port_right_boundary(chars, num_end)
    {
        return None;
    }
    let end_byte = slice_end_byte(text, chars, num_end);
    let port_str = &text[chars[num_start].0..end_byte];
    if port_str.starts_with('0') {
        return None;
    }
    let port_num: u16 = port_str.parse().ok()?;
    if port_num == 0 || !has_guarded_port_left_context(text, chars, colon_idx, port_num) {
        return None;
    }
    Some((
        GroundedClaim {
            kind: ClaimMeasureKind::Port,
            canonical: format!("port:{port_num}"),
            raw: text[chars[colon_idx].0..end_byte].to_owned(),
        },
        num_end,
    ))
}

fn is_valid_ipv6_bracket_before(text: &str, chars: &[(usize, char)], close_idx: usize) -> bool {
    let mut j = close_idx;
    while j > 0 {
        j -= 1;
        let c = chars[j].1;
        if c == '[' {
            let inner = &text[chars[j + 1].0..chars[close_idx].0];
            return inner.contains(':')
                && inner
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() || matches!(b, b':' | b'.'));
        }
        if !c.is_ascii_hexdigit() && !matches!(c, ':' | '.') {
            return false;
        }
    }
    false
}

fn has_delimiter_port_context(
    text: &str,
    chars: &[(usize, char)],
    colon_idx: usize,
    port_num: u16,
) -> bool {
    if port_num >= 1000 {
        return true;
    }
    let mut w_end = colon_idx - 1;
    while w_end > 0
        && matches!(
            chars[w_end - 1].1,
            ' ' | '\t' | '\u{00A0}' | '(' | '"' | '\'' | '`'
        )
    {
        w_end -= 1;
    }
    scan_left_word(text, chars, w_end).is_some_and(|kw| {
        matches!(
            kw.to_ascii_lowercase().as_str(),
            "bind" | "listen" | "listening" | "addr" | "address" | "socket" | "http" | "tcp"
        )
    })
}

fn has_host_or_url_port_context(text: &str, chars: &[(usize, char)], colon_idx: usize) -> bool {
    let mut h_start = colon_idx;
    while h_start > 0 {
        let c = chars[h_start - 1].1;
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '-') {
            h_start -= 1;
        } else {
            break;
        }
    }
    if h_start == colon_idx {
        return false;
    }
    let host = &text[chars[h_start].0..chars[colon_idx].0];
    if host.eq_ignore_ascii_case("localhost") || is_ipv4_literal(host) {
        return true;
    }
    h_start >= 3 && &text[chars[h_start - 3].0..chars[h_start].0] == "://"
}

fn has_guarded_port_left_context(
    text: &str,
    chars: &[(usize, char)],
    colon_idx: usize,
    port_num: u16,
) -> bool {
    if colon_idx == 0 {
        return port_num >= 1000;
    }
    let prev = chars[colon_idx - 1].1;
    if prev == ']' {
        return is_valid_ipv6_bracket_before(text, chars, colon_idx - 1);
    }
    if matches!(
        prev,
        ' ' | '\t' | '\u{00A0}' | '\n' | '\r' | '(' | '"' | '\'' | '`'
    ) {
        return has_delimiter_port_context(text, chars, colon_idx, port_num);
    }
    has_host_or_url_port_context(text, chars, colon_idx)
}

fn is_ipv4_octet(part: &str) -> bool {
    !part.is_empty() && part.len() <= 3 && part.parse::<u8>().is_ok()
}

fn is_ipv4_literal(s: &str) -> bool {
    let mut count = 0usize;
    for part in s.split('.') {
        if !is_ipv4_octet(part) {
            return false;
        }
        count += 1;
    }
    count == 4
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_and_normalizes_durations_sizes_percents_ports_and_octal() {
        let text = "Latency dropped to 2200 ms (1.5s, 5m, 24 h), payload 64 KiB / 16 MB / 512 B, hit rate 98.5 %, bound on 127.0.0.1:8080 (also port 9090), permissions 0600 and 0o755.";
        let claims = extract_numeric_claims(text);
        let keys: Vec<&str> = claims.iter().map(|c| c.canonical.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "2200ms",
                "1.5s",
                "5m",
                "24h",
                "64kib",
                "16mb",
                "512b",
                "98.5%",
                "port:8080",
                "port:9090",
                "octal:0600",
                "octal:0755",
            ]
        );
    }

    #[test]
    fn unicode_boundaries_and_false_positive_guards_hold() {
        let prose = "Ran 100 steps and 10 meters in 50 bytes. Timestamp 2026-12-19T09:18:32+07:00 at 12:30, citation cid:42, file src/main.rs:123, comma 10,000 ms, Cyrillic 100мс, hex sha256 a10600ff, and zero 0000.";
        let claims = extract_numeric_claims(prose);
        assert!(
            claims.is_empty(),
            "prose/timestamps/citations/commas must yield 0 false positives, got {claims:?}"
        );
    }

    #[test]
    fn spacing_and_port_equivalence_grounds_claims_across_witnesses() {
        let draft = "---\ntype: note\ndescription: Cached query latency 2200ms on port 8080\n---\n# Summary\n\nBudget is 64 KiB with 0600 mode and 95% pass rate.\n";
        let witness = "Observed 2200 ms p95 on http://localhost:8080 with 64KiB buffer, 0o600 socket, 95 % precision.";
        let report = verify_claim_grounding(draft, &[witness]);
        assert!(report.is_grounded(), "unexpected ungrounded: {report:?}");
        assert_eq!(report.checked_claims, 5);
        assert_eq!(report.grounded_claims, 5);

        let hallucinated = "---\ntype: note\n---\n# Summary\n\nLatency is 2200ms and throughput is 420ms with 0777 mode.\n";
        let report2 = verify_claim_grounding(hallucinated, &[witness]);
        assert!(!report2.is_grounded());
        let ungrounded_keys: Vec<&str> = report2
            .ungrounded
            .iter()
            .map(|c| c.canonical.as_str())
            .collect();
        assert_eq!(ungrounded_keys, vec!["420ms", "octal:0777"]);
    }

    #[test]
    fn review_regressions_sentence_ports_octal_percent_ipv6_nbsp_frontmatter_and_bits() {
        // Sentence-final ports, bare `:8080`, `[::1]:443`, multi-space & NBSP durations, `0600%`, `chmod 0000`
        let text = "Listening on 127.0.0.1:9999. Also http://localhost:8080. Standalone :3000 and [::1]:443. Latency 450  ms and 250\u{00A0}ms. Ratio 0600% and chmod 0000.";
        let keys: Vec<String> = extract_numeric_claims(text)
            .into_iter()
            .map(|c| c.canonical)
            .collect();
        assert_eq!(
            keys,
            vec![
                "port:9999",
                "port:8080",
                "port:3000",
                "port:443",
                "450ms",
                "250ms",
                "600%",
                "octal:0000",
            ]
        );

        // False-positive guards: `[ref]:42`, `[[note]]:80`, `arr[0]:12`, `0600,000 ms`, mixed-case `10 Mb` (megabit)
        let bad_prose =
            "See [ref]:42 and [[note]]:80 and arr[0]:12 and 0600,000 ms and bandwidth 10 Mb.";
        assert!(
            extract_numeric_claims(bad_prose).is_empty(),
            "got {:?}",
            extract_numeric_claims(bad_prose)
        );

        // Frontmatter recursive scanning catches hallucinated `rationale` / custom numeric fields
        // while ignoring structural metadata (`rejected_at`, `provenance`, `sha256`).
        let fm_draft = "---\ntype: note\nrationale: Timeout is 450ms\nrejected_at: \"2026-12-19\"\nprovenance: \"conv-0600:1\"\n---\n# Clean body\n";
        let fm_report = verify_claim_grounding(fm_draft, &["No metrics here"]);
        let fm_keys: Vec<&str> = fm_report
            .ungrounded
            .iter()
            .map(|c| c.canonical.as_str())
            .collect();
        assert_eq!(fm_keys, vec!["450ms"]);
    }
}
