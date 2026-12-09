# ADR-0014: Knowledge Aktualization & Bounded Deep-Research Cascades (Waves 44–47)

- **Status:** Partially Implemented (Wave 44 `ae760ab`); Waves 45A–47 Re-sequenced (`STRATEGY.md`)
- **Date:** 2026-12-08 (revised 2026-12-09)
- **Extends:** [`ADR-0013`](ADR-0013-rust-gardener-agentic-layer.md)
- **Scope:** `crates/domain/tb-cognition`, `crates/domain/tb-gardener`, `crates/domain/tb-research` *(planned)*, `crates/app/tb-app`, `crates/bin/two-brain`

## Context & Problem Statement

`2brain` (`v0.8.2` + Wave 43 `tb-gardener`/`tb-llm`) already ships pure-domain topology analytics (`tb-cognition`), bounded sequential route selection (`InvestigationSession`), deterministic sufficiency criteria (`CriterionSpec`), temporal claim contradiction checks (`audit_contradictions`), change-driven decay (`evolution::diff_snapshots`), and offline DLP/FSM curation (`tb-gardener`).

A systematic audit across our codebase and external architectures (InfraNodus, `EvidenceTree`, `ReTree`, `NoeVera`, `KARMA`, `DeerFlow 2.0`, `PaperQA2`, `Co-STORM`, `ruVector`/`ruFlo`, and `SPARC`) identified **four structural gaps** needed to turn `2brain` into a complete Rust-only platform for **autonomous knowledge aktualization** and **grounded deep research**:

1. **Sequential single-track controller:** `InvestigationSession::decide_next` picks one local route at a time; there is no parallel multi-branch fan-out (`2–5` tracks), per-branch budget enforcement, straggler cutoff, or external search/fetch port.
2. **Disconnected actualization signals:** `tb-gardener::cognitive` (`Biased/Focused/Diversified/Dispersed` + age half-life) and `tb-cognition` (`evolution::diff_snapshots`, `is_durable_kind`, `audit_contradictions`, `CriterionSpec`) are not unified into a single prioritized actualization queue with cascade invalidation (`ReTree` dependency backtracking).
3. **Missing InfraNodus discourse steering & cross-layer diff:** Current cognitive classification lacks top-4 BC community Shannon entropy ($E$), state-conditioned triad selection (`insightClusters` + `gapDepth`), agent reasoning-trace steering (`optimize_reasoning`), and cross-layer comparison (`compare_with`: typed vault graph vs. codebase graph or transient external co-word graph) without polluting `TypedLinkGraph` with raw untyped edges.
4. **No trajectory learning or static-threshold replacement:** Execution outcomes (`RunReceipt`, `EpisodeObservation`) are not yet fed into an adaptive cheapest-first cascade router (`ruFlo` $\text{Beta}(\alpha,\beta)$ Thompson sampling bandit).

## Architectural Decisions

### 1. Three-Plane Storage Separation (`NoeVera` Contract)
Without breaking `tb-type-system`, notes and state map strictly to three planes:
- **Evidence Plane (`inbox/`, `sources/`):** immutable source captures carrying `source_url`, `content_sha256`, `^block-id` passage anchors, and applicability `scope` conditions.
- **Synthesis Plane (`knowledge/`):** curated `insight`, `pattern`, `decision`, `claim`, and `moc` notes; promoted claims require non-empty evidence pointers (`Support(s)`) and pass `KARMA`-style schema alignment + `SpeculativeOverlay` checks.
- **Agent Memory & Telemetry Plane (`.2brain/engine/`):** `TaskPacket`, `RunReceipt`, `GardenerCheckpoint`, `ReviewDecision`, and `EpisodeObservation` trajectories.

### 2. Wave 44 — InfraNodus Cognitive Steering & Knowledge Aktualization Engine
- **WWW '19 `(M, C, E)` Diversity & `insightClusters` Triads (`tb-cognition` / `tb-gardener`):**
  - Compute top-4 highest-betweenness community Shannon entropy $E \in [0, 2.0]$ bits alongside Louvain modularity $M$ and largest-cluster share $C$ to classify `Biased` / `Focused` / `Diversified` / `Dispersed` and pick state-specific 1–3 cluster bridge triads (`insightClusters` + `gapDepth`).
  - Support on-demand **cross-layer relational diffs** (`compare_with` — vault vs. external corpus/code co-occurrence) strictly in ephemeral analysis buffers (`0` pollution of `TypedLinkGraph` CSR edges).
