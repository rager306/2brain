//! Pure-domain conservative EN + RU suffix stemmer (0 I/O, zero extra deps, Miri-clean).
//!
//! Safety invariants:
//! - `SEM-48` negation tokens are NEVER stemmed, and no affirmative token may stem into a negation
//!   token (e.g., `note`/`notes` must never become `not`).
//! - Tokens containing ASCII digits (`v066`, `e0308`, `fts5`, `sem48`, `sha256`, `f16`) are never
//!   stemmed.
//! - Mixed-script tokens (Latin + Cyrillic) are never stemmed.
//! - Tokens shorter than 4 Unicode scalar values are never stemmed.
//! - Resulting stems must keep at least 3 Unicode scalar values AND at least 1 language vowel.
//! - Cyrillic `ё` is normalized to `е`.

use crate::negation::is_negation_token;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum Script {
    LatinAscii,
    CyrillicRu,
    Other,
}

fn classify_script(s: &str) -> Script {
    let mut has_latin = false;
    let mut has_cyrillic = false;
    for ch in s.chars() {
        if ch.is_ascii_digit() {
            return Script::Other;
        }
        if ch.is_ascii_lowercase() {
            has_latin = true;
        } else if matches!(ch, 'а'..='я' | 'ё') {
            has_cyrillic = true;
        } else {
            return Script::Other;
        }
        if has_latin && has_cyrillic {
            return Script::Other;
        }
    }
    if has_latin {
        Script::LatinAscii
    } else if has_cyrillic {
        Script::CyrillicRu
    } else {
        Script::Other
    }
}

fn is_en_vowel(b: u8) -> bool {
    matches!(b, b'a' | b'e' | b'i' | b'o' | b'u' | b'y')
}

fn has_en_vowel(s: &str) -> bool {
    s.bytes().any(is_en_vowel)
}

fn is_ru_vowel(ch: char) -> bool {
    matches!(
        ch,
        'а' | 'е' | 'ё' | 'и' | 'о' | 'у' | 'ы' | 'э' | 'ю' | 'я'
    )
}

fn has_ru_vowel(s: &str) -> bool {
    s.chars().any(is_ru_vowel)
}

fn is_valid_en_stem(s: &str) -> bool {
    s.len() >= 3 && has_en_vowel(s) && !is_negation_token(s)
}

fn is_valid_ru_stem(s: &str) -> bool {
    s.chars().count() >= 3 && has_ru_vowel(s) && !is_negation_token(s)
}

/// Ordered longest-first RU inflection suffixes (adj/participle, verb, noun).
/// Longer noun endings (`иями`, `ием`, `ией`, `иям`, `иях`) precede shorter 2-char adjective
/// endings (`ем`, `ей`) so `-ие`/`-ия`/`-ием`/`-ии` nominal paradigms collapse identically.
const RU_SUFFIXES: &[&str] = &[
    // len 7
    "ировать", // len 6
    "ившись",
    "ывшись", // len 5
    "вшись",
    "ющими",
    "ящими",
    "ущими",
    "ащими",
    "иться",
    "аться",
    "яться",
    "еться",
    "овать",
    "евать", // len 4
    "иями",  // len 3
    "ему",
    "ому",
    "его",
    "ого",
    "ими",
    "ыми",
    "ают",
    "яют",
    "уют",
    "ете",
    "ите",
    "ешь",
    "ишь",
    "ала",
    "яла",
    "ила",
    "ела",
    "али",
    "яли",
    "или",
    "ели",
    "ать",
    "ять",
    "ить",
    "еть",
    "ями",
    "ами",
    "иям",
    "иях",
    "ием",
    "ией", // len 2
    "ую",
    "юю",
    "ою",
    "ею",
    "ая",
    "яя",
    "ое",
    "ее",
    "ие",
    "ые",
    "ий",
    "ый",
    "ой",
    "ей",
    "ем",
    "им",
    "ым",
    "ом",
    "их",
    "ых",
    "ют",
    "ут",
    "ат",
    "ят",
    "ал",
    "ял",
    "ил",
    "ел",
    "ов",
    "ев",
    "ам",
    "ах",
    "ях",
    "ии",
    "ье",
    "ия",
    "ья",
    "ию",
    "ью", // len 1
    "ы",
    "и",
    "а",
    "я",
    "о",
    "е",
    "у",
    "ю",
    "ь",
];

fn stem_ru(lower: &str) -> String {
    let normalized: String = lower
        .chars()
        .map(|c| if c == 'ё' { 'е' } else { c })
        .collect();

    // Locate RV: byte offset immediately after the first RU vowel.
    let Some(rv_start) = normalized
        .char_indices()
        .find_map(|(idx, ch)| is_ru_vowel(ch).then_some(idx + ch.len_utf8()))
    else {
        return normalized;
    };
    if rv_start >= normalized.len() {
        return normalized;
    }

    let mut work = normalized.as_str();

    // Optional reflexive `ся`/`сь` strictly inside RV.
    for refl in ["ся", "сь"] {
        if let Some(prefix) = work.strip_suffix(refl)
            && prefix.len() >= rv_start
            && is_valid_ru_stem(prefix)
        {
            work = prefix;
            break;
        }
    }

    // Strip longest matching inflection suffix strictly inside RV.
    for &suffix in RU_SUFFIXES {
        if let Some(prefix) = work.strip_suffix(suffix)
            && prefix.len() >= rv_start
            && is_valid_ru_stem(prefix)
        {
            work = prefix;
            break;
        }
    }

    // Deduplicate trailing `нн -> н` when valid.
    if let Some(prefix) = work.strip_suffix("нн") {
        let candidate = format!("{prefix}н");
        if is_valid_ru_stem(&candidate) {
            return candidate;
        }
    }

    work.to_owned()
}

