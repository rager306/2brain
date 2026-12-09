---
name: 2brain
last_updated: 2026-12-09
---

# 2brain Strategy

## Purpose

AI agents and technical owners working over large Markdown knowledge graphs suffer from silent staleness, conflicting claims, ungrounded synthesis, and high-token context drift. Keeping a vault trustworthy across hundreds of notes requires deterministic graph verification, bounded actualization cascades, and fail-closed write controls without turning the serving layer into an opaque database or an LLM wrapper.

## Positioning

`2brain` is a clean-room MIT single-binary Rust knowledge graph and MCP 2.0 server whose entire serving path (`daemon`, `mcp`, `crates/domain/*`) is 100% deterministic, zero-DB, and LLM-free, while optional offline curation (`--features gardener`) and deep research run strictly outside the request path through Git-rehearsed procedures and auditable journals.

## Users

**Primary:** AI coding and research agents (MCP 2.0 clients) - hiring `2brain` for low-token orientation (`tb_wakeup`/`tb_orient`), revision-consistent evidence packs (`tb_context`), fail-closed `SEM-02` writes, and deterministic InfraNodus `(M, C, E)` reasoning steering.

**Secondary:** Technical vault operators - hiring `2brain` to maintain Git-backed typed Markdown knowledge bases with `doctor --strict`, `ReTree` actualization queues, and auditable `D10` run receipts.

## Boundaries

- Never add an embedded database runtime, Python interpreter, or network/LLM dependency to `2brain daemon`, `2brain mcp`, or `crates/domain/*`.
- Never mutate hidden neural adapter weights (LoRA/EWC++) inside the vault; all adaptation stays explicit in YAML policies, Git-tracked Markdown, and auditable Beta priors.
- Never replace single-coordinator Rust orchestration and isolated Git worktrees with distributed Raft/BFT/Gossip consensus.
- Never expose deprecated MCP 2.0 `logging` (SEP-2577) or silently bypass `SEM-02` / Rule #18 repository isolation.

_Resist a change when:_ it weakens zero-TOCTOU confinement, couples `tb-llm` into the serving path, or introduces unverified heuristics before real vault telemetry exists.

## Key metrics

- **Serving safety & purity** - `scripts/check_layer_deps.py` (`0` adapter/LLM leaks), `just miri` (`0` UB/nondeterminism in pure domain crates), and `cargo deny --offline` (MIT-compatible licenses only).
- **Regression & schema parity** - `just gate` and `--all-features` `cargo nextest` pass rate plus strict CLI/MCP schema bijection (`tests/schema_cli.rs`, `tb-mcp::mcp_tests`).
- **Vault health & actualization hygiene** - `2brain doctor --strict` pass count, `Grade A–F`, and `2brain actualize` safe-apply vs quarantine ratio measured on frozen copies of `/root/vault`.
- **Curation & cascade effectiveness** - Judge calibration (`2brain garden bench-judges`: Cohen's κ, Brier, ECE) and paired G5 lift (`evaluate_paired_experiment`) over persisted `RunReceipt` and `EpisodeObservation` trails.

## Tracks

### Wave 45A — Live Vault Validation & Controlled Swap

Validate Wave 44 (`2brain actualize`, `doctor --strict`, `garden hygiene --dry-run`) on frozen copies of `/root/vault`, then execute a controlled `/usr/local/bin/2brain` swap under the golden wire contract to accumulate real `RunReceipt` and `EpisodeObservation` trajectories.

_Why it serves the approach:_ Real vault telemetry grounds actualization thresholds and supplies authentic trajectories before any adaptive routing is trained.

### Wave 45B — Rust-Only Tooling & MCP 2.0 Completions

Port remaining offline Python extractors (`extract_error_fixes`, `extract_transcript_corrections`) into pure-Rust domain/CLI subcommands and implement active MCP 2.0 `completion/complete` (`enable_completions()`) plus SEP-2663 elicitation hardening in `tb-mcp`.

_Why it serves the approach:_ Eliminates Python drift in offline hygiene pipelines and brings active non-deprecated MCP 2.0 server compliance to full parity while keeping the serving path LLM-free.

### Wave 46 — `tb-research` Bounded SPARC Engine

Add zero-I/O Miri-clean `crates/domain/tb-research` with mandatory local recall, bounded `2–5` branch parallel fan-out, straggler cutoff, `ReTree` summary compression, one `(M, C, E)` refinement pass, and `EvidenceTree` e-process stopping behind feature-gated external search ports.

_Why it serves the approach:_ Delivers multi-branch grounded deep research without polluting `TypedLinkGraph` CSR edges or breaching serving-path isolation.

### Wave 47 — Adaptive Thompson Bandit Cascade

Build a pure-Rust Miri-clean `Beta(α, β)` Thompson sampling router over `T0/T1/T2/T3` strategies driven by real `RunReceipt` and `EpisodeObservation` records from Waves 45A–46 and gated by paired G5 experiment promotion.

_Why it serves the approach:_ Replaces static routing thresholds with auditable, non-neural adaptation verified on real vault outcomes.

## Milestones

- **2026-12-09** - Wave 44 (`ae760ab`) shipped: InfraNodus `(M, C, E)` parity, `ReTree` actualization cascades, `FileFeedbackStore`, and `tb_actualization_queue`.
- **Wave 45A/45B** - Frozen `/root/vault` validation + Rust extractor parity + MCP 2.0 `completion/complete`.
- **Wave 46/47** - `tb-research` SPARC engine and `Beta(α, β)` Thompson bandit gated by G5 experiments.
