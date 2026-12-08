# AGENTS.md — 2brain (MIT Monorepo)

## Licensing & Dependencies

This repository is an independent **MIT-licensed** implementation built from `spec/` and `docs/adr/`.
- Every third-party dependency MUST satisfy `deny.toml` (MIT / Apache-2.0 / BSD / ISC / Zlib / Unicode-3.0 / CDLA-Permissive-2.0 only).
- Never copy non-MIT source code into any crate.

## Layer Rules

Enforced automatically by `python3 scripts/check_layer_deps.py`:
1. `crates/domain/*` MUST NOT depend on `tb-app`, `crates/adapters/*`, `two-brain`, `tokio`, `rmcp`, `notify`, `fs4`, or `clap` (`0` I/O, Miri-clean).
2. `tb-app` depends ONLY on `crates/domain/*` and exposes ports (traits).
3. Only `crates/bin/two-brain` wires concrete adapters into `tb-app`.

## Authoritative Entry Points

- **Code Over Stale Docs:** When repository documentation and existing code disagree, follow existing code conventions and report the drift.
- **Architecture & Specs:** [`ARCHITECTURE.md`](ARCHITECTURE.md) (13-crate codemap & invariants), [`spec/`](spec/) (normative contracts), and [`docs/adr/README.md`](docs/adr/README.md) (`ADR-0010`–`ADR-0012`).
- **Agent Reference:** [`docs/llms.txt`](docs/llms.txt) (`2brain guide llms`) and [`skill/2brain/SKILL.md`](skill/2brain/SKILL.md) (`2brain guide`).
- **CLI JSON Contracts:** Always inspect `2brain schema [command] --fields` before scripting against `--json` outputs.
- **MCP Client Launch:** Prefer `--tools full` (deferred-loading clients) or `--tools facade` (2–4 compact routers).
- **Standards & Review:** Read [`CODING_STANDARDS.md`](CODING_STANDARDS.md) and [`REVIEW.md`](REVIEW.md) before writing or reviewing code; update them in the same change when adding or retiring a rule.

## Dev Loop & Verification Tiers

- **Inner edit loop:** Run `just check <crate>` (`cargo check -p <crate> --all-targets`) and `just test <crate> [filter]` during edits. Do not run full workspace `just gate` after every small edit.
- **Pre-commit / milestone gate:** Run `just gate-fast` (`fmt`, layer check, workspace `clippy -D warnings`) and `just gate` (adds `nextest --workspace`, `check_capabilities.py`, tooling `--selftest`s, and `cargo deny --offline -L error`) once before committing.
- **Pure domain UB check:** `just miri [crate]` (default `tb-contracts`; also run `just miri tb-search` and `just miri tb-cognition` on domain edits).
- **Release build:** `just build-release` (or `cargo build --release -p two-brain --bin 2brain --features hybrid-rerank`).

## AGY & Compound Engineering Workflow

- Use `codebase-memory-mcp` (`project: root-2brain-v2`, `get_file_outline`, `get_code_snippet`, `search_graph`) for Rust symbol/caller exploration before falling back to shell `rg`/`grep`.
- Batch independent reads/searches/edits in one turn; read whole files (<=800 lines) or coarse spans, and re-read after `cargo fmt` before `edit_file`.
- Never poll running background commands or subagents with `manage_task(status)` before `NotificationTimeoutSeconds`; wait for AGY reactive wakeup.
- Keep CLI output compact: run `codex exec` with `-o /tmp/codex-<tag>.md >/dev/null 2>&1 && cat /tmp/codex-<tag>.md`, and use `gh run watch --compact --interval 15` or `gh run view --json status,conclusion` (never bare `gh run watch`).
- Use `ce-compound` (`mode:non-interactive`) when verified work corrects a wrong belief, `ce-noslop` for user-facing reports, and `/compact` or `ce-handoff` after closing a major milestone.
- **No Claude models:** NEVER select or pin `claude-*` / Anthropic models (Opus, Sonnet, Haiku) for `/swarm` workers, subagents, or model switches unless the user explicitly names a Claude model; leave `model` unset so workers inherit the active Gemini model (or use `gemini-*` only).

## CodeScene

After changing code, run `code_health_review` on the changed files. If Code Health drops, fix the issues, run the review again, and use `code_health_score` to confirm the result. Before finishing, run `pre_commit_code_health_safeguard` and only stop when it passes.