- **Unified Aktualization Queue & Dependency Invalidation:**
  - Compose `diff_source_hashes` (OpenWiki content hashes), `evolution::diff_snapshots`, `is_durable_kind`, feedback-reinforced `assess_decay`, and `audit_contradictions` into a single deterministic `BTreeMap`-ordered queue.
  - When a source note or primary claim changes or is refuted, emit `ReTree`-style dependency-invalidation transitions (`aging` / `stale`) for downstream synthesis notes — never silently deleting historical notes.
- **Automated Hygiene Execution (`2brain garden hygiene --apply`):**
  - Emit validated `2brain.procedure/v1` specs for safe edits (wikilink additions, `aging` transitions, MOC rebalancing) gated by `evaluate_overlay` + `git worktree` rehearsal + `doctor --strict`, while quarantining `merge`, `supersede`, and conflicting claims in `tb-govern`.

### 3. Re-Sequenced Execution Waves (Waves 45A–47, per `STRATEGY.md`)
Post-Wave-44 review split the remaining scope into risk-ordered waves so real vault telemetry precedes adaptive bandit training:
- **Wave 45A (Live-Vault Validation & Controlled Swap):** Read-only validation of `2brain actualize`, `doctor --strict`, and `garden hygiene --dry-run` on frozen `/root/vault` copies, followed by a controlled `/usr/local/bin/2brain` engine swap under the golden wire contract to collect real `RunReceipt` and `EpisodeObservation` trails.
- **Wave 45B (Rust-Only Tooling & MCP 2.0 `completion/complete`):** Port `scripts/extract_error_fixes.py` and `tools/extract_transcript_corrections.py` into pure-domain (`0` I/O, Miri-clean) Rust + `2brain extract` CLI subcommands, retire legacy `scripts/enrich_llm.py`, and implement active MCP 2.0 `completion/complete` (`enable_completions()`, Rule #18 repo-isolated; note `logging` is deprecated by SEP-2577 and SEP-2663 exposes `get_task`/`update_task`/`cancel_task`).
- **Wave 46 (`tb-research` — SPARC 5-Phase Deep-Research Engine, `0` I/O, Miri-clean):**
  1. **Specification (Scope & Local Recall):** Clarify acceptance criteria ($\ge 3$ ACs) and mandatory local `2brain` recall (`wakeup` + `search` + `context` + `detect_gaps`) *before* external search (`NoeVera`: `-64%` wasted external calls).
  2. **Pseudocode / Query Plan:** Compile `max_depth`, `max_breadth`, per-branch call budgets (`8–12` ops), total token/cost caps, and wall-clock `timeout` into a deterministic plan (`InvestigationBudget`).
  3. **Parallel Fan-Out (`ReTree` + `EvidenceTree`):** Spawn `2–5` non-overlapping read-only tracks writing bounded `ReTree` nodes ($\le 140$-word summaries + `^block-id`/passage-index pointers, $O(1)$ per-step context growth), with asynchronous straggler cutoff.
  4. **Adversarial Refinement (`optimize_reasoning` + `e-process` + `KARMA`):** Run InfraNodus $(M, C, E)$ on the intermediate research graph (at most **1** targeted gap-filling pass), evaluate statistical stopping (`EvidenceTree` e-process / `CriterionSpec`), and retain unresolved conflicts side-by-side in a mandatory `Unresolved & Conflicting Evidence` section.
  5. **Grounded Completion (`SpeculativeOverlay` + Writeback):** Write primary captures to the Evidence Plane, promote verified synthesis via `ProcedureSpec` + worktree rehearsal, and update `tb-cognition::experience` records.
- **Wave 47 (Adaptive Cascade Routing — $\text{Beta}(\alpha,\beta)$ Thompson Sampling Bandit):**
  - Implement a pure-Rust Miri-clean Thompson bandit (`~45 µs`) selecting `T0 / T1 / T2 / T3` strategies from real `RunReceipt` and `EpisodeObservation` outcomes accumulated since Wave 45A–46, gated by `evaluate_experience_promotion` + `evaluate_paired_experiment` (G5), avoiding unverified LoRA/EWC++ weight mutations inside the store.
  - Keep `2brain-engine.service` keyless/network-denied (`daemon`/`mcp`) and `2brain-gardener.timer` credentialed via `systemd` `LoadCredential=`.

## Non-Goals & Rejected Patterns
- **No neural weight mutation inside the vault:** All adaptation remains explicit in deterministic YAML policies, Git-tracked Markdown, and auditable Beta priors — never hidden LoRA/EWC++ adapter weights.
- **No distributed BFT/Raft/Gossip swarm consensus:** Single-coordinator Rust orchestration + isolated Git worktrees + CAS outcome journals eliminate consensus overhead.
- **No external DB runtime dependency:** Plain Markdown + rebuildable memory/segment artifacts (`RVF`/`.tbvec`-inspired CoW caches where needed) remain authoritative.
