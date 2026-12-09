//! Pure-domain recurring error-signature normalization & aggregation (`Wave 45B`, `0` I/O, Miri-clean).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub const ERROR_FIX_EXTRACT_SCHEMA_VERSION: &str = "2brain.extract-error-fixes/v1";
pub const DEFAULT_ERROR_ROOT_CAUSE: &str = "Pending diagnosis from recurring logs";
pub const DEFAULT_ERROR_FIX: &str = "Pending verified fix";

/// One parsed error occurrence ready for signature normalization and grouping.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExtractedErrorEvent {
    pub raw_signature: String,
    pub title: Option<String>,
    pub symptom: Option<String>,
    pub root_cause: Option<String>,
    pub fix: Option<String>,
    pub verification: Option<String>,
    pub component: String,
    pub occurrences: usize,
    pub tags: Vec<String>,
}

/// Canonical recurring `error-fix` atom emitted to JSONL or direct `2brain ingest`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ErrorFixAtom {
    pub error_signature: String,
    pub title: String,
    pub symptom: String,
    pub root_cause: String,
    pub fix: String,
    pub component: String,
    pub occurrences: usize,
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<String>,
}

/// Template matcher: `d`=digit, `h`=hex, `T`=`T`|` `, `S`=`+`|`-`, other bytes match literally.
fn matches_template(bytes: &[u8], template: &[u8]) -> bool {
    if bytes.len() < template.len() {
        return false;
    }
    bytes.iter().zip(template.iter()).all(|(&b, &t)| match t {
        b'd' => b.is_ascii_digit(),
        b'h' => b.is_ascii_hexdigit(),
        b'T' => matches!(b, b'T' | b' '),
        b'S' => matches!(b, b'+' | b'-'),
        lit => b == lit,
    })
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn has_word_boundary_after(bytes: &[u8], end: usize) -> bool {
    end == bytes.len() || !is_word_byte(bytes[end])
}

/// Pure-Rust normalization stripping UUIDs, ISO timestamps, `0x` hex addresses,
/// `:#<digits>`, `>=4`-digit integers, and collapsing whitespace (`<= 240` chars).
#[must_use]
pub fn normalize_error_signature(raw: &str) -> String {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    let mut out = String::with_capacity(bytes.len().min(256));
    let mut i = 0usize;
    let mut last_space = true;

    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
            i += 1;
            continue;
        }
        if let Some((repl, len)) = match_volatile_token(bytes, i) {
            out.push_str(repl);
            last_space = false;
            i += len;
            continue;
        }
        let ch = trimmed[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        last_space = false;
        i += ch.len_utf8();
    }

    truncate_chars(out.trim(), 240)
}

fn match_volatile_token(bytes: &[u8], i: usize) -> Option<(&'static str, usize)> {
    let at_boundary = i == 0 || !is_word_byte(bytes[i - 1]);
    if at_boundary {
        if is_uuid_at(bytes, i) {
            return Some(("<uuid>", 36));
        }
        if let Some(len) = iso_timestamp_len(bytes, i) {
            return Some(("<ts>", len));
        }
        if let Some(len) = hex_literal_len(bytes, i) {
            return Some(("<hex>", len));
        }
        if let Some(len) = digit_run_len(bytes, i, 4) {
            return Some(("<num>", len));
        }
    }
    if is_prefixed_number(bytes, i) {
        return digit_run_len(bytes, i, 1).map(|len| ("<num>", len));
    }
    None
}

fn is_prefixed_number(bytes: &[u8], i: usize) -> bool {
    i > 0 && matches!(bytes[i - 1], b':' | b'#')
}

fn is_uuid_at(b: &[u8], i: usize) -> bool {
    const UUID_TMPL: &[u8] = b"hhhhhhhh-hhhh-hhhh-hhhh-hhhhhhhhhhhh";
    matches_template(&b[i..], UUID_TMPL) && has_word_boundary_after(b, i + UUID_TMPL.len())
}

fn iso_timestamp_len(b: &[u8], i: usize) -> Option<usize> {
    const ISO_TMPL: &[u8] = b"dddd-dd-ddTdd:dd:dd";
    let s = &b[i..];
    if !matches_template(s, ISO_TMPL) {
        return None;
    }
    let mut len = ISO_TMPL.len();
    len += fractional_seconds_len(&s[len..]);
    len += tz_suffix_len(&s[len..]);
    has_word_boundary_after(b, i + len).then_some(len)
}

fn fractional_seconds_len(s: &[u8]) -> usize {
    if s.first() != Some(&b'.') {
        return 0;
    }
    let digits = s[1..].iter().take_while(|c| c.is_ascii_digit()).count();
    if digits > 0 { 1 + digits } else { 0 }
}

