//! Deterministic text sanitizers for staged note rewrites.
//!
//! All functions are pure string transforms. They never invent MOC names or paths: remaps come
//! from caller-supplied maps and section names from caller-supplied headings.

use std::collections::{BTreeMap, BTreeSet};

use saphyr::{LoadableYamlNode, Yaml};
use tb_syntax::FrontmatterValue;
use thiserror::Error;

/// Frontmatter sanitization failure.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SanitizeError {
    /// The staged text has no frontmatter block.
    #[error("staged note has no frontmatter block")]
    MissingFrontmatter,
    /// The opening `---` has no closing fence.
    #[error("frontmatter block is not terminated")]
    UnterminatedFrontmatter,
    /// The sanitized frontmatter still fails to parse.
    #[error("sanitized frontmatter is still invalid: {0}")]
    InvalidFrontmatter(String),
}

/// Keys restored from the original note when a `type: claim` rewrite drops them.
const CLAIM_PRESERVED_KEYS: [&str; 2] = ["target", "evidence"];

struct Fence<'a> {
    /// Opening fence line including its line ending.
    open: &'a str,
    /// YAML between the fences.
    yaml: &'a str,
    /// Closing fence line and everything after it.
    tail: &'a str,
}

fn line_content(line: &str) -> &str {
    line.trim_end_matches('\n').trim_end_matches('\r')
}

fn split_fence(text: &str) -> Result<Fence<'_>, SanitizeError> {
    let mut lines = text.split_inclusive('\n');
    let open = lines.next().ok_or(SanitizeError::MissingFrontmatter)?;
    if line_content(open) != "---" {
        return Err(SanitizeError::MissingFrontmatter);
    }
    let mut offset = open.len();
    for line in lines {
        if line_content(line) == "---" {
            return Ok(Fence {
                open: &text[..open.len()],
                yaml: &text[open.len()..offset],
                tail: &text[offset..],
            });
        }
        offset += line.len();
    }
    Err(SanitizeError::UnterminatedFrontmatter)
}

/// Split `key: value` at column 0. Returns `(key, value_without_eol, eol)`.
fn split_top_level(line: &str) -> Option<(&str, &str, &str)> {
    let content = line_content(line);
    let eol = &line[content.len()..];
    let colon = content.find(':')?;
    let key = &content[..colon];
    if key.is_empty()
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return None;
    }
    let rest = &content[colon + 1..];
    if !rest.is_empty() && !rest.starts_with(' ') {
        return None;
    }
    Some((key, rest.trim(), eol))
}

fn is_valid_flow_mapping(value: &str) -> bool {
    matches!(
        Yaml::load_from_str(value).map(|docs| docs.into_iter().next()),
        Ok(Some(Yaml::Mapping(_)))
    )
}

fn needs_quoting(value: &str) -> bool {
    let Some(first) = value.chars().next() else {
        return false;
    };
    if matches!(
        first,
        '"' | '\'' | '[' | '|' | '>' | '&' | '*' | '!' | '%' | '@' | '`' | '#'
    ) {
        return false;
    }
    if first == '{' {
        return !is_valid_flow_mapping(value);
    }
    value.contains(": ") || value.ends_with(':') || value.contains(" #")
}

