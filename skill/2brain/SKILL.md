---
name: 2brain
description: Navigate, search, audit, enrich, ingest, and safely mutate a typed Markdown knowledge graph using the 2brain CLI and MCP 2.0 server. Includes a done-when workflow checklist and SEM-02/SEM-09 safety rules.
---

# 2brain Agent Guide

`2brain` is a clean-room MIT single-binary typed knowledge graph and MCP 2.0 server for Markdown vaults with YAML frontmatter, `[[wiki-links]]`, `^block-ids`, DAG diagnostics, and fail-closed write safety.

Offline, run `2brain guide` for this overview or `2brain guide <topic>` (`llms`, `search`, `mutate`, `doctor`, `enrich`, `ingest`, `workflows`, `eval`). Run `2brain schema [command] [--fields]` (`2brain.cli-schema/v1`, including compact `--fields` lines and clap-derived `flags`/`positionals`) before scripting against any CLI `--json` payload (including `info`, `doctor`, `health`, `analyze`, `audit-claims`, `fragility`, `diff`).

## Core Invariants (Never Violate)

1. **SEM-02 (Read before write):** Partial `tb_content` reads NEVER arm mutations. Always read a note completely (getting a `read_receipt` + SHA-256) before `tb_write_file`, `tb_edit_file`, `tb_delete_file`, or `tb_rename` (on stateful stdio you may omit `read_receipt` after fresh `tb_content`; pass verbatim if supplied). `tb_create_file`/`tb_write_file`/`tb_edit_file` return bounded `post_write_diagnostics` directly on the receipt. Preview high fan-in changes with `tb_preview_mutation` (required for `risk_ack_token` under `--require-risk-ack`).
2. **SEM-09 (BM25 vs literal grep):** Use `tb_search` for ranked multi-term/conceptual lookup (5-field BM25 over `body`, `description`, `keywords`, `search_questions`, and opt-in filename stem `title` + freshness). Use `tb_grep` for exact literal substrings, identifiers, or error codes.
3. **Fail-closed manifests & policies:** `workspace.yaml` owns multi-member composition and workspace-wide `search:` (`weights`, `freshness`, `stemming`, `synonym_weight`, `synonyms`); `.2brain/repo.yaml` is the optional per-repo identity. `2brain mcp` defaults to `--tools full` (complete schemas + MCP `ToolAnnotations` + single-round self-healing validation); under `--tools facade`, use effect-partitioned routers (`tb_query`, `tb_mutate`, `tb_analyze`, `tb_help`).
4. **Offline enrichment, sleep & G5 gates:** Never run LLMs on the MCP serving path. Enrich notes offline (`2brain enrich plan|heuristic`, syntax-masked prose-only scoring excluding code blocks/wikilinks, defaulting to `templates/` exclusion via `--exclude-prefix` and supporting `--keywords-only`; optional `2brain enrich llm` behind `--features gardener`), consolidate repository memory deterministically via `2brain sleep run|status|review|accept|reject|rollback` and `2brain extract`, gate changes with paired `2brain experiment evaluate-arm|replay-ranker|context-eval|hybrid-eval|eval-sleep|bandit`, and apply atomically via `2brain enrich apply`.

## Agent Workflow Checklist (with `done-when`)

- [ ] **1. Orient & Inspect Contracts (`2brain wakeup <ws>` + `2brain schema <cmd>` or `tb_wakeup` / `tb_overview`)** — *done when* you know note count, top clusters, hubs, whether diagnostics or open governance items exist, and the exact CLI `--json` contract from `2brain schema <cmd>` before scripting.
- [ ] **2. Retrieve (`tb_search` + `tb_grep` + `tb_context` + `tb_neighborhood`)** — *done when* candidate paths are verified and cross-checked with exact grep for identifiers (use `tb_task_next_step` / `2brain task next-step` for bounded multi-step investigations, `tb_actualization_queue` / `2brain actualize` for stale or cascade-impacted notes, `tb_detect_gaps(include_cluster_gaps=true)` for structural gaps, and `tb_audit_bias(optimize_reasoning=true)` for steering reasoning traces).
- [ ] **3. Read Whole (`tb_content`) & Preview (`tb_preview_mutation`)** — *done when* `truncated == false`, you hold `sha256` + `read_receipt` (and `risk_ack_token` if high blast-radius), for every note you plan to modify.
- [ ] **4. Mutate or Ingest (`tb_edit_file` / `tb_run_procedure` / `2brain ingest --dry-run` first)** — *done when* dry-run reports `0` schema/link errors and apply commits cleanly.
- [ ] **5. Verify (`2brain doctor <ws> --strict --json` + `2brain health <ws> --json`)** — *done when* doctor reports `0` errors / `0` warnings (including `governance/open-work`) and vault health grade has no regressions.
