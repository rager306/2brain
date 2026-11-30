//! Unconditional `SEM-48` negation & polarity cues (0 I/O, zero extra deps, Miri-clean).
//!
//! Shared across:
//! - Stemming safety guards ([`crate::stem`]): negation cues are never stemmed, and affirmative
//!   words are never allowed to stem into a negation cue.
//! - Declarative synonym validation ([`crate::synonyms`]): any synonym group containing a negation
//!   cue is rejected fail-closed so synonym expansion cannot invert polarity.
//! - Optional hybrid reranker polarity guard (`hybrid-rerank` feature).

use tb_syntax::tokenize;

/// Canonical lowercase EN + RU negation and prohibition tokens (`SEM-48`, `ё` normalized to `е`),
/// including base and inflected verbal/adjectival/nominal paradigms so polarity-inverting cues
/// are never stemmed or admitted into declarative synonym groups.
pub const NEGATION_TOKENS: &[&str] = &[
    // English negations, contractions (apostrophe-stripped), and prohibition paradigms
    "not",
    "no",
    "never",
    "without",
    "cannot",
    "cant",
    "dont",
    "doesnt",
    "didnt",
    "wont",
    "isnt",
    "arent",
    "wasnt",
    "werent",
    "shouldnt",
    "wouldnt",
    "couldnt",
    "mustnt",
    "havent",
    "hasnt",
    "hadnt",
    "disable",
    "disables",
    "disabled",
    "disabling",
    "deprecate",
    "deprecates",
    "deprecated",
    "deprecating",
    "forbid",
    "forbids",
    "forbidden",
    "forbidding",
    "refuse",
    "refuses",
    "refused",
    "refusing",
    "reject",
    "rejects",
    "rejected",
    "rejecting",
    "prohibit",
    "prohibits",
    "prohibited",
    "prohibiting",
    "avoid",
    "avoids",
    "avoided",
    "avoiding",
    "except",
    "unless",
    // Russian negations and prohibition morphological paradigms (`ё` normalized to `е`)
    "не",
    "нет",
    "без",
    "никогда",
    "нельзя",
    "запрещено",
    "запрещен",
    "запрещена",
    "запрещены",
    "запрещенный",
    "запрещенного",
    "запрещенному",
    "запрещенным",
    "запрещенном",
    "запрещенная",
    "запрещенной",
    "запрещенную",
    "запрещенное",
    "запрещенные",
    "запрещенных",
    "запрещенными",
    "запретить",
    "запрещает",
    "запрещают",
    "запрещать",
    "отключено",
    "отключен",
    "отключена",
    "отключены",
    "отключенный",
    "отключенного",
    "отключенному",
    "отключенным",
    "отключенном",
    "отключенная",
    "отключенной",
    "отключенную",
    "отключенное",
    "отключенные",
    "отключенных",
    "отключенными",
    "отключить",
    "отключает",
    "отключают",
    "отключать",
    "исключая",
    "кроме",
    "против",
    "отказ",
    "отказа",
    "отказу",
    "отказом",
    "отказе",
    "отказы",
    "отказов",
    "отказано",
    "отказать",
    "отклонен",
    "отклонена",
    "отклонено",
    "отклонены",
    "отклонить",
];

const CONTRACTION_STEMS: &[&str] = &[
    "cant", "dont", "doesnt", "didnt", "wont", "isnt", "arent", "wasnt", "werent", "shouldnt",
    "wouldnt", "couldnt", "mustnt", "havent", "hasnt", "hadnt",
];

/// Returns `true` iff `term` is a single `SEM-48` negation/prohibition token (case-insensitive,
/// normalizing Cyrillic `ё`/`Ё` to `е`).
#[must_use]
pub fn is_negation_token(term: &str) -> bool {
    if term.is_empty() {
        return false;
    }
    if term.is_ascii() {
        if term.bytes().all(|b| b.is_ascii_lowercase()) {
            return NEGATION_TOKENS.contains(&term);
        }
        let lower = term.to_ascii_lowercase();
        return NEGATION_TOKENS.contains(&lower.as_str());
    }
    let normalized: String = term
        .chars()
        .flat_map(char::to_lowercase)
        .map(|c| if c == 'ё' { 'е' } else { c })
        .collect();
    NEGATION_TOKENS.contains(&normalized.as_str())
}

/// Returns `true` iff `text` contains any EN or RU `SEM-48` negation/prohibition cue, including
/// English apostrophe contractions (`don't`, `can't`, `doesn't`, `isn't`, `won't`, etc.).
#[must_use]
pub fn contains_negation_cue(text: &str) -> bool {
    if tokenize(text)
        .into_iter()
        .any(|tok| is_negation_token(&tok.term))
    {
        return true;
    }
    // Also detect English contractions (`don't`, `can't`, `doesn't`, `isn't`, `won't`, etc.)
    // whose apostrophe (`'` or `’`) is split by `tb_syntax::tokenize`.
    for raw in text.split(|c: char| !c.is_alphanumeric() && c != '\'' && c != '\u{2019}') {
        if raw.contains('\'') || raw.contains('\u{2019}') {
            let collapsed: String = raw
                .chars()
                .filter(|&c| c != '\'' && c != '\u{2019}')
                .flat_map(char::to_lowercase)
                .collect();
            if CONTRACTION_STEMS.contains(&collapsed.as_str()) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_en_ru_and_contraction_negations() {
        for tok in [
            "not",
            "NEVER",
            "forbid",
            "disabled",
            "не",
            "нет",
            "без",
            "запрещено",
            "запрещён",
            "запрещена",
            "запрещены",
            "отключено",
            "отключен",
            "отключена",
            "отключены",
            "нельзя",
            "исключая",
            "кроме",
            "против",
            "отказ",
            // B2 inflected EN/RU negation paradigms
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
            "запрещённого",
            "запрещённая",
            "запрещённые",
            "запретить",
            "запрещает",
            "отключённого",
            "отключённая",
            "отключённые",
            "отключить",
            "отключает",
            "отказа",
            "отказы",
            "отказано",
            "отклонен",
            "отклонёно",
        ] {
            assert!(is_negation_token(tok), "expected negation token: {tok}");
            assert!(
                contains_negation_cue(tok),
                "expected negation cue for: {tok}"
            );
        }
        assert!(contains_negation_cue("don't do this"));
        assert!(contains_negation_cue("can\u{2019}t merge"));
        assert!(contains_negation_cue("disable sandbox"));
        assert!(!is_negation_token("sandbox"));
        assert!(!is_negation_token("песочница"));
        assert!(!is_negation_token("note"));
        assert!(!is_negation_token("notes"));
        assert!(!contains_negation_cue("quantum walk isolation"));
        assert!(!contains_negation_cue("note about notes"));
    }
}
