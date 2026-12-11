# ADR-0011: Syntax-Masked Token Matching & Graded Synthesis of FlashText Patterns

- **Status:** Implemented — Adopt slices shipped in `v0.6.9` (Wave 35B); Trial Spike 2 (offline hypothesis-only unlinked-mention detector) **Graduated in `v0.7.0` (Wave 36B)** with all 3 mandatory invariants enforced
- **Date:** 2026-12-01
- **Scope:** `crates/domain/tb-syntax`, `crates/domain/tb-search`, `crates/app/tb-app`, `crates/domain/tb-cognition`

## Context

Evaluating `vi3k6i5/flashtext` patterns (trie-based multi-pattern dictionary scanning with greedy longest-match span covering) against the live `2brain` codebase established four concrete facts:

1. **Narrow retrieval headroom:** Tuned 5-field BM25 (`title: 2.5` + `--keywords-only` enrichment + declarative RU/EN `search.synonyms`) already reaches `v1 = 1.000/1.000`, `v2 = 0.975 (39/40)`, and blind `v3 = 0.900 (36/40)` with `0` critical regressions.
2. **Real defect in `SynonymTable::expand_query` without needing a Trie rewrite:** `crates/domain/tb-search/src/synonyms.rs` iterates `span_len` from `max_len` down to `1` without marking `covered[start..end]`, letting single-word sub-triggers fire alongside matched multi-word phrases and consume `MAX_EXPANDED_SYNONYMS_PER_QUERY = 24`. At `<= 512` groups and `<= 6` tokens per phrase, `HashMap` lookup is already sub-microsecond; fixing the missing `covered` mask closes the actual bug cleanly.
3. **Syntax-masked prose intervals already sit one pass away:** `tb-syntax::scan_body` already tracks frontmatter, fenced code blocks, inline backticks, and `[[wikilinks]]` in one linear pass, whereas `tb-app::enrich::heuristic_enrich` currently tokenizes the raw body without excluding code blocks.
4. **Existing incumbent for hidden bridges & Rule #18 / topology risks:** `tb-cognition::dual_layer_gap_detector` (`U7`/`R11`, `validity: "hypothesis"`, `R12` negative memory) already detects unlinked lexical twins and remains opt-in (`enabled: false`). Adding a parallel live Shadow Mention Graph inside `VaultSnapshot` or `SpeculativeOverlay` would duplicate `U7`, break `evaluate_overlay`'s zero-clone contract, risk Rule #18 cross-repo existence-oracle leaks if longest-match ran before `RepoMask`, and risk hub-degree collapse (`gini_degree` inflation).

## Decision

Apply a **graded, slice-by-slice synthesis** instead of a monolithic automaton:

1. **Adopt (Wave 35B / `v0.6.9`):**
   - Add `covered: Vec<bool>` longest-match span suppression to `SynonymTable::expand_query` (`0` new deps, Miri-clean, preserving `SEM-48` negation skips and `SEM-09` bypasses).
   - Export zero-extra-pass `prose_spans` from `tb-syntax::scan_body` and update `tb-app::enrich::heuristic_enrich` to score prose spans only (zero code-block identifier leakage into `keywords`).
2. **Trial (Wave 35C — offline / G5-gated only):**
   - Multi-word vault-concept extraction via a pure-Rust `TokenTrie` over `tb_syntax::TokenSpan` in offline `2brain enrich`, promoted ONLY if paired G5 evaluation passes across `v1`/`v2`/`v3` with `0` critical regressions.
   - Clause-scoped `SEM-48` negation window in `tb-search::negation`, promoted ONLY if concrete `tb_context`/hybrid fixtures prove whole-doc false-positive polarity blocking.
   - Offline unlinked-mention detector reusing `GapFinding { validity: "hypothesis" }` + `R12` negative memory — **Graduated in `v0.7.0` (Wave 36B)** as pure-domain `crates/domain/tb-cognition/src/mentions.rs` (`2brain mentions` + opt-in `tb_detect_gaps(include_mentions=true)`), enforcing all 3 mandatory invariants below (`RepoMask`-before-longest-match, bounded `TokenTrie` `MAX_TRIE_NODES = 65_536` / `MAX_MATCHES_PER_NOTE = 32` / `0` I/O / Miri-clean, and `C4` anti-hub-collapse `max_df` + `min_graph_distance = 3`).
3. **Hold:**
   - Live `ConceptAutomaton` / Shadow Mention Graph inside `VaultSnapshot` and `SpeculativeOverlay` (revisit only above ~5,000–10,000 notes or if `U7` proves insufficient in production).
   - Adding `aho-corasick` to `Cargo.toml` (byte-oriented; lacks Unicode word boundaries; unnecessary at current dictionary scale).
4. **Reject:**
   - Python `flashtext` anywhere in product code (violates Rust-only serving layer and introduces verified ASCII/Unicode case-fold span bugs).
   - Automated prose rewriting into `[[wikilinks]]` (violates `SEM-02` human authorship, creates homonym false links, drives hub collapse).
   - Mixing implicit mention edges into `TypedLinkGraph` CSR (violates `KTD6`/`R11`).

## Mandatory Invariants if Any `Trial`/`Hold` Automaton Graduates Later

- **Rule #18 (`RepoMask`-before-longest-match):** Out-of-scope repository aliases MUST be masked before longest-match selection so hidden repos cannot shadow in-scope matches.
- **Bounded resources:** Hard compile-time caps on trie nodes, phrase length (`<= 6`), and matches per note; `0` I/O; Miri-clean.
- **Anti-hub-collapse (`C4`):** High-DF/stopword aliases MUST be excluded from hypothesis mention edges by DF/IDF ceiling.
