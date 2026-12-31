---
name: 2brain
last_updated: 2026-12-31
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

Merge Wave 46 (`feat/wave46-tb-research`) into `main`, validate Wave 44–46 (`2brain actualize`, `doctor --strict`, `garden hygiene --dry-run`) on frozen copies of `/root/vault`, then execute a controlled `/usr/local/bin/2brain` swap under the golden wire contract to accumulate real `RunReceipt` and `EpisodeObservation` trajectories.

_Why it serves the approach:_ Real vault telemetry grounds actualization thresholds and supplies authentic trajectories before continual-learning eval and adaptive bandit routing are promoted.

### Waves 48A–48C — Repository Sleep Phase & Authoritative Dreams Contract (`ADR-0015`, `spec/04`)

Establish `2brain` as the authoritative requirement-setting center for Git-versioned in-repo agent memory (`.2brain/memory/`) and companion harnesses (`agy-dream`, IDE hooks, cron/CI):
- **Wave 48A (`C1` + `C6`):** `MemberPaths` (`memory_root` translation across `tb-fs-git` and watcher), `2brain init --in-repo`, FPA retrieval admission + `family:` deduplication (preserving Pass 1 companion poles, `SEM-09`, `as_of`, and ETag), and fast `wakeup --dirty-paths` over daemon IPC (`~30 ms`, `0` LLM).
- **Wave 48B (`C2` + `C4` + Atomic Substrate):** Confined `WorkspaceStore::verify_code_anchors`, code-drift `ActualizationReason` variants, pure-domain `tb-gardener` + `rehearsal.rs` in default builds (`tb-llm` strictly behind `--features gardener`), `SleepCycleBudget` + wiki-to-corpus cap, single-SSOT R12 negative memory (`review-decisions.jsonl`) + CRC-32 `sleep-tombstones.jsonl` for delta signatures, and atomic multi-file batch commits for `SupersedeNote`.
- **Wave 48C (`C3` + `C5`):** `2brain.sleep-delta/v1` + Miri-clean `delta_merge` shrink/link guards, `2brain extract --format sleep-delta`, pre-egress DLP + transcript-grounding verifier, dual-mode `2brain sleep run|status|review|accept|reject|rollback` (`staged` default, `safe-auto` branch/live with path-scoped restoring-commit rollback, hard refusal of `audit_only_paths`), and optional LLM Reflector/Curator behind `--features gardener`.

_Why it serves the approach:_ Turns `2brain` into the single deterministic authority for repository-scoped continual memory without database runtimes, dual-writer corruption, or serving-path LLM coupling.

### Wave 47 + 48D — Continual-Learning Eval & Adaptive Thompson Bandit Cascade

Pair pure-domain `2brain experiment eval-sleep` (`ΔP_t`, 4-gate MCCL retention cascade, backward-transfer forgetting veto, counterfactual `applied_op_id` attribution delegating core G5 gates to `evaluate_experience_promotion`) with a Miri-clean `Beta(α, β)` Thompson sampling router over `T0/T1/T2/T3` strategies driven by unified `EpisodeObservation` trails from Waves 45A, 46, and 48C.

_Why it serves the approach:_ Replaces static routing thresholds with auditable, non-neural adaptation protected by strict forgetting and regression gates.

## Milestones