fn quote_scalar(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        if matches!(ch, '"' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

fn quote_yaml_lines(yaml: &str) -> String {
    let mut out = String::with_capacity(yaml.len() + 8);
    for line in yaml.split_inclusive('\n') {
        match split_top_level(line) {
            Some((key, value, eol)) if needs_quoting(value) => {
                out.push_str(key);
                out.push_str(": ");
                out.push_str(&quote_scalar(value));
                out.push_str(eol);
            }
            _ => out.push_str(line),
        }
    }
    out
}

/// Lines of the top-level `key` block: the key line plus indented / `- ` continuation lines.
fn key_block_range(lines: &[&str], key: &str) -> Option<(usize, usize)> {
    let start = lines
        .iter()
        .position(|line| split_top_level(line).is_some_and(|(k, _, _)| k == key))?;
    let mut end = start + 1;
    let mut last_content = start + 1;
    while end < lines.len() {
        let content = line_content(lines[end]);
        if content.trim().is_empty() {
            end += 1;
            continue;
        }
        if content.starts_with(' ') || content.starts_with('\t') || content.starts_with("- ") {
            end += 1;
            last_content = end;
            continue;
        }
        break;
    }
    Some((start, last_content))
}

fn parse_front(text: &str) -> Result<tb_syntax::ParsedDocument, SanitizeError> {
    let parsed = tb_syntax::parse_document(text.as_bytes())
        .map_err(|e| SanitizeError::InvalidFrontmatter(e.to_string()))?;
    if let Some(err) = &parsed.frontmatter_error {
        return Err(SanitizeError::InvalidFrontmatter(err.clone()));
    }
    if parsed.frontmatter.is_none() {
        return Err(SanitizeError::MissingFrontmatter);
    }
    Ok(parsed)
}

fn is_dropped(value: Option<&FrontmatterValue>) -> bool {
    match value {
        None | Some(FrontmatterValue::Null) => true,
        Some(FrontmatterValue::String(s)) => s.trim().is_empty(),
        Some(FrontmatterValue::Seq(items)) => items.is_empty(),
        Some(_) => false,
    }
}

/// Repair staged frontmatter and verify that it parses.
///
/// 1. Unquoted top-level scalars containing `: `, a trailing `:`, ` #`, or an invalid `{…}` are
///    double-quoted.
/// 2. For `type: claim`, `target` / `evidence` that the rewrite dropped (absent, null, empty) are
///    restored verbatim from `orig`.
/// 3. The result must round-trip through [`tb_syntax::parse_document`] without a frontmatter error.
///
/// # Errors
/// [`SanitizeError`] when the staged text has no complete frontmatter block or the repaired block
/// is still not valid YAML.
pub fn sanitize_frontmatter(staged: &str, orig: &str) -> Result<String, SanitizeError> {
    let fence = split_fence(staged)?;
    let mut yaml = quote_yaml_lines(fence.yaml);

    let candidate = format!("{}{}{}", fence.open, yaml, fence.tail);
    let parsed = parse_front(&candidate)?;
    if parsed.declared_type.as_deref() == Some("claim")
        && let Ok(orig_fence) = split_fence(orig)
        && let Ok(orig_parsed) = parse_front(orig)
    {
        let staged_map = parsed.frontmatter.unwrap_or_default();
        let orig_map = orig_parsed.frontmatter.unwrap_or_default();
        let orig_lines: Vec<&str> = orig_fence.yaml.split_inclusive('\n').collect();
        for key in CLAIM_PRESERVED_KEYS {
            if !is_dropped(staged_map.get(key)) || is_dropped(orig_map.get(key)) {
                continue;
            }
            let Some((start, end)) = key_block_range(&orig_lines, key) else {
                continue;
            };
            let mut staged_lines: Vec<&str> = yaml.split_inclusive('\n').collect();
            if let Some((s, e)) = key_block_range(&staged_lines, key) {
                staged_lines.drain(s..e);
            }
            let mut rebuilt: String = staged_lines.concat();
            if !rebuilt.is_empty() && !rebuilt.ends_with('\n') {
                rebuilt.push('\n');
            }
            for line in &orig_lines[start..end] {
                rebuilt.push_str(line_content(line));
                rebuilt.push('\n');
            }
            yaml = rebuilt;
        }
    }

    let result = format!("{}{}{}", fence.open, yaml, fence.tail);
    parse_front(&result)?;
    Ok(result)
}

// ---------------------------------------------------------------------------------------------
// Line / heading / wikilink helpers
// ---------------------------------------------------------------------------------------------

/// `true` for lines outside frontmatter and fenced code blocks.
fn structural_flags(lines: &[&str]) -> Vec<bool> {
    let mut flags = vec![true; lines.len()];
    let mut start = 0;
    if lines.first().is_some_and(|l| line_content(l) == "---")
        && let Some(close) = lines[1..].iter().position(|l| line_content(l) == "---")
    {
        for flag in &mut flags[..=close + 1] {
            *flag = false;
        }
        start = close + 2;
    }
    let mut fence: Option<char> = None;
    for index in start..lines.len() {
        let trimmed = line_content(lines[index]).trim_start();
        let marker = if trimmed.starts_with("```") {
            Some('`')
        } else if trimmed.starts_with("~~~") {
            Some('~')
        } else {
            None
        };
        match (fence, marker) {
            (None, Some(m)) => {
                fence = Some(m);
                flags[index] = false;
            }
            (Some(open), Some(m)) if open == m => {
                fence = None;
                flags[index] = false;
            }
            (Some(_), _) => flags[index] = false,
            (None, None) => {}
        }
    }
    flags
}

fn heading_of(line: &str) -> Option<(usize, &str)> {
    let content = line_content(line);
    let level = content.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&level) || !content[level..].starts_with(' ') {
        return None;
    }
    Some((level, content[level..].trim().trim_end_matches('#').trim()))
}

fn find_section(lines: &[&str], flags: &[bool], heading_text: &str) -> Option<(usize, usize)> {
    let (start, level) = lines.iter().enumerate().find_map(|(i, line)| {
        let (level, text) = heading_of(line)?;
        (flags[i] && text.eq_ignore_ascii_case(heading_text)).then_some((i, level))
    })?;
    let end = (start + 1..lines.len())
        .find(|&i| flags[i] && heading_of(lines[i]).is_some_and(|(l, _)| l <= level))
        .unwrap_or(lines.len());
    Some((start, end))
}

/// Byte ranges of wikilink target segments (before `|`, `#`, `^`) within `line`.
fn wikilink_target_ranges(line: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut cursor = 0;
    while let Some(rel) = line[cursor..].find("[[") {
        let inner_start = cursor + rel + 2;
        let Some(close_rel) = line[inner_start..].find("]]") else {
            break;
        };
        let inner_end = inner_start + close_rel;
        let inner = &line[inner_start..inner_end];
        let target_len = inner.find(['|', '#', '^']).unwrap_or(inner.len());
        ranges.push((inner_start, inner_start + target_len));
        cursor = inner_end + 2;
    }
    ranges
}

fn normalize_moc_stem(target: &str) -> &str {
    let base = target.split("::").next().unwrap_or(target);
    let base = base.split(':').next().unwrap_or(base).trim();
    base.rsplit('/').next().unwrap_or(base).trim()
}

fn wikilink_targets(line: &str) -> Vec<String> {
    wikilink_target_ranges(line)
        .into_iter()
        .map(|(s, e)| normalize_moc_stem(&line[s..e]).to_owned())
        .collect()
}

fn rewrite_wikilinks(line: &str, mut replace: impl FnMut(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(line.len());
    let mut cursor = 0;
    for (start, end) in wikilink_target_ranges(line) {
        let raw = &line[start..end];
        let trimmed = raw.trim();
        if let Some(new_target) = replace(trimmed) {
            out.push_str(&line[cursor..start]);
            let lead = &raw[..raw.len() - raw.trim_start().len()];
            let trail = &raw[raw.trim_end().len()..];
            out.push_str(lead);
            out.push_str(&new_target);
            out.push_str(trail);
            cursor = end;
        }
    }
    out.push_str(&line[cursor..]);
    out
}

// ---------------------------------------------------------------------------------------------
// MOC remapping
// ---------------------------------------------------------------------------------------------

/// Follow `map` transitively; `None` when `name` is unmapped or the chain loops.
fn resolve_remap<'a>(name: &'a str, map: &'a BTreeMap<String, String>) -> Option<&'a str> {
    let mut current = name;
    let mut seen = BTreeSet::new();
    while let Some(next) = map.get(current) {
        if !seen.insert(current) {
            return None;
        }
        current = next;
    }
    (current != name).then_some(current)
}

fn remap_line_links(line: &str, map: &BTreeMap<String, String>, count: &mut usize) -> String {
    rewrite_wikilinks(line, |target| {
        let new = resolve_remap(target, map)?;
        *count += 1;
        Some(new.to_owned())
    })
}

/// Remap one `topics:` item (wikilink or bare stem) and return its dedup identity.
fn remap_topic_item(
    item: &str,
    map: &BTreeMap<String, String>,
    count: &mut usize,
) -> (String, String) {
    if item.contains("[[") {
        let rewritten = remap_line_links(item, map, count);
        let identity = wikilink_targets(&rewritten).join("|");
        return (rewritten, identity);
    }
    let bare = item.trim().trim_matches(['"', '\'']);
    if let Some(new) = resolve_remap(bare, map)
        && let Some(pos) = item.find(bare)
    {
        *count += 1;
        let rewritten = format!("{}{}{}", &item[..pos], new, &item[pos + bare.len()..]);
        return (rewritten, new.to_owned());
    }
    (item.to_owned(), bare.to_owned())
}

fn remap_topics_yaml(yaml: &str, map: &BTreeMap<String, String>, count: &mut usize) -> String {
    let lines: Vec<&str> = yaml.split_inclusive('\n').collect();
    let Some((start, end)) = key_block_range(&lines, "topics") else {
        return yaml.to_owned();
    };
    let mut out = String::with_capacity(yaml.len());
    for line in &lines[..start] {
        out.push_str(line);
    }
    let (_, inline, eol) = split_top_level(lines[start]).unwrap_or(("topics", "", "\n"));
    if inline.starts_with('[') && inline.ends_with(']') {
        let inner = &inline[1..inline.len() - 1];
        let mut seen = BTreeSet::new();
        let mut kept = Vec::new();
        for raw in inner.split(',') {
            if raw.trim().is_empty() {
                continue;
            }
            let (rewritten, identity) = remap_topic_item(raw.trim(), map, count);
            if seen.insert(identity) {
                kept.push(rewritten);
            }
        }
        out.push_str("topics: [");
        out.push_str(&kept.join(", "));
        out.push(']');
        out.push_str(eol);
    } else {
        out.push_str(lines[start]);
        let mut seen = BTreeSet::new();
        for line in &lines[start + 1..end] {
            let content = line_content(line);
            let trimmed = content.trim_start();
            let Some(item) = trimmed.strip_prefix("- ") else {
                out.push_str(line);
                continue;
            };
            let indent = &content[..content.len() - trimmed.len()];
            let (rewritten, identity) = remap_topic_item(item, map, count);
            if seen.insert(identity) {
                out.push_str(indent);
                out.push_str("- ");
                out.push_str(&rewritten);
                out.push_str(&line[content.len()..]);
            }
        }
    }
    for line in &lines[end..] {
        out.push_str(line);
    }
    out
}

/// Replace superseded MOC names using `map` (old stem → new stem).
///
/// Applies to frontmatter `topics:` (block or flow lists, wikilinks or bare stems, with duplicate
/// entries collapsed after the remap) and to body wikilinks outside fenced code. Aliases, heading
/// anchors and block ids are preserved. Chains (`a → b → c`) resolve to the final name; cycles are
/// left untouched. Returns the new text and the number of replaced references.
#[must_use]
pub fn remap_superseded_mocs(text: &str, map: &BTreeMap<String, String>) -> (String, usize) {
    if map.is_empty() {
        return (text.to_owned(), 0);
    }
    let mut count = 0;
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let flags = structural_flags(&lines);
    let mut out = String::with_capacity(text.len());

    let mut body_start = 0;
    if let Ok(fence) = split_fence(text) {
        out.push_str(fence.open);
        out.push_str(&remap_topics_yaml(fence.yaml, map, &mut count));
        let closing = fence.tail.split_inclusive('\n').next().unwrap_or("");
        out.push_str(closing);
        body_start = lines.len() - fence.tail.split_inclusive('\n').count() + 1;
    }
    for index in body_start..lines.len() {
        if flags[index] {
            out.push_str(&remap_line_links(lines[index], map, &mut count));
        } else {
            out.push_str(lines[index]);
        }
    }
    (out, count)
}

// ---------------------------------------------------------------------------------------------
// Section bullet helpers
// ---------------------------------------------------------------------------------------------

/// Heading text of the section whose bullets `preserve_related_bullets` carries over.
const RELATED_HEADING: &str = "Related";

fn bullet_key(line: &str) -> String {
    let mut targets = wikilink_targets(line);
    if targets.is_empty() {
        return line_content(line)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
    }
    targets.sort();
    targets.join("|")
}

fn is_bullet(line: &str) -> bool {
    let trimmed = line_content(line).trim_start();
    trimmed.starts_with("- ") || trimmed.starts_with("* ")
}

fn section_bullets<'a>(text: &'a str, heading: &str) -> Vec<&'a str> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let flags = structural_flags(&lines);
    match find_section(&lines, &flags, heading) {
        Some((start, end)) => lines[start + 1..end]
            .iter()
            .enumerate()
            .filter(|(i, line)| flags[start + 1 + i] && is_bullet(line))
            .map(|(_, line)| line_content(line))
            .collect(),
        None => Vec::new(),
    }
}