fn tz_suffix_len(s: &[u8]) -> usize {
    if s.first() == Some(&b'Z') {
        return 1;
    }
    if matches_template(s, b"Sdd:dd") {
        return 6;
    }
    if matches_template(s, b"Sdddd") {
        return 5;
    }
    0
}

fn hex_literal_len(b: &[u8], i: usize) -> Option<usize> {
    let s = &b[i..];
    if !matches!(s, [b'0', b'x' | b'X', _, ..]) {
        return None;
    }
    let digits = s[2..].iter().take_while(|c| c.is_ascii_hexdigit()).count();
    let len = 2 + digits;
    (digits > 0 && has_word_boundary_after(b, i + len)).then_some(len)
}

fn digit_run_len(b: &[u8], i: usize, min_digits: usize) -> Option<usize> {
    let digits = b[i..].iter().take_while(|c| c.is_ascii_digit()).count();
    (digits >= min_digits && has_word_boundary_after(b, i + digits)).then_some(digits)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

/// Returns true when a JSONL `level`/`severity` string denotes an error-class log entry.
#[must_use]
pub fn is_error_log_level(level: &str) -> bool {
    matches!(
        level.trim().to_ascii_lowercase().as_str(),
        "error" | "err" | "fatal" | "critical" | "crit" | "panic" | "severe"
    )
}

/// Match a plain-text log line against the 3 built-in rules (`ERROR/FATAL/CRITICAL`,
/// `rustc error[E...]`, and Python `*Error/*Exception:`).
#[must_use]
pub fn match_builtin_error_line(line: &str) -> Option<ExtractedErrorEvent> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    match_service_error(trimmed)
        .or_else(|| match_rustc_error(trimmed))
        .or_else(|| match_python_error(trimmed))
}

fn build_rule_event(
    raw_signature: String,
    component: String,
    symptom: &str,
    tags: &[&str],
) -> ExtractedErrorEvent {
    ExtractedErrorEvent {
        raw_signature,
        title: None,
        symptom: Some(symptom.to_owned()),
        root_cause: Some("Recurring failure matched from logs".to_owned()),
        fix: Some("Document root cause and verified mitigation".to_owned()),
        verification: None,
        component,
        occurrences: 1,
        tags: tags.iter().map(|s| (*s).to_owned()).collect(),
    }
}

fn match_service_error(line: &str) -> Option<ExtractedErrorEvent> {
    for marker in ["ERROR ", "FATAL ", "CRITICAL "] {
        let Some(pos) = line.find(marker) else {
            continue;
        };
        if pos > 0 && !line.as_bytes()[pos - 1].is_ascii_whitespace() {
            continue;
        }
        let rest = line[pos + marker.len()..].trim_start();
        let (component, message) = parse_bracket_component(rest, "service");
        if !message.is_empty() {
            return Some(build_rule_event(
                message.to_owned(),
                component,
                "Service error log entry",
                &["ops", "error"],
            ));
        }
    }
    None
}

fn parse_bracket_component<'a>(rest: &'a str, fallback: &str) -> (String, &'a str) {
    if let Some(after_open) = rest.strip_prefix('[')
        && let Some(close) = after_open.find(']')
    {
        let comp = after_open[..close].trim();
        let msg = after_open[close + 1..].trim();
        if !comp.is_empty() {
            return (comp.to_owned(), msg);
        }
    }
    (fallback.to_owned(), rest.trim())
}

fn match_rustc_error(line: &str) -> Option<ExtractedErrorEvent> {
    let after = strip_leading_iso_prefix(line).strip_prefix("error")?;
    let (code, msg) = parse_rustc_code_and_msg(after)?;
    if msg.is_empty() {
        return None;
    }
    let raw_sig = match code {
        Some(c) => format!("{c}: {msg}"),
        None => msg.to_owned(),
    };
    Some(build_rule_event(
        raw_sig,
        "rustc".to_owned(),
        "Rust compiler failure",
        &["rust", "build"],
    ))
}

fn parse_rustc_code_and_msg(after: &str) -> Option<(Option<&str>, &str)> {
    let Some(br) = after.strip_prefix('[') else {
        return after.strip_prefix(": ").map(|m| (None, m.trim()));
    };
    let close = br.find("]: ")?;
    let code_str = &br[..close];
    if !matches_template(code_str.as_bytes(), b"Edddd") || code_str.len() != 5 {
        return None;
    }
    Some((Some(code_str), br[close + 3..].trim()))
}

fn strip_leading_iso_prefix(line: &str) -> &str {
    if matches_template(line.as_bytes(), b"dddd-dd-dd")
        && let Some(sp) = line.find(char::is_whitespace)
    {
        return line[sp..].trim_start();
    }
    line
}