fn undouble_en_consonant(s: &str) -> &str {
    const DOUBLED: &[&str] = &["bb", "dd", "ff", "gg", "mm", "nn", "pp", "rr", "tt"];
    for &pair in DOUBLED {
        if s.ends_with(pair) {
            let trimmed = &s[..s.len() - 1];
            if is_valid_en_stem(trimmed) {
                return trimmed;
            }
        }
    }
    s
}

fn stem_en(lower: &str) -> String {
    let mut s = lower.to_owned();

    // Step 1: conservative plurals.
    if let Some(base) = s.strip_suffix("sses") {
        let cand = format!("{base}ss");
        if is_valid_en_stem(&cand) {
            s = cand;
        }
    } else if let Some(base) = s.strip_suffix("ies") {
        let cand = format!("{base}y");
        if is_valid_en_stem(&cand) {
            s = cand;
        }
    } else if (s.ends_with("xes")
        || s.ends_with("ches")
        || s.ends_with("shes")
        || s.ends_with("zes"))
        && let Some(base) = s.strip_suffix("es")
        && is_valid_en_stem(base)
    {
        s = base.to_owned();
    } else if s.ends_with('s')
        && !s.ends_with("ss")
        && !s.ends_with("us")
        && !s.ends_with("is")
        && !s.ends_with("as")
        && let Some(base) = s.strip_suffix('s')
        && is_valid_en_stem(base)
    {
        s = base.to_owned();
    }

    // Step 2: conservative derivational / verb endings.
    let step2_replaced = if let Some(base) = s.strip_suffix("ational") {
        let cand = format!("{base}at");
        is_valid_en_stem(&cand).then_some(cand)
    } else if let Some(base) = s.strip_suffix("ization") {
        let cand = format!("{base}iz");
        is_valid_en_stem(&cand).then_some(cand)
    } else if let Some(base) = s.strip_suffix("iveness") {
        let cand = format!("{base}iv");
        is_valid_en_stem(&cand).then_some(cand)
    } else if let Some(base) = s.strip_suffix("fulness") {
        let cand = format!("{base}ful");
        is_valid_en_stem(&cand).then_some(cand)
    } else if let Some(base) = s.strip_suffix("ousness") {
        let cand = format!("{base}ous");
        is_valid_en_stem(&cand).then_some(cand)
    } else if let Some(base) = s.strip_suffix("ing") {
        let base = undouble_en_consonant(base);
        is_valid_en_stem(base).then(|| base.to_owned())
    } else if let Some(base) = s.strip_suffix("ed") {
        if base.len() >= 4 && !base.ends_with('e') {
            let base = undouble_en_consonant(base);
            is_valid_en_stem(base).then(|| base.to_owned())
        } else {
            None
        }
    } else if s.ends_with("tion") || s.ends_with("sion") {
        let base = &s[..s.len() - 3];
        (base.len() >= 4 && is_valid_en_stem(base)).then(|| base.to_owned())
    } else {
        let mut found = None;
        for &suf in &["ment", "ness", "able", "ible", "ally", "ly"] {
            if let Some(base) = s.strip_suffix(suf)
                && base.len() >= 4
                && is_valid_en_stem(base)
            {
                found = Some(base.to_owned());
                break;
            }
        }
        found
    };
    if let Some(next) = step2_replaced {
        s = next;
    }

    // Step 3: trailing silent `e` canonicalization (`cache/cached/caching/caches -> cach`,
    // `isolate/isolated/isolation -> isolat`), keeping `>= 4` input chars and valid non-negation
    // stem (`note` does NOT become `not`).
    if s.len() >= 4
        && let Some(base) = s.strip_suffix('e')
        && !base.ends_with('e')
        && is_valid_en_stem(base)
    {
        s = base.to_owned();
    }

    s
}

/// Compute the canonical stem key for an eligible token, returning `Some(stem)` even when the
/// token is already in canonical stem form (e.g., `stem_key("sandbox") == Some("sandbox")`),
/// or `None` when the token is ineligible (negation cue, ASCII digits, mixed scripts, `< 4` chars).
#[must_use]
pub fn stem_key(term: &str) -> Option<String> {
    if term.chars().count() < 4 || is_negation_token(term) {
        return None;
    }
    let lower = if term.is_ascii() {
        term.to_ascii_lowercase()
    } else {
        term.to_lowercase()
    };
    if is_negation_token(&lower) {
        return None;
    }
    let stem = match classify_script(&lower) {
        Script::LatinAscii => {
            let st = stem_en(&lower);
            if !is_valid_en_stem(&st) {
                return None;
            }
            st
        }
        Script::CyrillicRu => {
            let st = stem_ru(&lower);
            if !is_valid_ru_stem(&st) {
                return None;
            }
            st
        }
        Script::Other => return None,
    };
    if is_negation_token(&stem) {
        return None;
    }
    Some(stem)
}