/// Insert bullets at the end of the named section, creating it (level 2) when absent.
fn insert_bullets(text: &str, heading: &str, bullets: &[String]) -> String {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let flags = structural_flags(&lines);
    let mut out =
        String::with_capacity(text.len() + bullets.iter().map(String::len).sum::<usize>() + 16);
    if let Some((start, end)) = find_section(&lines, &flags, heading) {
        let at = (start + 1..end)
            .rev()
            .find(|&i| !line_content(lines[i]).trim().is_empty())
            .map_or(start + 1, |i| i + 1);
        for line in &lines[..at] {
            out.push_str(line);
        }
        if !out.ends_with('\n') {
            out.push('\n');
        }
        for bullet in bullets {
            out.push_str(bullet);
            out.push('\n');
        }
        for line in &lines[at..] {
            out.push_str(line);
        }
        return out;
    }
    out.push_str(text);
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str("## ");
    out.push_str(heading);
    out.push_str("\n\n");
    for bullet in bullets {
        out.push_str(bullet);
        out.push('\n');
    }
    out
}

/// Carry `## Related` bullets that a rewrite dropped from `live` into `staged`.
///
/// Bullets match by wikilink target set (or normalized text when unlinked). Missing ones are
/// appended in live order to the staged Related section, which is created when absent. Returns the
/// new text and the number of restored bullets.
#[must_use]
pub fn preserve_related_bullets(staged: &str, live: &str) -> (String, usize) {
    let have: BTreeSet<String> = section_bullets(staged, RELATED_HEADING)
        .into_iter()
        .map(bullet_key)
        .collect();
    let mut seen = have;
    let missing: Vec<String> = section_bullets(live, RELATED_HEADING)
        .into_iter()
        .filter(|bullet| seen.insert(bullet_key(bullet)))
        .map(str::to_owned)
        .collect();
    if missing.is_empty() {
        return (staged.to_owned(), 0);
    }
    let count = missing.len();
    (insert_bullets(staged, RELATED_HEADING, &missing), count)
}

