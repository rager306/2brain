# ADR-0012: Dual-Audience LLM-Friendly Repository Architecture

- **Status:** Accepted (implemented in Wave 34B)
- **Date:** 2026-12-01
- **Scope:** `README.md`, `AGENTS.md`, `docs/llms.txt`, `docs/adr/`, `crates/bin/two-brain/src/guide.rs`, `tools/check_capabilities.py`

## Context

`README.md` evolved across 30+ waves into dense run-on paragraphs (single bullets exceeding 1,700 characters) without copy-pasteable MCP client configurations, an agent navigation map, or an ADR index. Empirical 2026 best practices for repositories consumed by both humans and autonomous coding agents converge on four concrete rules:

1. Place machine-critical operational facts (build command, MCP client config, fail-closed invariants, verification gates) near the top of `README.md` in scannable tables and atomic bullets.
2. Keep `AGENTS.md` concise (< 150 lines; target 40–90 high-signal lines) with explicit commands and "Always / Never" boundaries rather than bloated prose.
3. Maintain a curated `< 10 KB` `llms.txt` index with intent-driven descriptions so agents know *when* to invoke each CLI command, schema, or spec.
4. Couple docs to executable CI checks so documentation cannot silently drift from the binary.

## Decision

1. **Dual-Audience `README.md`:** Structure root `README.md` into:
   - Concise summary + **What it is — and is not**;
   - **Quick Start & MCP Client Config** upfront (explicitly contrasting `--tools full`, `--tools facade`, and read-only default);
   - **For AI Agents & LLMs** routing table (`AGENTS.md`, `docs/llms.txt`, `skill/2brain/SKILL.md`, `2brain schema`, `2brain guide`, `CODING_STANDARDS.md`, `docs/adr/`, `spec/`, `tools/capabilities.json`);
   - **Architecture** (hexagonal crate table: `13-crate` at Wave 34B, expanded to `17-crate` in `v0.9.0`) + **CLI Reference by Workflow**;
   - **Verification & Quality Gates** preserving the exact `23 cases + SEM-48` parity marker validated by `tools/check_capabilities.py`.
2. **Concise `AGENTS.md` (<= 60 lines):** Keep root `AGENTS.md` lean and high-signal, adding explicit pointers to `docs/adr/`, `2brain schema [cmd] --fields`, and MCP `--tools full|facade`.
3. **Single-Source Embedded Guide & Mechanical Drift Gates:** Keep `docs/llms.txt` and `skill/2brain/SKILL.md` embedded via `include_str!` in `crates/bin/two-brain/src/guide.rs`, guarded in `just gate` by `doc_tool_references_and_mcp_info_line_match_live_catalog` and `tools/check_capabilities.py`.
4. **Structured `docs/adr/`:** Record cross-crate design decisions in `docs/adr/ADR-NNNN-*.md`, indexed from `docs/adr/README.md`.

## Consequences

- **Positive:** Both human contributors and AI agents orient in a single read (< 2,500 tokens), configure MCP clients correctly on the first try, and rely on CI-verified doc/binary parity.
- **Maintenance:** Any change to tool names or semantic scenario counts automatically catches doc drift in `just gate`.
