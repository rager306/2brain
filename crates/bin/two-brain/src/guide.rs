//! Offline agent guide (`2brain guide [topic]`) embedded at compile time from the single-source
//! docs (`skill/2brain/SKILL.md` and `docs/llms.txt`) so agent guidance never drifts from the binary.

const SKILL_OVERVIEW: &str = include_str!("../../../../skill/2brain/SKILL.md");
const LLMS_TXT: &str = include_str!("../../../../docs/llms.txt");

const TOPIC_SEARCH: &str = r#"# 2brain Guide: Search & Retrieval (SEM-09)

- Use `tb_search` for ranked multi-term and conceptual recall:
  5-field sparse-safe BM25 (`body 1.0`, `description 3.0`, `keywords 2.2`, `search_questions 1.4`, opt-in filename stem `title 0.0` default with zero-weight posting gate)
  with `QueryClass` channel lifting, conservative EN+RU stemming (`exact 1.0 > stem 0.85 > declarative synonym 0.45`, `SEM-48` negation-safe, bypassed on `exact`/`Locator`/`Symbol`), declarative `search.synonyms`, and type-aware freshness decay (durable types never decay; transient notes use half-life).
- Use `tb_grep` for exact literal substrings, identifiers, file names, or error codes (supports `case_sensitive`, `limit`, `offset`).
- Use `tb_context` (v2 kernel-seeded PPR + orthogonal slots + graded fidelity) with optional `strategy` (`v2`, `v2_cochange`, `baseline`), `criterion` (`2brain.criterion/v1`), `max_tokens`, and `if_none_match` ETag caching.
- Record adaptive retrieval selections via `tb_record_feedback` (`--allow-cognitive`), and inspect/slice/grep cached full reads via `tb_response_ring`.
- Optional resident flat-slab F16 static-embedding reranker & first-stage semantic recall (`--features hybrid-rerank`): pass `--hybrid-model <path>` (streaming binary `.tbvec` `TBVEC\x00\x01` via `tools/eval/export_model2vec.py` or legacy JSON) and optional `--semantic-recall` (`--recall-top-k`, `--recall-min-cos`, `--rrf-k`) to `2brain daemon start` or `2brain mcp --in-process` (with strict Rule #18 repo scoping, `SEM-48` negation guard, and 30m idle-TTL eviction).
- Override BM25 weights, freshness half-life, stemming (`search.stemming`), and declarative synonyms (`search.synonym_weight`, `search.synonyms`) in `workspace.yaml` (priority 1) or `.2brain/repo.yaml` under `search:`.
- Pass `max_bytes` or `max_tokens` to MCP tools to cap response size with graceful degradation; `2brain mcp` defaults to `--tools full` (complete `inputSchema` + `ToolAnnotations`), with `--tools concise` for compact typed schemas or `--tools facade` for 2–4 compact routers.
- Filter workspace diagnostics by severity with `tb_diagnostics` (`severity: "error" | "warning" | "drift" | "info"`).
"#;

const TOPIC_MUTATE: &str = r#"# 2brain Guide: Fail-Closed Mutations (SEM-02) & Risk-Ack

1. Read the target note completely with `tb_content` (`truncated == false`) to obtain `hash` (`sha256`) and stateless `read_receipt`.
2. Preview destructive or high fan-in edits with `tb_preview_mutation` (`tb_blast_radius` shows impact); under `--require-risk-ack`, pass the returned `risk_ack_token` to `tb_delete_file`, `tb_rename`, or `tb_rename_type`.
3. Pass `expected_hash` (and verbatim `read_receipt` in stateless MCP 2.0; on stateful stdio you may omit `read_receipt` after a fresh whole `tb_content`) to `tb_edit_file`, `tb_write_file`, `tb_delete_file`, `tb_rename`, or `tb_batch`. `tb_create_file`/`tb_write_file`/`tb_edit_file` return bounded `post_write_diagnostics` directly from the reloaded snapshot.
4. Mutations are refused by default unless the MCP server was launched with `--allow-mutations`.
5. Read-only `dependency` members in `workspace.yaml` are always refused for writes and ingest.
6. After editing, run `2brain doctor <workspace> --strict --json` (and `2brain health <workspace> --json`) — done-when: `0` errors, `0` warnings, clean `governance/open-work`.
"#;

const TOPIC_DOCTOR: &str = r#"# 2brain Guide: Doctor Diagnostics, Health & Governance

- Run full read-only DAG diagnostics across host, journals, config, schema, 6-class broken links, anchors, content, graph health, and governance:
  `2brain doctor <workspace> --strict --json` (MCP: `tb_doctor` under `--allow-cognitive`).
- Scope to specific categories via `--only` (`env`, `journals`, `config`, `schema`, `links`, `content`, `graph`, `governance`) or exact check IDs (e.g. `env/stale-worktrees`, `governance/open-work`).
- Preview or apply SpeculativeOverlay-verified Tier 1 Safe fixes (deterministic Git renames, case/folder drift, stale daemon sockets, recoverable outcome journals):
  `2brain doctor <workspace> --fix --dry-run --json` then `2brain doctor <workspace> --fix`.
- Inspect multi-axis vault health grade, blast radius, surprising bridges, and offline hypothesis-only unlinked prose mentions (`ADR-0011`):
  `2brain health <workspace> --json` (`tb_health_grade`, `health_grade.score`), `2brain blast-radius <workspace> <path> --json` (`tb_blast_radius`), `2brain surprising <workspace> --json` (`tb_surprising_connections`), `2brain mentions <workspace> --json` (or `tb_detect_gaps(include_mentions=true)`).
- `env/stale-worktrees` flags prunable, missing, or leftover `/tmp` linked Git worktrees read-only; `governance/open-work` flags open `finding.open` and `correction.open` notes (with `recurs` recurrence counts), blocked tasks, and `ERROR` on unresolved `pending_operations`.
"#;

const TOPIC_ENRICH: &str = r#"# 2brain Guide: Offline Note Enrichment & G5 Gates

- Path hygiene: `templates/` is excluded by default on `plan`, `heuristic`, `apply`, and `evaluate` (`skipped_excluded` reports how many notes were skipped). Add repeatable `--exclude-prefix <dir/>` for extra directories or `--include-templates` to opt templates back in.
- Keywords-only workflow: pass `--keywords-only` to generate, simulate, or splice only `keywords` (preserving any existing `search_questions` untouched and never writing `search_questions: []`).
- Bilingual RU/EN heuristic: `2brain enrich heuristic` scores syntax-masked prose spans only (excluding fenced code blocks, inline backticks, `[[wikilinks]]`, and `^block-ids`), truncates on word boundaries, skips EN/RU boilerplate headings, and generates Russian questions for Cyrillic notes/fragments and English questions for Latin notes/fragments.

1. Plan missing cache entries:
   `2brain enrich plan <ws> --cache <cache.jsonl> --model <m> --prompt-version v1 --only-missing [--keywords-only] [--exclude-prefix ops/] --json`
2. Populate cache outside the serving path (deterministic bilingual heuristic or `--features gardener` LLM):
   `2brain enrich heuristic <ws> --cache <cache.jsonl> [--keywords-only] --json`
   `2brain enrich llm <ws> --cache <cache.jsonl> --provider openai|anthropic|loopback --model <m> --json`
   `python3 scripts/enrich_llm.py <ws> --mode llm --concurrency 4 --suite <holdout.json> --cache <cache.jsonl>`
3. Verify paired G5 gate (`promote_candidate` required, 0 SEM-48 critical violations):
   `2brain enrich evaluate <ws> --cache <cache.jsonl> --model <m> --prompt-version v1 --suite <holdout.json> [--keywords-only] --json`
4. Apply atomically with round-trip frontmatter preservation (dry-run first, then real apply):
   `2brain enrich apply <ws> --cache <cache.jsonl> --model <m> --prompt-version v1 [--keywords-only] --dry-run --json`
   5. Autonomous DLP, topology hygiene, and rehearsed intake (`--features gardener`):
   `2brain garden dlp <ws> --json` · `2brain garden hygiene <ws> [--emit-procedure <p>] [--emit-findings] [--apply] --json` · `2brain garden intake <ws> [--prioritize] [--emit-findings] [--emit-episodes <e>] --dry-run --json`
   6. Unified actualization queue (default build):
   `2brain actualize <ws> [--repo <slug>] [--as-of YYYY-MM-DD] [--from-ref HEAD~5] --json` (MCP: `tb_actualization_queue` under `--allow-cognitive`)
"#;

const TOPIC_INGEST: &str = r#"# 2brain Guide: Ingest & Recurring Error-Fix Atoms

- Supported formats: `auto`, `md`, `txt`, `html`, `csv`, `json`, `jsonl`, `error-fix`.
- Always preview with `--dry-run --json` before committing:
  `2brain ingest <ws> <source> --format error-fix --type error-fix --dest inbox/errors --dry-run --json`
- MCP inline ingest is available via `tb_ingest` when launched with `--allow-mutations --allow-ingest`.
- Extract recurring errors from logs/JSONL declaratively (native Rust, zero Python):
  `2brain extract error-fixes --input <app.log> --min-occurrences 2 --output-jsonl <atoms.jsonl> --json`
  (legacy script: `python3 scripts/extract_error_fixes.py --input <app.log> --min-occurrences 2 --workspace <ws>`)
"#;

const TOPIC_WORKFLOWS: &str = r#"# 2brain Guide: Durable Workflows (D08/D09/D10/U8) & Wakeup

- Orient in ~500 tokens at session start (surfaces top 3 active `correction.open` notes + open `finding.open` count when present; supports `--repo` for Rule #18 isolation):
  `2brain wakeup <ws> [--repo <slug>] --max-tokens 500` (MCP: `tb_wakeup` under `--allow-cognitive`).
- Inspect exact CLI `--json` output contracts (or compact `path (kind)` lines) before scripting:
  `2brain schema [command] [--json | --fields]` (`2brain.cli-schema/v1`).
- Persist cross-client task handoffs with CAS revisions and completion guards (cannot mark `completed` with unchecked steps or unresolved pending operations):
  `2brain task create|show|resume|checkpoint|list` (MCP under `--allow-workflows`: `tb_task_checkpoint`, `tb_task_resume`, `tb_task_list`).
- Evaluate the next bounded `InvestigationSession` step with content-bound `source_generation`:
  `2brain task next-step <ws> <task-id> --candidates <json> --json` (MCP: `tb_task_next_step`, also routed via `tb_query(action="task_next_step")` in `--tools facade`).
- Run declarative procedures with independent postconditions and `RunReceipt` (starter template: `tools/procedures/release-wave-v1.json`, `dry_run: true` by default):
  `2brain procedure run <ws> <spec.json>` (MCP: `tb_run_procedure`).
- Extract recurring agent friction from AGY transcripts into `correction.open::tb-govern` drafts (native Rust):
  `2brain extract transcript-corrections <transcript_or_dir> [--out-dir <dir>] [--existing-dir <dir>] --json`
  (legacy script: `python3 tools/extract_transcript_corrections.py --transcript <path>`).
- Run bounded 5-phase SPARC deep research with mandatory local recall, two-layer DLP query screening, and rehearsed writeback (`--features research`, outside `daemon`/`mcp`):
  `2brain research <ws> --query <topic> [--local-only | --fixtures <json> | --search-endpoint <https://...>] [--apply] [--emit-episodes <jsonl>] --json` (`2brain.research/v1`).
"#;

const TOPIC_EVAL: &str = r#"# 2brain Guide: G5 Paired Evaluation & Semantic Suite

- Strict paired arm evaluation (fail-closed on duplicate tasks, non-finite values, rank/NDCG regressions, and zero-lift ties):
  `2brain experiment evaluate-arm <input.json> --json`
- Verified experience lesson promotion (`U13`):
  `python3 tools/build_u13_lesson_bundle.py --note <correction-or-error-fix.md> --observations <obs.jsonl> --evaluate --json`
  `2brain experiment evaluate-lesson <input.json> --baseline-grant read --json`
- Offline ranker replay (`2brain.ranker-replay/v1`, Kendall tau / NDCG / MRR / Ratio12, synchronized G5 verdict & advisory action; supports `--candidate-weights` `{body,description,keywords,search_questions,title}`, `--candidate-freshness`, `--synonyms <yaml|json>`, `--candidate-synonym-weight`, and `--candidate-stemming <bool>`):
  `2brain experiment replay-ranker <ws> --suite <suite.json> [--synonyms <syn.yaml>] --json`
- Paired `tb_context` v2 vs baseline evaluation with null-graph Z-score control & paired NDCG non-regression:
  `2brain experiment context-eval <ws> --suite <suite.json> --json`
- Optional flat-slab F16 hybrid reranker & first-stage semantic recall paired evaluation (`--features hybrid-rerank`, streaming `.tbvec` or legacy JSON, computes MRR & NDCG, supports `--repo`, `--auto-alpha`, and `--semantic-recall` / `--recall-top-k` / `--recall-min-cos` / `--rrf-k`):
  `2brain experiment hybrid-eval <ws> --suite <suite.json> --json`
- Export Model2Vec safetensors into compact streaming `.tbvec` (`TBVEC\x00\x01`):
  `python3 tools/eval/export_model2vec.py <model_dir> --out model.tbvec`
- Diagnostic bounded Personalized PageRank (origin-deduplicated, CV4 convergence trace):
  `2brain experiment ppr <ws> --seed <repo::path> --json`
- Black-box semantic acceptance harness (23 cases + SEM-48 control):
  `python3 tools/semantic/run_semantic_suite.py --bin <path/to/2brain>`
"#;

pub const AVAILABLE_TOPICS: &[&str] = &[
    "overview",
    "llms",
    "search",
    "mutate",
    "doctor",
    "enrich",
    "ingest",
    "workflows",
    "eval",
];

/// Return the embedded guide markdown for `topic` (defaults to `"overview"`).
pub fn render_guide(topic: Option<&str>) -> Result<(&'static str, &'static str), String> {
    let key = topic
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("overview")
        .to_ascii_lowercase();
    match key.as_str() {
        "overview" | "skill" => Ok(("overview", SKILL_OVERVIEW)),
        "llms" | "llms.txt" | "all" => Ok(("llms", LLMS_TXT)),
        "search" | "retrieval" => Ok(("search", TOPIC_SEARCH)),
        "mutate" | "mutations" | "write" => Ok(("mutate", TOPIC_MUTATE)),
        "doctor" | "health" | "governance" => Ok(("doctor", TOPIC_DOCTOR)),
        "enrich" | "enrichment" => Ok(("enrich", TOPIC_ENRICH)),
        "ingest" | "error-fix" => Ok(("ingest", TOPIC_INGEST)),
        "workflows" | "workflow" | "wakeup" => Ok(("workflows", TOPIC_WORKFLOWS)),
        "eval" | "experiment" => Ok(("eval", TOPIC_EVAL)),
        other => Err(format!(
            "unknown guide topic '{other}' (available: {})",
            AVAILABLE_TOPICS.join(", ")
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_guide_topics_render_non_empty_and_unknown_fails_closed() {
        for &t in AVAILABLE_TOPICS {
            let (resolved, body) = render_guide(Some(t)).expect("known topic must render");
            assert!(!resolved.is_empty());
            assert!(body.len() > 100, "topic {t} guide unexpectedly short");
        }
        assert!(render_guide(None).is_ok());
        assert!(render_guide(Some("nonexistent-topic")).is_err());
    }
}