/// Append `(stem, description)` entries to a MOC section, skipping stems already linked anywhere
/// in the MOC and duplicates within `entries`. The section (`section_heading`, with or without
/// leading `#`) is created at level 2 when absent. Returns the new text and entries added.
#[must_use]
pub fn append_moc_entries_dedup(
    moc_text: &str,
    section_heading: &str,
    entries: &[(String, String)],
) -> (String, usize) {
    let heading = section_heading.trim().trim_start_matches('#').trim();
    let mut seen: BTreeSet<String> = moc_text.lines().flat_map(wikilink_targets).collect();
    let bullets: Vec<String> = entries
        .iter()
        .filter_map(|(stem, description)| {
            let stem = stem.trim();
            let norm = normalize_moc_stem(stem);
            if stem.is_empty() || norm.is_empty() || !seen.insert(norm.to_owned()) {
                return None;
            }
            let description = description.split_whitespace().collect::<Vec<_>>().join(" ");
            Some(if description.is_empty() {
                format!("- [[{stem}]]")
            } else {
                format!("- [[{stem}]] — {description}")
            })
        })
        .collect();
    if bullets.is_empty() || heading.is_empty() {
        return (moc_text.to_owned(), 0);
    }
    let count = bullets.len();
    (insert_bullets(moc_text, heading, &bullets), count)
}

