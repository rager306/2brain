# Architectural Decision Records (ADRs)

`2brain` records cross-crate architectural and protocol decisions here in MADR format, complementing:
- [`spec/`](../../spec/) — normative syntax, type-system, and MCP 2.0 contracts;
- [`CODING_STANDARDS.md`](../../CODING_STANDARDS.md) — defect classes and structural invariants enforced during code review.

## Index

| ADR | Status | Date | Title | Scope |
|---|---|---|---|---|
| [`ADR-0005`](ADR-0005-runtime-directory-and-identity.md) | Accepted *(lineage)* | 2026-11-16 | `.2brain/` runtime directory & `tb.*` identity | Workspace layout |
| [`ADR-0009`](ADR-0009-durable-outcome-registry.md) | Accepted *(lineage)* | 2026-11-28 | Crash-safe durable outcome registry (`2brain.outcome-registry/v1`) | `tb-journal`, `tb-app`, `tb-mcp`, `two-brain` |
| [`ADR-0010`](ADR-0010-mcp-agent-friendliness.md) | Implemented (`v0.6.9`) | 2026-12-01 | Agent-Friendly MCP 2.0 Surface, Progressive Schema Discovery & Self-Healing Validation | `tb-mcp`, `tb-ipc`, `tb-app` |
| [`ADR-0011`](ADR-0011-syntax-masked-token-matching.md) | Implemented (`v0.6.9` Adopt; `v0.7.0` Mentions) | 2026-12-01 | Syntax-Masked Token Matching & Graded Synthesis of FlashText Patterns | `tb-syntax`, `tb-search`, `tb-app`, `tb-cognition` |
| [`ADR-0012`](ADR-0012-llm-friendly-repository.md) | Accepted | 2026-12-01 | Dual-Audience LLM-Friendly Repository Architecture | `README.md`, `docs/llms.txt`, `AGENTS.md`, `guide.rs` |
| [`ADR-0013`](ADR-0013-rust-gardener-agentic-layer.md) | Implemented (Wave 43) | 2026-12-07 | Rust-Only Agentic Gardener Layer (`--features gardener`, Sans-IO Core & Thin `tb-llm` Adapter) | `tb-gardener`, `tb-llm`, `tb-app`, `two-brain` |
| [`ADR-0014`](ADR-0014-deep-research-and-aktualization-cascades.md) | Implemented (Waves 44–47 + Wave 45A Live Swap) | 2026-12-09 | Knowledge Aktualization & Bounded Deep-Research Cascades (Waves 44–47) | `tb-cognition`, `tb-gardener`, `tb-research`, `tb-app`, `tb-web`, `tb-mcp`, `two-brain` |
| [`ADR-0015`](ADR-0015-repository-sleep-phase.md) | Implemented (Waves 48A–48D; Contract: [`spec/04`](../../spec/04-repository-sleep-and-dreams-contract.md)) | 2026-12-09 | Repository Sleep Phase & Authoritative Companion Harness ("Dreams") Contract (Waves 48A–48C + 47/48D) | `tb-contracts`, `tb-search`, `tb-cognition`, `tb-gardener`, `tb-app`, `tb-fs-git`, `tb-journal`, `tb-mcp`, `two-brain` |
