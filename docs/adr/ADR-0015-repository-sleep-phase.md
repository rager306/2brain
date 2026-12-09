# ADR-0015: Repository Sleep Phase & Authoritative Companion Harness ("Dreams") Contract (Waves 48A–48C + 47/48D)

- **Status:** Implemented — Waves 48A (`C1-Topo`, `C1-FPA`, `C6`), 48B (`C2`, `C4`, Amendments #3–#5), 48C (`C3`, `C5`), & Wave 47/48D (`C7` `eval-sleep` + `Beta(α, β)` Thompson Bandit) Complete
- **Date:** 2026-12-09
- **Extends:** [`ADR-0013`](ADR-0013-rust-gardener-agentic-layer.md), [`ADR-0014`](ADR-0014-deep-research-and-aktualization-cascades.md)
- **Normative Contract:** [`spec/04-repository-sleep-and-dreams-contract.md`](../../spec/04-repository-sleep-and-dreams-contract.md)
- **Tracking Issue:** `rager306/2brain#5`
- **Scope:** `tb-contracts`, `tb-syntax`, `tb-schema`, `tb-search`, `tb-cognition`, `tb-gardener`, `tb-app`, `tb-fs-git`, `tb-journal`, `tb-ipc`, `tb-mcp`, `two-brain`

## Context & Problem Statement

After shipping Wave 44 (`actualize`, `ReTree` cascades, InfraNodus `(M, C, E)`, `FileFeedbackStore`), Wave 45B (pure-Rust `2brain extract error-fixes|transcript-corrections`, MCP 2.0 `completion/complete`), and Wave 46 (`tb-research` SPARC engine, `tb-web`, shared `rehearsal.rs`, `--emit-episodes`), `2brain` already provides ~65–70% of the deterministic foundation for **Memory-Centric Continual Learning** without neural weight updates.

GitHub Issue `rager306/2brain#5` proposes closing the remaining gap via a **Repository Sleep Phase (`2brain sleep`)** for Git-versioned, in-repo agent memory (`.2brain/memory/`), FPA serving deduplication, code-anchor verification, ACE incremental delta curation, dual-mode execution (`staged` / `safe-auto`), fast `wakeup --dirty-paths` recall, and `2brain experiment eval-sleep`.

Crucially, **`2brain` is the authoritative requirement-setting center**: external harness plugins (such as `agy-dream`, IDE lifecycle hooks, Hermes/cron runners, or CI jobs) must adapt to `2brain`'s versioned contracts rather than `2brain` bending its storage, R12 negative memory, or extraction schemas around plugin-private formats.

A codebase-grounded audit of `/root/2brain-v2` against Issue #5 uncovered **7 concrete architectural collisions** that MUST be resolved in the contract before implementation begins.

## Decision — 7 Codebase-Grounded Amendments to Issue #5

1. **Centralized `MemberPaths` Translation for `memory_root` (`C1-Topo`):**
   - *Finding:* `tb-fs-git` (`lib.rs`, `confinement.rs`, `scanner.rs`, `git_ops.rs`) and `cmd_daemon.rs` watcher currently assume `member_root == note_root` across CAS reads/writes, `git add`, `read_exact_at_git_ref_impl`, `load_snapshot_at_git_ref`, `load_cochange_commits_impl`, `load_git_renames_impl`, and `refresh_snapshot_incremental`. (Also note `confinement.rs:31-42` already places the lock at `<member_root>/.2brain/engine/write.lock`; `ARCHITECTURE.md` drift fixed alongside this ADR.)
   - *Decision:* Keep `Locator.path` canonical relative to `note_root` (`<member_root>/<memory_root>`) so wikilinks stay clean (`[[facts/foo]]`), and route all 7 filesystem/Git/watcher touchpoints through ONE `FsWorkspaceStore` `MemberPaths` translation (`note_rel_to_member_rel` / `member_rel_to_note_rel`) with `O_NOFOLLOW` confinement.

2. **FPA Filtering Strictly at Retrieval Admission, Preserving Companion Poles & `SEM-09` (`C1-FPA`):**
   - *Finding:* `tb-search::FreshnessMeta::from_fields` does not currently parse `freshness: stale`; `tb_context` Pass 1 Companion Hydration (`context.rs:453-676`, `w40_b4`) requires `superseded`/`conflicts_with` notes to stay in `scoped_claims` and CSR edges; `claims.rs:345-350` sets `TemporalStatus::Superseded` unconditionally without checking `as_of`; and `SEM-09` exact search must remain honest for literal audits.
   - *Decision:* Keep degraded/historical notes in `VaultSnapshot`, `TypedLinkGraph`, and `scoped_claims`; parse `freshness: stale` in `FreshnessMeta`; apply FPA exclusion and `family:` deduplication strictly to conceptual `tb_search` (`exact: false`, `include_historical: false`) and `tb_context` primary retrieval/seeds while preserving Pass 1 `exception_or_pole` hydration, Pass 2 `audit_contradictions`, `as_of` point-in-time semantics, and `compute_context_etag` hashing of FPA options.

3. **Atomic Multi-File Batch Commit for `SupersedeNote` (`C3` / `C5`):**
   - *Finding:* `App::run_procedure_scoped` (`procedures.rs:640-726`) executes steps one file at a time with separate `write.lock` acquisitions and separate Git commits, breaking on first failure with no cross-step rollback.
   - *Decision:* Execute `SupersedeNote` (create replacement + mark old note `status: superseded`) and multi-file sleep delta batches atomically under **one `write.lock` and one Git commit** via an extended atomic batch commit (building on `commit_ingest_batch` / `rehearsal.rs`) while persisting `2brain.run-receipt/v1` via `RunReceiptStorePort`.

4. **Single-SSOT Negative Memory (`review-decisions.jsonl`) vs. Delta-Signature Tombstones (`C4`):**
   - *Finding:* `review-decisions.jsonl` (`tb-fs-git/src/lib.rs:785-834`) already implements R12 negative memory consumed by `actualize.rs`, `tb_detect_gaps`, `tb_orient`, `tb_mentions`, `tb_list_decisions`, and `tb_context`. A second repo-scoped tombstone file suppressing vault-note findings would create split-brain invisibility across MCP/CLI tools.
   - *Decision:* Route `2brain sleep reject --tombstone` for vault-anchored notes/actualization/gap findings directly into `review-decisions.jsonl`. Restrict CRC-32 framed `<member>/.2brain/engine/sleep-tombstones.jsonl` (in `tb-journal`, cap `2,000`) strictly to unpromoted external delta signatures (`<cid>:<step>`, `normalized_text_sha256`, `error_signature`).

5. **Promote Pure-Domain `tb-gardener` & `rehearsal.rs` to Default Build (`C3` / `C5`):**
   - *Finding:* Issue #5 requires deterministic `2brain sleep` in default builds (`0` `tb-llm`), yet `tb-gardener` is currently `optional = true` in `two-brain/Cargo.toml`, absent from `tb-app/Cargo.toml`, and `rehearsal.rs` is gated behind `any(feature = "gardener", feature = "research")`.
   - *Decision:* `tb-gardener` is already `#![forbid(unsafe_code)]`, `0` I/O, `0` network, Miri-clean, and permitted in default builds by `scripts/check_layer_deps.py` (only `tb-llm` and `tb-web` are network-gated). Promote `tb-gardener` and `rehearsal.rs` to non-optional dependencies while keeping `tb-llm` and LLM Reflector/Curator stages strictly behind `#[cfg(feature = "gardener")]`.

6. **Git Index-Safe `--apply-target live` & Native `2brain extract --format sleep-delta` (`C5`):**
   - *Finding:* `rehearsal.rs::check_git_clean_excluding_stage` rejects dirty source files outside `.2brain/`; committing `-- .2brain/memory/` while the user holds staged code edits in `.git/index` risks index interference; and `2brain extract error-fixes` currently emits untagged `ErrorFixAtom` (`error_signature`, not `kind: "error_fix"`), while `extract transcript-corrections` writes Markdown drafts.
   - *Decision:* Keep `--apply-target branch` (`2brain/sleep/<repo>/<cycle-id>` in an RAII-cleaned temporary `git worktree`) as the default for `--mode safe-auto`; make opt-in `--apply-target live` isolate Git staging (clean `.2brain/memory/` + temporary `GIT_INDEX_FILE` from `HEAD` or clean index check) with path-scoped restoring-commit rollback; and add `--format sleep-delta` emitting canonical `2brain.sleep-delta-input/v1` to both `2brain extract` subcommands (while normalizing `agy-dream.export/v1` at the CLI intake boundary).

7. **Unified `SleepEvalEpisode -> EpisodeObservation` Telemetry & Wave 47 Convergence (`C7`):**
   - *Finding:* `tb-cognition::experience` (`evaluate_experience_promotion`) and `tb-cognition::experiment` (`evaluate_paired_experiment`) already enforce Rules #20 and #37 (holdout isolation, critical-violation veto, rank/NDCG non-regression, checked `u128` accounting), and Wave 46 (`2brain research --emit-episodes`) emits `EpisodeObservation`.
   - *Decision:* Define `SleepEvalEpisode` as a strict superset of `EpisodeObservation` (`to_episode_observation()`), delegate base G5 promotion/regression gating to `evaluate_experience_promotion`, add `ΔP_t` / 4-gate MCCL cascade / backward-transfer forgetting veto / counterfactual `applied_op_id` attribution on top, and pair `eval-sleep` with Wave 47's $\text{Beta}(\alpha, \beta)$ Thompson Bandit over one unified episode trail.

## Adjusted Phased Delivery Plan

1. **Wave 45A (Prerequisite for Live Telemetry / Wave 47):** Merge `feat/wave46-tb-research` -> `main`, validate on frozen `/root/vault` copy, and execute controlled `/usr/local/bin/2brain` swap under the golden wire contract. *(Note: Waves 48A–48C can be developed in code repos without blocking on the live `/root/vault` swap; Wave 45A is a hard gate only before live calibration and Wave 47 Bandit.)*
2. **Wave 48A (`C1` + `C6` — Topology, FPA & Fast Recall) — _Implemented_:** `MemberPaths` (`memory_root` across `tb-fs-git` + watcher with zero-TOCTOU `note_root_fd`), `2brain init --in-repo`, `freshness: stale`/`aging` + orthogonal FPA serving admission + `family:` dedup (preserving Pass 1 companion poles, `SEM-09`, `as_of` parity across `claims`/`search`/`context`, and ETag), pre-extracted `VaultSnapshot::recall_index`, and bounded `wakeup --dirty-paths` over daemon IPC.
3. **Wave 48B (`C2` + `C4` + Atomic Substrate) — _Implemented_:** `CodeAnchorRef`/`CodeAnchorCheck` + confined `WorkspaceStore::verify_code_anchors`, `ActualizationReason` code-drift variants + fingerprinting, promoted pure-domain `tb-gardener` + `rehearsal.rs` to default build, `SleepPolicy`/`SleepCycleBudget` + wiki-to-corpus cap, R12 reuse (`review-decisions.jsonl`) + CRC-32 `sleep-tombstones.jsonl` (`journals/sleep-tombstones` in `doctor`), and atomic multi-op batch commit (`FsWorkspaceStore::commit_atomic_batch` + `App::supersede_note_atomic` + `RunReceipt`).
4. **Wave 48C (`C3` + `C5` — ACE Delta Curation & Dual-Mode `2brain sleep`) — _Implemented_:** `2brain.sleep-delta/v1` + pure-domain Miri-clean `delta_merge` + shrink/link guards, `2brain extract --format sleep-delta`, pre-egress `--delta` DLP + transcript-grounding gate, `2brain sleep run|status|review|accept|reject|rollback` (`staged` default, `safe-auto` `branch`/`live`, `audit_only_paths` hard refusal, `RunReceipt` + `2brain.sleep-cycle/v1`), and strict `2brain.cli-schema/v1` registration off MCP `TOOL_CATALOG`.
5. **Wave 47 + 48D (`C7` + Adaptive Thompson Bandit) — _Implemented_:** `tb-cognition/src/sleep_eval.rs` (`2brain experiment eval-sleep`, `2brain.sleep-eval/v1`) + pure-Rust Miri-clean $\text{Beta}(\alpha, \beta)$ Thompson Sampling Bandit (`tb-cognition/src/bandit.rs`, `2brain experiment bandit`, `2brain.bandit/v1`) consuming unified `EpisodeObservation` trails from Waves 45A, 46, and 48C.

## Verification Gates

- `python3 scripts/check_layer_deps.py` (`0` domain/serving leaks; `tb-llm`/`tb-web` remain optional and off default features).
- `just miri tb-contracts`, `just miri tb-search`, `just miri tb-cognition`, `just miri tb-gardener`, `just miri tb-research` (`0` UB).
- `just gate` (default) + `clippy -D warnings` / `nextest` under `--features research`, `--features gardener`, and `--all-features`.
- Strict schema bijection in `tests/schema_cli.rs` and `tb-mcp::mcp_tests` (MCP tool counts frozen; `2brain sleep` remains CLI-only outside MCP `TOOL_CATALOG`; `tb_wakeup` and `tb_search`/`tb_context` optional args remain backward-compatible).
- Dedicated regression tests for all 7 amendments (`MemberPaths` `at_commit`/watcher/co-change parity, `w40_b4` companion-pole preservation under FPA, atomic `SupersedeNote` rollback, R12 vs delta-tombstone separation, index-safe `live` vs `branch` isolation, and backward-transfer forgetting veto).