const PLACEHOLDER_WORDS: &[&str] = &["todo", "tbd", "fixme", "wip", "stub", "placeholder"];

/// Deterministic pre-judge substance & placeholder gate preventing 80% false-positive rate on
/// empty or placeholder-only notes. Pure-domain (`0` I/O, Miri-clean).
///
/// # Errors
/// Returns a machine-readable hold reason (`empty_note_body`, `placeholder_note_body`, or
/// `insufficient_note_substance`) when the note lacks meaningful body content.
pub fn check_note_substance(raw_text: &str) -> Result<(), &'static str> {
    let Ok(parsed) = tb_syntax::parse_document(raw_text.as_bytes()) else {
        return Err("insufficient_note_substance");
    };
    let body = raw_text.get(parsed.body_offset..).unwrap_or(raw_text);
    let words: Vec<String> = body
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .flat_map(|l| {
            l.trim_start_matches(['-', '*', '>', ' '])
                .split_whitespace()
        })
        .map(|tok| {
            tok.chars()
                .filter(|c| c.is_alphanumeric())
                .collect::<String>()
                .to_ascii_lowercase()
        })
        .filter(|w| !w.is_empty())
        .collect();
    let non_ws_chars: usize = words.iter().map(|w| w.chars().count()).sum();
    if non_ws_chars == 0 {
        return Err("empty_note_body");
    }
    if words
        .iter()
        .all(|w| PLACEHOLDER_WORDS.contains(&w.as_str()))
    {
        return Err("placeholder_note_body");
    }
    let desc_chars = parsed
        .frontmatter
        .as_ref()
        .and_then(|fm| fm.get("description"))
        .and_then(FrontmatterValue::as_str)
        .map_or(0, |s| s.split_whitespace().map(str::len).sum());
    if non_ws_chars < 20 && desc_chars < 10 {
        return Err("insufficient_note_substance");
    }
    Ok(())
}