- **2026-12-09** — Wave 44 (`ae760ab`): InfraNodus `(M, C, E)` parity, `ReTree` actualization cascades, `FileFeedbackStore`, `tb_actualization_queue`.
- **2026-12-09** — Wave 45B (`8b3b641`): Pure-Rust `2brain extract error-fixes|transcript-corrections` and MCP 2.0 `completion/complete`.
- **2026-12-09** — Wave 46 (`79be602`, `feat/wave46-tb-research`): Pure-domain `tb-research` SPARC engine, SSRF/DNS-pinned `tb-web`, `2brain research` CLI, shared `rehearsal.rs`, and `--emit-episodes`.
- **2026-12-09** — Waves 48A–48C (`9f8c08b`, `005f93f`, `4fa8433`): Repository Sleep Phase (`ADR-0015` / `spec/04`) — in-repo `MemberPaths` + `init --in-repo`, FPA serving admission + `wakeup --dirty-paths`, confined code-anchors + sleep budgets + CRC-32 tombstones + atomic `SupersedeNote`, ACE `delta_merge` + `extract --format sleep-delta` + dual-mode `2brain sleep`.
- **2026-12-09** — Wave 47 + 48D (`tb-cognition::{sleep_eval, bandit}`): Continual-learning `2brain experiment eval-sleep` (`ΔP_t`, 4-gate MCCL cascade, backward-transfer forgetting veto, counterfactual `applied_op_id` attribution) and pure-Rust Miri-clean `Beta(α, β)` Thompson Sampling Bandit (`2brain experiment bandit`).
- **2026-12-11** — Wave 45A & CI Hardening (`cf15512`, `14cfc40`): Frozen `/root/vault` golden wire validation (`38/38` RO tools + MCP 2.0 completions), controlled `/usr/local/bin/2brain` live swap, `SEM-99` FPA parity + `run_semantic_suite.py` wired into `just gate`.
- **2026-12-22** — Waves 48.5, 49, 49.5, 50B & `v0.10.0` Live Swap (`10b2bba`): Fixed ADR-0009 D4 `FileOutcomeSession` pre-effect transition corruption, expanded `tools/capabilities.json` to `20/20` (`U17–U20`), shipped deterministic `claim_grounding`, `rejected_approach` Do-Not-Retry recall, `idleMs`/`--cli-quota-protected`, fallback `RunManifest` provenance, 8-module `schema_cmd/`, `15/17` mechanical `#![forbid(unsafe_code)]`, merged PR `#13` (Linux + macOS CI green), swapped `/usr/local/bin/2brain` to `0.10.0`, quarantined the Dec 17 corrupt journal, and restored green `2brain-health-audit.service`.
- **2026-12-23** — Wave 51A (Concurrency, Isolation & Transaction Hardening): Isolated and bounded `ReadLedger` per HTTP session (`for_session()`, `MAX_ARMED_READS = 1024`), moved daemon `tb_watch` off `spawn_blocking` onto cancel-safe `tokio::sync::watch::Receiver<u64>`, added pre-execution `CancellationToken` checks and `tb-ipc` `Semaphore(128)`, hardened `write.lock` to `openat(O_NOFOLLOW)+(st_dev, st_ino)` + `audit.jsonl` `fsync(parent_fd)`, fixed `analyze_topology` lock-inside generation fence, wired startup + periodic `auto_compact_outcome_registry`, failed closed on watcher thread spawn, deduplicated `--in-process` resource notifications, and propagated `RecvError::Lagged` -> `notifications/resources/list_changed`.
- **2026-12-23** — Wave 51B (Observability, IPC Correlation & Cached Audit Head): Shipped zero-dep canonical `2brain.log/v1` JSONL wide-event logging on `stderr` for daemon lifecycle/watcher/compaction, Streamable HTTP access/rejections (`401`/`403`/`408`), and slow/error IPC dispatches; added stripped `_trace` (`trace_id`/`principal`) IPC correlation + bridge reconnect jitter; added lock-protected `(dev, ino, size, mtime, ctime, tail)` chain-head caching in `FileAuditLog` (eliminating `2*O(M)` double scans per mutation); and added end-to-end legacy HTTP session isolation and `--in-process` dedup tests.
- **2026-12-23** — Wave 52A+52B (Atomic Multi-File Commits, Incremental Reload & Silent-Cap Completeness): Routed single-repo `tb_batch`, `tb_promote`, `tb_rename_block_id` (with Rule #18 `scope_repo` wiring), and `tb_rename_type` through `commit_atomic_batch` + `refresh_after_mutation_for` (ONE lock, ONE Git commit, full rollback, `14.6 ms` incremental reload vs `2.6 s` full reload); closed silent truncation across `tb_context` (fixing Rule #18 neighbor starvation + ETag-hashed `rationale_*_total`), `tb_wakeup` (`section_limits` + digest overflow notices), `TopologyReport`, `CommunityReport`, `PeelReport`, `DiscourseStateReport`, and `CrossLayerDiff` (`#[serde(default)]` backward-compatible).
- **2026-12-23** — Wave 52C (Stopwords SSOT, `EnvConfig` + Provider Catalog, Corrupt-JSON Quarantine & CI Hygiene): Deduplicated EN/RU stopwords into `tb-syntax::stopwords`; centralized all production env reads into `env_config.rs` + `tb_ipc::two_brain_home_dir` (enforced mechanically by `scripts/check_layer_deps.py`) and unified `enrich_llm.rs` with `garden::providers` (`TWOBRAIN_ENDPOINT_*`); added zero-TOCTOU `2brain doctor` (`journals/json-stores`) quarantine for corrupt `runs/`/`tasks/` JSON behind `--fix --unsafe-fixes` (skipped under `--repo`); and wired `actionlint`, `zizmor`, `gitleaks`, and pinned-nightly `miri` into `.github/workflows/ci.yml`.
- **2026-12-25** — Rust `1.100.1` Toolchain Migration, Cargo Lints, `deslop-please 0.3.0` & Profiling Recipes: Migrated `2brain-v2` (and legacy `2brain`) to Rust `1.100.1` with synchronized CI/release pins (retaining `rust-version = "1.99"` for `nightly-2026-08-21` Miri/Cranelift parity), `STANDARD.md` scaffolding (`.vscode/settings.json`, `clippy.toml`, `.config/nextest.toml`, `[profile.debugging]`, `deny.toml` v2 `[advisories]`), `[workspace.lints.cargo]` + `allow_attributes_without_reason` (`10` unused deps pruned, `0` bare `#[allow]`), `serde_json 1.0.157`, `deslop-please 0.3.0` (`arch-lint` + PR ratchet), `audit-fleet.sh` green (`1.100.1 / yes / ok / zero-copy`), and `mold --compact-debug` / sample-PGO recipes.
- **2026-12-25** — Rust `1.100.1` Wave 2 (Stdlib File Locks & Dependency Modernization): Removed `fs4` in favor of `std::fs::File::{lock, lock_shared, try_lock}` (dropping duplicate `rustix 0.38` / `linux-raw-sys 0.4` / `hashbrown 0.15`), upgraded `saphyr 0.4.1`, `notify 9.0.1` (`BSL-1.0` in `deny.toml`), `memchr 2.8.4`, `getrandom 0.4.4`, and `serde 1.0.230` (clearing yanked `1.0.229`), superseding Dependabot PRs `#2/#3/#6/#8/#9/#10/#14` with 100% `just gate`, `just arch-lint`, and 8-crate `just miri` (`0` UB).
- **2026-12-25** — Rust `1.100.1` Wave 3 (Profile A `BeautifulRust` Lints, Lockfile Refresh & CI Sync): Enabled `rustdoc::broken_intra_doc_links = "deny"` and Profile A Clippy lints (`allow_attributes`, `unwrap_used`, `panic_in_result_fn`, `clone_on_ref_ptr`, `rc_buffer`, `string_add`), converted `CochangeCache` and `TwoBrainMcp` tool lists to `Arc<[T]>`, refreshed `Cargo.lock` (`tokio 1.55.0`, `rmcp 3.16.0`, `rustls 0.23.49`, `http 1.6.0`, `hyper 1.13.1`, dropping duplicate `syn v2.0.119`), synced `taiki-e/install-action@v2.91.6` (superseding PR `#17`), and added `gitleaks protect --staged` to `Justfile` `gate-fast`.
- **2026-12-25** — `v0.10.1` GitHub Release & Controlled Live Swap (`545e78d`): Published `v0.10.1` (Linux + macOS auditable tarballs, CycloneDX 1.5 SBOMs, SLSA attestations), verified golden-wire parity on a detached `/root/vault` worktree, swapped `/usr/local/bin/2brain` with `v0.10.0` backup (`2brain.log/v1` wide events + startup outcome compaction active), and fixed `/usr/local/bin/2brain-health-audit.sh`.
- **2026-12-26** — Rust `1.100.1` Wave 4 (Profile A `cast_sign_loss` + `redundant_clone` & `rmcp 3.17.0`): Enabled `clippy::cast_sign_loss = "warn"` (`22` sites closed via `div_ceil`, `saturating_add_signed`, `u64::try_from`, `.cast_unsigned()`, and finite clamping) and `clippy::redundant_clone = "warn"` (`119` warning sites eliminated across `26` files) in `Cargo.toml`, and refreshed `Cargo.lock` (`rmcp 3.17.0`, `uuid 1.30.0`).
- **2026-12-26** — Rust `1.100.1` Wave 5 (Full Profile A `BeautifulRust` Completion): Enabled `clippy::cast_possible_truncation = "warn"` across all 17 crates (`118` sites across `35` files converted to checked/saturating `try_from`, `to_le_bytes()`, shared `node_id`/`ratio_to_bps` helpers, and 5 documented finite float-narrowing `#[expect]`s), completing 100% of the Profile A `BeautifulRust` workspace lint set.
- **2026-12-26** — Rust `1.100.1` Wave 6 (`deslop-please 0.3.0` Debt Reduction & `thiserror 2.0.23`): Eliminated all `8/8` `field-leak` entries and broke `5` 2-module cycles (`-13` entries removed from `.deslop-please.allow`, preserving serving/CLI contracts) across `tb-search`, `tb-cognition`, `tb-gardener`, `tb-app`, `tb-journal`, `tb-mcp`, `tb-llm`, and `two-brain`, and refreshed `thiserror 2.0.23`.
- **2026-12-27** — Wave 7 (Zero `module-cycle`s Workspace-Wide, `agy-dream` Delegation & Frozen Sleep Baseline): Eliminated all `3` remaining multi-module cycles (`tb_app` 3-way, `tb_app` 5-way, `tb_gardener` 5-way) and dropped `mutations.rs` below `2,000` LOC (`.deslop-please.allow`: `44 -> 40` suppressions, `0` `field-leak`, `0` `module-cycle`), added legacy `agy-dream.export/v1` camelCase/default-producer compat in `tb-gardener::sleep_delta`, shipped `agy-dream v1.11.0` authoritative `2brain` wakeup/sleep delegation, resolved the 5 ambiguous `[[memcredit-decision-utility-memory]]` links in `/root/vault` (`doctor` `exit 0`, `14/15` pass), and captured the first frozen-vault `2brain sleep` / `eval-sleep` / `bandit` baseline (`4.6s` staged, `9.0s` safe-auto branch, `3.6s` rollback on `2,270` notes).
- **2026-12-31** — Waves 53–56 & Single-Repo Consolidation (`0211443`, `47999dc`, Wave 56): Shipped CLI `BrokenPipe` safety, residual cap totals, durability reconciliation, `current_thread` stdio MCP, watcher/mutation coordination (`InFlightMutationGuard`), CoW incremental search/graph reloads (`41–47 ms` vs `2.8–3.8 s` cold), zero-alloc bilingual `grep_text` (`~40–65 ms`), generation-fenced `health_grade` and `graph_shape` caches, zero-clone `resolve_link_status`, upgraded `saphyr 0.5.0`, `tokio 1.55.1`, `thiserror 2.0.27`, and `taiki-e/install-action v2.91.11`, and consolidated `/root/2brain` as the sole canonical repository (`rager306/2brain-rd` archived read-only).
- **2026-12-31** — Wave 57 (`tb-cognition::sleep_eval`, `two-brain`): Added 4th-axis memory utilization discipline audit (`UtilizationDisciplineReport`: over-personalization / unsolicited citation rate + fail-closed zero-tolerance verbatim shadow-guardrail leakage veto across paired & unpaired holdout candidates + `shadow_leaks` counterfactual `applied_op_id` deactivation) to `2brain experiment eval-sleep` (`2brain.sleep-eval/v1`, `0` I/O, Miri-clean, `0` serving-path LLM coupling).
- **Next** — Cut `v0.10.2` release & controlled live swap (shipping Waves 4–7 and 53–57 with golden wire parity), accumulate real `EpisodeObservation` trails into `eval-sleep` / `bandit` calibration, and evaluate deterministic 3-state `Active/Shadow/Unused` admission under G5 gating once real telemetry confirms over-personalization or shadow leakage.