/// Conservatively stem an EN or RU token, returning `Some(stem)` iff the token is eligible and
/// stemming (or `ё -> е` normalization) changed the lowercased surface form.
#[must_use]
pub fn stem_token(term: &str) -> Option<String> {
    let lower = if term.is_ascii() {
        term.to_ascii_lowercase()
    } else {
        term.to_lowercase()
    };
    let stem = stem_key(&lower)?;
    (stem != lower).then_some(stem)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::negation::NEGATION_TOKENS;

    fn assert_same_stem(words: &[&str]) {
        let keys: Vec<Option<String>> = words.iter().map(|w| stem_key(w)).collect();
        let first = keys[0]
            .as_deref()
            .unwrap_or_else(|| panic!("expected stem_key for '{}'", words[0]));
        for (w, k) in words.iter().zip(&keys) {
            assert_eq!(
                k.as_deref(),
                Some(first),
                "expected '{w}' to share stem '{first}', got {k:?}"
            );
        }
    }

    #[test]
    fn t1_ru_and_en_inflections_collapse_and_identifiers_stay_untouched() {
        // RU paradigms
        assert_same_stem(&["песочница", "песочнице", "песочницей", "песочницы"]);
        assert_same_stem(&["забывание", "забывания", "забыванием", "забывании"]);
        assert_same_stem(&["изоляция", "изоляции", "изоляцией", "изоляцию"]);
        assert_same_stem(&["квантовое", "квантового", "квантовому", "квантовым"]);
        assert_same_stem(&["расчёт", "расчет", "расчёта", "расчета"]);
        assert_same_stem(&["поиск", "поиска", "поиску", "поиском", "поиске"]);
        assert_same_stem(&["чтение", "чтения", "чтением", "чтении"]);
        assert_eq!(stem_token("расчёт").as_deref(), Some("расчет"));

        // EN paradigms
        assert_same_stem(&["sandbox", "sandboxes", "sandboxing", "sandboxed"]);
        assert_same_stem(&["cache", "cached", "caching", "caches"]);
        assert_same_stem(&["isolate", "isolated", "isolation"]);
        assert_same_stem(&["forget", "forgetting"]);
        assert_same_stem(&["embed", "embedding", "embeddings"]);

        // Untouched words & identifiers
        for untouched in [
            "status",
            "alias",
            "redis",
            "E0308",
            "v066",
            "sha256",
            "fts5",
            "sem48",
            "f16",
            "abc",
            "mixтест",
        ] {
            assert_eq!(
                stem_token(untouched),
                None,
                "expected '{untouched}' to stay untouched"
            );
        }
    }

    #[test]
    fn t2_sem48_negation_tokens_never_stem_and_affirmatives_never_become_negation() {
        for &neg in NEGATION_TOKENS {
            assert_eq!(
                stem_token(neg),
                None,
                "negation token '{neg}' must never stem"
            );
            assert_eq!(
                stem_key(neg),
                None,
                "negation token '{neg}' must have no stem_key"
            );
        }
        // Check additional uppercase, inflected EN/RU, and `ё` negation variants (B2).
        for extra in [
            "NOT",
            "NEVER",
            "FORBID",
            "DISABLED",
            "disable",
            "disables",
            "disabling",
            "deprecate",
            "deprecates",
            "deprecating",
            "forbids",
            "forbidding",
            "refused",
            "refusing",
            "rejected",
            "rejecting",
            "prohibits",
            "prohibiting",
            "avoids",
            "avoided",
            "avoiding",
            "запрещён",
            "запрещёно",
            "запрещённого",
            "запрещённая",
            "запрещённые",
            "запретить",
            "запрещает",
            "отключён",
            "отключённого",
            "отключённая",
            "отключённые",
            "отключить",
            "отключает",
            "отказа",
            "отказы",
            "отказано",
            "отклонен",
            "отклонено",
            "нельзя",
        ] {
            assert_eq!(stem_token(extra), None, "'{extra}' must never stem");
            assert_eq!(stem_key(extra), None, "'{extra}' must have no stem_key");
        }
        // Affirmative words that could naively strip to a negation token (`note`/`notes` -> `not`).
        for word in ["note", "notes", "noted", "noting", "none", "nope", "net"] {
            if let Some(st) = stem_token(word) {
                assert!(
                    !is_negation_token(&st),
                    "affirmative '{word}' stemmed into negation '{st}'"
                );
            }
            if let Some(sk) = stem_key(word) {
                assert!(
                    !is_negation_token(&sk),
                    "affirmative '{word}' stem_key became negation '{sk}'"
                );
            }
        }
        assert_eq!(stem_token("notes").as_deref(), Some("note"));
    }
}