fn is_python_exc_ident(code: &str) -> bool {
    let first_upper = code.starts_with(|c: char| c.is_ascii_uppercase());
    let suffix_ok = code.ends_with("Error") || code.ends_with("Exception");
    first_upper && suffix_ok && code.bytes().all(is_word_byte)
}

fn match_python_error(line: &str) -> Option<ExtractedErrorEvent> {
    let (code, msg) = line.split_once(": ")?;
    let msg = msg.trim();
    if !is_python_exc_ident(code) || msg.is_empty() {
        return None;
    }
    Some(build_rule_event(
        format!("{code}: {msg}"),
        "python".to_owned(),
        "Python runtime exception",
        &["python", "runtime"],
    ))
}

/// Group normalized error events deterministically in first-seen order and filter by `min_occurrences`.
#[must_use]
pub fn aggregate_error_fix_atoms(
    events: &[ExtractedErrorEvent],
    min_occurrences: usize,
) -> Vec<ErrorFixAtom> {
    let mut index: BTreeMap<String, usize> = BTreeMap::new();
    let mut buckets: Vec<ErrorFixAtom> = Vec::new();

    for ev in events {
        let sig = normalize_error_signature(&ev.raw_signature);
        if sig.is_empty() {
            continue;
        }
        let occ = ev.occurrences.max(1);
        if let Some(&pos) = index.get(&sig) {
            merge_into_atom(&mut buckets[pos], ev, occ);
        } else {
            index.insert(sig.clone(), buckets.len());
            buckets.push(new_error_fix_atom(sig, ev, occ));
        }
    }

    buckets
        .into_iter()
        .filter(|a| a.occurrences >= min_occurrences)
        .collect()
}

fn new_error_fix_atom(sig: String, ev: &ExtractedErrorEvent, occ: usize) -> ErrorFixAtom {
    let title = ev
        .title
        .clone()
        .unwrap_or_else(|| format!("{}: {}", ev.component, truncate_chars(&sig, 80)));
    let symptom = ev
        .symptom
        .clone()
        .unwrap_or_else(|| truncate_chars(ev.raw_signature.trim(), 200));
    let tags = if ev.tags.is_empty() {
        vec!["error-fix".to_owned()]
    } else {
        ev.tags.clone()
    };
    ErrorFixAtom {
        error_signature: sig,
        title,
        symptom,
        root_cause: ev
            .root_cause
            .clone()
            .unwrap_or_else(|| DEFAULT_ERROR_ROOT_CAUSE.to_owned()),
        fix: ev
            .fix
            .clone()
            .unwrap_or_else(|| DEFAULT_ERROR_FIX.to_owned()),
        component: ev.component.clone(),
        occurrences: occ,
        tags,
        verification: ev.verification.clone(),
    }
}

fn merge_into_atom(atom: &mut ErrorFixAtom, ev: &ExtractedErrorEvent, occ: usize) {
    atom.occurrences = atom.occurrences.saturating_add(occ);
    if atom.root_cause == DEFAULT_ERROR_ROOT_CAUSE
        && let Some(ref rc) = ev.root_cause
    {
        atom.root_cause = rc.clone();
    }
    if atom.fix == DEFAULT_ERROR_FIX
        && let Some(ref fx) = ev.fix
    {
        atom.fix = fx.clone();
    }
    if atom.verification.is_none()
        && let Some(ref v) = ev.verification
    {
        atom.verification = Some(v.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_and_aggregate_error_fixes_matches_python_contract() {
        let lines = [
            "2026-11-28T10:00:01Z ERROR [tb-ipc] tls error: handshake failed on fd 10234",
            "2026-11-28T10:05:19Z ERROR [tb-ipc] tls error: handshake failed on fd 59812",
            "2026-11-28T10:06:00Z ERROR [tb-ipc] one-off timeout 0xdeadbeef",
            "error[E0308]: mismatched types on line:42 uuid 550e8400-e29b-41d4-a716-446655440000",
            "error[E0308]: mismatched types on line:99 uuid 11111111-2222-3333-4444-555555555555",
        ];
        let events: Vec<ExtractedErrorEvent> = lines
            .iter()
            .filter_map(|l| match_builtin_error_line(l))
            .collect();
        let atoms = aggregate_error_fix_atoms(&events, 2);
        assert_eq!(atoms.len(), 2);
        assert_eq!(atoms[0].component, "tb-ipc");
        assert_eq!(atoms[0].occurrences, 2);
        assert!(atoms[0].error_signature.contains("<num>"));
        assert_eq!(atoms[1].component, "rustc");
        assert!(atoms[1].error_signature.contains("<uuid>"));
        assert!(atoms[1].error_signature.contains("line:<num>"));
    }
}
