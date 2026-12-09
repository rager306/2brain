# Changelog

All notable changes to `2brain` (clean-room MIT single-binary typed knowledge graph and MCP 2.0 server) are documented in this file.

## [Unreleased]

### Highlights
- **Wave 48A — In-Repo Memory Topology (`C1-Topo`), FPA Serving Admission (`C1-FPA`), & Fast `wakeup --dirty-paths` Recall (`C6`, `ADR-0015` / `spec/04`):**
  - **In-Repo Memory Root & Zero-TOCTOU Confinement (`tb-app::fpa`, `tb-fs-git`, `two-brain`):**
    - Added `MemberPaths` (`memory_root`, `code_root`, `audit_only_paths` parsed from `.2brain/repo.yaml`), pre-extracted `NoteRecallMeta` (`VaultSnapshot::recall_index`), and centralized `note_rel_to_member_rel` / `member_rel_to_note_rel` translation across all 7 `tb-fs-git` touchpoints (scanning, CAS reads/writes, `git add`/`commit` with `--literal-pathspecs`, `read_exact_at_git_ref`, `load_snapshot_at_git_ref`, `load_cochange_commits`, `load_git_renames`, and `refresh_snapshot_incremental`) plus `2brain daemon` watcher (`FsWorkspaceStore::refresh_for_watcher`).
    - Hardened `FsWorkspaceStore::note_root_for` to acquire `write.lock` first and hold live `O_DIRECTORY | O_NOFOLLOW`-validated `OwnedFd` handles (`confined_read_bytes_from_dirfd`, `verify_live_cas_from_dirfd`, `open_confined_parent_dir_from_dirfd`, `open_confined_subdir_nofollow`), failing closed with `invalid-repo-manifest` / `invalid-memory-root` surfaced in `2brain doctor` (zero fallback to `member_root`) and rejecting outside-`memory_root` paths in `tb_resolve_member`.
    - Added `2brain init --in-repo` (`in_repo: true` in `2brain.init/v1`) scaffolding `.2brain/{.gitignore,ignore,repo.yaml}` and `.2brain/memory/{MEMORY.md,facts/repository-memory-layout.md,type/{note,fact,decision,playbook}.type.yaml}` with full pre-`mkdirat` `O_NOFOLLOW` leaf preflight, zero overwrite of existing repo files (`README.md`, `AGENTS.md`, root `.gitignore`, `.git/`), and strict `2brain doctor --strict` cleanliness out of the box.
  - **FPA Serving Admission & `as_of` Point-in-Time Parity (`tb-search`, `tb-cognition`, `tb-app`, `tb-mcp`):**
    - Taught `tb_search::FreshnessMeta::from_fields` to recognize `freshness: stale` (`0.3`) and `freshness: aging` (`0.7`), and fixed `tb_cognition::claims::audit_contradictions` (`restore_future_superseded_claims`) to keep claims `Active` as of `as_of` when marked `status: superseded` solely by `NotYetKnown` future superseders.
    - Wired orthogonal `FpaOptions` (`include_historical`, `exclude_proposed`) and `family:` authority deduplication into `tb_search` (pre- and post-hybrid-rerank, bypassed on `exact: true` per `SEM-09`), `tb_context` (lexical, PPR `top_k`/`max_ppr`/co-change, `related_neighbors`, `rationale_hints`, and `compute_context_etag`, while preserving Pass 1 `exception_or_pole` companions), and MCP/IPC dispatch (`dispatch_read.rs`, `schemas.rs`).
  - **Fast Path-Matched `wakeup --dirty-paths` Recall (`tb-app`, `tb-mcp`, `two-brain`):**
    - Extended `2brain wakeup` (`--dirty-paths`, `--max-recall-items`, `--max-recall-bytes`, `--include-historical`), `tb_wakeup` MCP schema, and `2brain schema wakeup` with bounded, FPA-filtered `code_ref > path_glob > module` recall (`wakeup.matched_notes`, zero-noise omitted when empty, DoS caps `MAX_DIRTY_PATHS = 256` / `MAX_DIRTY_PATH_BYTES = 4096` / `MAX_GLOB_SEG_CHARS = 256`, IPC fallback parity on pre-48A daemons), and recorded Rule #54 in `CODING_STANDARDS.md`.
- **Wave 46 — Pure-Domain SPARC Deep-Research Engine (`tb-research`), SSRF-Hardened HTTPS Adapter (`tb-web`), & Feature-Gated `2brain research` CLI (`ADR-0014`, `--features research`, default OFF):**
  - **Domain Core (`crates/domain/tb-research`, `#![forbid(unsafe_code)]`, `0` I/O, Miri-clean):**
    - Implemented compile-time 5-phase SPARC typestate controller (`sparc.rs`: `SparcInit -> SparcSpecified -> SparcRecalled -> SparcPlanned -> SparcFannedOut -> SparcRefined -> SparcEvaluated -> FinalizedResearch`), `>= 3` conjunctive acceptance criteria + DLP-screened `ScreenedQuery` token (`spec.rs`), mandatory Phase 1 local recall with `local_sufficient` short-circuit (`0` external ops), `2..=5` parallel read-only branches (`8..=12` ops/branch), bounded `<= 140`-word `ReTreeNode` compression + untrusted-content sanitizer (`retree.rs`), at most **1** ephemeral InfraNodus `(M, C, E)` refinement pass (`0` CSR pollution), canonical two-sided log-space `EvidenceTree` e-process (`1e-9` Miri-deterministic quantization, dual `(canonical_url, content_sha256)` + `content_sha256` deduplication, mandatory `## Unresolved & Conflicting Evidence` conflict preservation in `evidence.rs`), and grounded Evidence/Synthesis Plane Markdown draft emitter (`writeback.rs`).
  - **Application Ports & Orchestration (`crates/app/tb-app`, `0` I/O):**
    - Added hexagonal `ResearchSearchPort` / `ResearchFetchPort` (`research_port.rs`), `DetectGapsOptions.repo_filter` (`Rule #18`), `collect_local_recall_witness`, registry-aware `resolve_registry_writeback_config`, `SpeculativeOverlay`-gated `build_research_writeback_plan`, independent post-commit `verify_research_postconditions`, and `build_research_episode_observation` (`research.rs`).
  - **Dedicated SSRF-Hardened HTTPS & Offline Fixture Adapter (`crates/adapters/tb-web`, `#![forbid(unsafe_code)]`):**
    - Implemented pure-Rust `tokio-rustls` + `webpki-roots` + `hyper 1` HTTPS transport (zero new dependencies outside `Cargo.lock`) with strict IPv4/IPv6 special-use blocking (`2000::/3` IPv6 allowlist minus IANA special-use sub-blocks), DNS-pinned `SocketAddr` TLS SNI connections (`connector.rs`), port-443-only zero-redirect `Accept-Encoding: identity` `<= 2 MiB` fetches, SearXNG/Brave JSON search (`search.rs`), header-only `RedactedSecret::from_file_nofollow`, and zero-socket `FixtureResearchPort` (`fixture.rs`).
    - Extended `scripts/check_layer_deps.py` to enforce 17-crate boundaries (`tb-web` isolated strictly outside domain, `tb-app`, `tb-fs-git`, `tb-journal`, `tb-skills`, `tb-ipc`, `tb-mcp`, and `tb-llm`, and excluded from `two-brain` default features).
  - **Feature-Gated CLI & Shared Worktree Rehearsal (`crates/bin/two-brain`, `--features research`):**
    - Promoted shared detached `git worktree` + `doctor --strict` rehearsal into `src/rehearsal.rs` (`rehearse_and_apply_creates`), added `2brain research` (`cmd_research.rs`, `cmd_research_writeback.rs`, `2brain.research/v1`, registered in `2brain schema` for `40/41/47/48` feature-matrix bijection) strictly outside `2brain daemon` and `2brain mcp` (frozen MCP catalog unchanged), with two-layer `DlpQueryScreener`, `JoinSet` parallel fan-out + straggler cutoff, confined `.2brain/research-stage/` default staging, rehearsed `--apply` with `pre-research-*` rollback tag and persisted `RunReceipt`, `--emit-episodes` JSONL output, and Rule #53 in `CODING_STANDARDS.md`.
- **Wave 45B & Strategy Re-Sequencing (`STRATEGY.md`, `ADR-0014`, `tb-mcp`, `tb-cognition`, `two-brain`):**
  - Added [`STRATEGY.md`](STRATEGY.md) and updated [`ADR-0014`](docs/adr/ADR-0014-deep-research-and-aktualization-cascades.md) to sequence Waves 45A (frozen `/root/vault` validation & controlled swap), 45B (Rust-only offline extractors + MCP 2.0 `completion/complete`), 46 (`tb-research` SPARC engine), and 47 (`Beta(α, β)` Thompson bandit over real trajectories).
  - **MCP 2.0 `completion/complete` (`tb-mcp/src/completions.rs`):** Advertised `enable_completions()` in `ServerCapabilities` and implemented `ServerHandler::complete` for `2brain://{repo}/{path}` resource templates and prompts with strict `EgressPolicy` + Rule #18 revoked-repo isolation (`logging` intentionally omitted per SEP-2577 deprecation).
  - **Native Rust Offline Extractors (`tb-cognition/src/{extract_errors,extract_transcripts}.rs`, `two-brain/src/cmd_extract.rs`):** Ported recurring error-fix signature normalization/aggregation (`2brain extract error-fixes`, `2brain.extract-error-fixes/v1`) and 6-detector AGY transcript friction extraction with `recurs` chaining (`2brain extract transcript-corrections`, `2brain.extract-transcript-corrections/v1`) into zero-I/O Miri-clean domain code + zero-TOCTOU `O_NOFOLLOW` CLI (`40` default / `47` gardener CLI schemas in strict clap bijection).
- **Wave 43 — Rust-Only Agentic Gardener Layer (`ADR-0013` MVP-1), Thin `tb-llm` Adapter (`--features gardener`), Modular CLI & `ADR-0014` Specification:**
  - **Domain Core (`crates/domain/tb-gardener`, `#![forbid(unsafe_code)]`, 0 I/O, Miri-clean):**
    - Deterministic DLP scanner (`dlp.rs`: `aho-corasick`, ASCII-mode `(?-u:\b)`/`(?i-u)` `regex-automata`, Shannon entropy outside safe code/wikilink spans) emitting compile-time egress typestates `ClassifiedNote::{HardBlocked, LocalOnly(LocalPayload), CloudEligible(CloudPayload)}`.
    - Sans-IO meta-prompt FSM (`fsm.rs`: `GardenerFsm`, `GardenerCheckpoint`, `DecisionQuestion`, `PredicateExpr`, `normalize_expected_score` with decision token budget accounting) and split fail-closed `2brain.gardener-policy/v1` YAML loader (`policy.rs`, `policy_yaml.rs`).
    - `InfraNodus`-aligned cognitive-state router (`cognitive.rs`: `Biased`/`Focused`/`Diversified`/`Dispersed`), volatile half-life decay (`assess_decay`), `diff_source_hashes` staleness checks, and deterministic frontmatter / `Related` / superseded-MOC sanitizers (`sanitize.rs`).
  - **Hexagonal Ports & Pure-Rust TLS Adapter (`tb-app::llm_port`, `crates/adapters/tb-llm`, `scripts/check_layer_deps.py`):**
    - Added zero-I/O port traits (`LlmDecisionPort`, `LlmGenerationPort`, `LlmBatchPort`) and single egress admission rule (`EgressClass::admit`) in `tb-app::llm_port`.
    - Added thin `tb-llm` adapter over `hyper 1` + `hyper-rustls` (`ring` + `webpki-roots`, zero OpenSSL) supporting OpenAI `/v1/decisions`, `/v1/responses`, `/v1/chat/completions`, `/v1/batches`, Anthropic `/v1/messages`, and validated loopback endpoints. Extended `scripts/check_layer_deps.py` to enforce 15-crate layer boundaries (`tb-llm` isolated strictly outside domain, `tb-app`, `tb-ipc`, and `tb-mcp`).
  - **Feature-Gated CLI & CodeScene Modularization (`crates/bin/two-brain`, `--features gardener` default OFF):**
    - Exposed `2brain garden dlp|hygiene|intake` (`garden/{mod,dlp_hygiene,providers,rehearsal,moc,intake}.rs`) and `2brain enrich llm` (`enrich_llm.rs`, with component-by-component `O_NOFOLLOW | O_DIRECTORY` atomic writes and `ENRICH_MAX_OUTPUT_TOKENS = 2048` headroom for reasoning models) with isolated `git worktree` + `doctor --strict` rehearsal, `FsWorkspaceStore::acquire_repo_write_lock` CAS + rollback protection, Stage C judge re-sanitization/re-classification before cloud egress, and modularized `enrich.rs` (`8.78`) / `garden/*` (`8.0–10.0`) / `policy*.rs` (`8.4–9.01`).
    - Marked [`ADR-0013`](docs/adr/ADR-0013-rust-gardener-agentic-layer.md) `Implemented (Wave 43)` (verified on `/root/vault` including live `gpt-4.1-mini` enrichment of 60 notes in commit `2ede171`), added [`ADR-0014`](docs/adr/ADR-0014-deep-research-and-aktualization-cascades.md) (`Waves 44–45` actualization & deep-research cascades), and recorded Rule #50 in [`CODING_STANDARDS.md`](CODING_STANDARDS.md).
- **Wave 44 — InfraNodus `(M, C, E)` Full Parity, `ReTree` Actualization Cascades, Cognitive MCP Extensions & Task-Series Glue (`ADR-0014` Part 1):**
  - **Domain Core (`tb-cognition`, `tb-gardener`, `tb-search`, 0 I/O, Miri-clean):**
    - Added [`discourse.rs`](crates/domain/tb-cognition/src/discourse.rs): WWW '19 top-4 BC Shannon entropy (`compute_top4_bc_entropy`), `(M, C, E)` four-state classifier (`Biased` / `Focused` / `Diversified` / `Dispersed`), `InsightTriad` (`gapDepth`), `LatentTopic`, cluster-level conductance gap detection (`detect_cluster_gaps`), and `^block-id`/`#heading` passage anchors (`extract_passage_anchors`).
    - Added [`reasoning.rs`](crates/domain/tb-cognition/src/reasoning.rs): ephemeral `<= 96`-term 4-token co-occurrence `optimize_reasoning` + `compare_with` cross-layer diff with zero mutation to `TypedLinkGraph`.
    - Added [`actualization.rs`](crates/domain/tb-cognition/src/actualization.rs): unified `build_actualization_queue` (`2brain.actualization/v1`) combining `source_hashes`/`source_sha256` drift, Git `from_ref` change-driven decay, contradictions, feedback-reinforced exponential half-life decay (`is_durable_kind` protection), `0..=4`-hop `ReTree` inbound dependency cascade invalidation, and `R12` negative-memory suppression/reopening; unified `tb-gardener::cognitive` onto shared `tb-cognition` classification & decay helpers and accumulated `FeedbackLedger::selection_counts` across distinct queries.
  - **Application, Persistence & MCP Exposure (`tb-app`, `tb-journal`, `tb-mcp`):**
    - Added dirfd-confined `O_NOFOLLOW` `FileFeedbackStore` (`feedback_store.rs`, `.2brain/engine/feedback-events.jsonl`, `fs4` lock verified by `(st_dev, st_ino)`), `App::actualization_queue`, `extract_source_hash_drifts` (strict `>= 8`-char hex prefix matching), and `build_hygiene_procedure_plan` (`actualize.rs`).
    - Exposed `tb_actualization_queue` as the 16th cognitive MCP tool (`38` RO / `54` core + `16` cognitive + `1` ingest + `5` workflows) plus additive `include_cluster_gaps` on `tb_detect_gaps` and `optimize_reasoning` on `tb_audit_bias` (100% LLM-free on daemon/MCP).
  - **CLI & Gardener Task-Series Glue (`two-brain`, `CODING_STANDARDS.md` Rule #52):**
    - Added default-build `2brain actualize` (`2brain.actualization/v1`, IPC-first + `--in-process`), `2brain task resume` alias, and `--features gardener` extensions: `2brain garden hygiene` (`--as-of`, `--from-ref`, `--emit-procedure`, `--emit-findings`, `--apply` gated by `evaluate_overlay` + `run_procedure_scoped` + `RunReceipt`, with `R12` suppression across both actualization and unlinked mentions) and `2brain garden intake` (`--prioritize`, `--emit-findings`, `--emit-episodes`, and durable `D10` `RunReceipt` persistence on `--apply`).
- **Wave 43.5 — Multi-Judge Multimodal Wiring (`SystemOne` / `GeminiDecisions`), 3 FSM Execution Modes, Calibration Benchmark & P0 Fixes:**
  - **Domain & Adapter Extensions (`tb-gardener`, `tb-app::llm_port`, `tb-llm`):**
    - Added explicit `ExecutionMode::{PureFsm, FsmJudge, FsmJudgeLlm}`, `StageRole::{Generate, Gate}` (optional `prompt_template` on `Gate`), `DecisionQuestionKind::{Score, Predicate, Choice}`, `min_confidence` 2nd-axis floor, `RunManifest` audit provenance, `DlpPolicy::admit_media` (`allow_multimodal_cloud_egress: false` default, `15 MiB` default / `50 MiB` hard cap), and `$0` `check_note_substance` pre-filter.
    - Added pure-Rust RFC 4648 base64 (`base64.rs`), shared `decision_wire.rs`, `SystemOneClient` (`POST /v1/systemone` supporting SubQ Snap `1.3`, Liquid `d1`, OpenRouter, and loopback engines with `{"mediaType", "base64"}` images), `GeminiDecisionsClient` (`POST /v1beta/decisions` supporting multimodal text/image/document/audio/video + `modality_usage`), and HTTP `529` jittered retry in `HttpClient`.
  - **Gardener CLI (`crates/bin/two-brain`, `--features gardener`):**
    - Added `2brain garden review` (`2brain.garden-review/v1`), `2brain garden bench-judges` (`2brain.garden-bench-judges/v1` with `JoinSet`-bounded concurrency, Cohen's κ, Brier, overall/`0.55..0.85` ECE, Agreement Gate, and `--media-smoke`), `2brain garden intake|resume --mode <pure-fsm|fsm-judge|fsm-judge-llm>`, cross-family gray-zone `Agreement Gate` (`judge_secondary`), `$0` Stage C `audit_response_bias`, dynamic Anthropic Stage C judge rubrics, non-destructive `checkpoint.jsonl`/`hold.jsonl` merge, `R12` 16-hex negative-memory suppression matching, and Rule #51 in `CODING_STANDARDS.md`.

## [v0.8.2] - 2026-12-03

### Highlights
- **Wave 42 — Pure Behavior-Preserving Modularization of Remaining Monolithic Files (`tb-fs-git`, `two-brain`, `tb-search`, docs):**
  - **Slice 42A — `tb-fs-git/src/lib.rs` Modularization (`6,883` LOC → `860` LOC):**
    - Split `crates/adapters/tb-fs-git/src/lib.rs` into focused sibling modules: `lib.rs` (public types, `FsWorkspaceStore`, `WorkspaceStore` impls, re-exports), `confinement.rs` (zero-TOCTOU dirfd/`O_NOFOLLOW` confinement, `confined_read_bytes*`, atomic temp writes, `write.lock`, symlink checks), `git_ops.rs` (`git_readonly_cmd*` preserving exact `fchdir` `pre_exec` `// SAFETY:` blocks with zero new `unsafe`, `read_exact_at_git_ref`, `load_snapshot_at_git_ref`, bounded `cat-file --batch`, `commit_ingest_batch` + rollback, rename & co-change loaders), `scanner.rs` (manifest parsing, `load_snapshot*`, `refresh_snapshot_incremental`, `collect_note_edges`, `check_workspace*`, `.2brain/ignore`, YAML section splicing), and `fs_tests.rs` (`#[cfg(test)] #[path = "fs_tests.rs"] mod tests;` preserving existing `--exact tests::...` selectors).
  - **Slice 42B — `two-brain/src/main.rs` Modularization (`6,358` LOC → `1,152` LOC):**
    - Split `crates/bin/two-brain/src/main.rs` into focused sibling modules: `main.rs` (clap `Cli`/`Command` structs & top-level dispatch), `cmd_daemon.rs` (`daemon start/status`, `build_daemon_runtime()`, `"2brain-watcher"` thread, `mcp` launch, hybrid model config/loading, single-FD `O_NOFOLLOW` bounded readers), `cmd_analytics.rs` (IPC-first + `--in-process` analytics `wakeup`, `analyze`, `audit-claims`, `fragility`, `health`, `surprising`, `mentions`, `duplicates`, `blast-radius`, plus direct workspace commands `check` and `diff`), `cmd_workflows.rs` (`outcomes`, `task`, `procedure`, `experiment` handlers), and `main_tests.rs` (`#[cfg(test)] #[path = "main_tests.rs"] mod tests;`).
  - **Slice 42C — `tb-search/src/lib.rs` Modularization (`4,039` LOC → `967` LOC, 0 I/O, 0 `unsafe`, Miri-clean):**
    - Split `crates/domain/tb-search/src/lib.rs` into focused sibling modules: `lib.rs` (public types, `SearchIndex`, `SearchConfig`, `SearchWeights`, `FreshnessPolicy`, re-exports), `posting.rs` (`PostingBlock<N>`, delta-varint codecs, `PositionCursor`, CoW `Arc<PostingBlock<N>>`), `scoring.rs` (5-field BM25F scoring, sparse normalization, body proximity, freshness decay, `grep_text`, slice-safe excerpt windows), and `search_tests.rs` (`#[cfg(test)] #[path = "search_tests.rs"] mod tests;`).
  - **Slice 42D — `v0.8.2` Release Prep & Docs Sync:**
    - Bumped workspace version `0.8.1` → `0.8.2` in `Cargo.toml` + `Cargo.lock`, synced module layouts in `ARCHITECTURE.md` and `tools/capabilities.json`, updated `README.md`, and recorded Rule #49 in `CODING_STANDARDS.md`.

## [v0.8.1] - 2026-12-03

### Highlights
- **Wave 41 — Onboarding CLI (`2brain init`), Tier P Open-Source Community Health, `ARCHITECTURE.md`, and CI Hardening (`two-brain`, `tools/`, `.github/`, docs):**
  - **Slice 41A — `2brain init <workspace>` Onboarding CLI & `tools/extract_transcript_corrections.py` Positional Fallback:**
    - Added modular `crates/bin/two-brain/src/init.rs` implementing `2brain init <workspace> [--name <slug>] [--no-git] [--force] [--json]` (`2brain.init/v1`) with strict slug validation (`[a-z0-9][a-z0-9_-]*`, max 64 chars, fail-closed exit `2` on invalid slug or empty path), zero-TOCTOU `O_NOFOLLOW` directory-descriptor confinement (`rustix::fs::{open, openat, mkdirat, statat, renameat, renameat_with}` stripping trailing slashes and refusing symlinks everywhere even under `--force`), fail-closed exit `2` when `workspace.yaml` or `.2brain/` already exists without `--force`, preservation of `.git/` and `.2brain/engine/` under `--force`, optional `fchdir`-pinned `git init -q` (no commit / no global git identity required), and an immediately-valid 7-file starter vault (`workspace.yaml`, `.2brain/ignore`, `type/note.type.yaml`, `type/decision.type.yaml`, `index.md`, `notes/welcome.md`, `notes/architecture-decision-example.md`) that passes `2brain doctor <dir> --strict --json` with **13/13 PASS, 0 WARN, 0 ERR** and `Grade A (100.0/100)` out of the box.
    - Registered `init` in `crates/bin/two-brain/src/schema_cmd.rs` (`2brain schema init`, 37 JSON CLI commands in strict clap bijection) while keeping `init` strictly off MCP `TOOL_CATALOG` (`38` RO / `54` core / `15` cognitive / `1` ingest / `5` workflow invariant preserved).
    - Added optional positional `transcript_path` fallback alongside `--transcript` in `tools/extract_transcript_corrections.py` (failing closed exit `2` when both are specified simultaneously) with expanded `--selftest` coverage.
  - **Slice 41B — Tier P Open-Source Community Health, `ARCHITECTURE.md` & CI Hardening:**
    - Added `CONTRIBUTING.md` (local gates, 13-crate hexagonal rules, MIT `deny.toml`, Conventional Commits, AI accountability & `Assisted-by:` trailer policy), `SECURITY.md` (supported `0.8.x` versions, GitHub Private Vulnerability Reporting, core security invariants, `gh attestation verify`), `CODE_OF_CONDUCT.md` (Contributor Covenant v2.1 with explicit reporting channel), and matklad-style `ARCHITECTURE.md` (bird's-eye overview, 13-crate codemap, explicit negative invariants, concurrency & storage boundaries).
    - Added `.github/ISSUE_TEMPLATE/{bug_report.yml,feature_request.yml,config.yml}`, `.github/PULL_REQUEST_TEMPLATE.md`, `.github/release.yml`, and `.github/dependabot.yml` (weekly `cargo` + `github-actions`).
    - Fixed stale `21 cases + SEM-48` label in `.github/workflows/ci.yml` -> `23 cases + SEM-48`, extended `tools/check_capabilities.py` (`validate_doc_semantic_parity`) to verify `.github/workflows/ci.yml` against `tools/semantic/capture.py`, added `build_u13_lesson_bundle.py --selftest` and `extract_transcript_corrections.py --selftest` steps to `ci.yml`, and verified 0 findings across `actionlint` and `zizmor`.
  - **Slice 41C — `README.md`, `AGENTS.md`, `REVIEW.md` & `v0.8.1` Release Prep:**
    - Upgraded `README.md` with 4 live Shields.io badges (CI, Release, MIT, Rust 1.99+), placeholder-free `2brain init ./my-vault && 2brain doctor ./my-vault --strict` Quick Start with expected output, compact Mermaid hexagonal architecture diagram, and links to `ARCHITECTURE.md`, `CONTRIBUTING.md`, `SECURITY.md`, `CHANGELOG.md`, and `gh attestation verify`.
    - Updated `AGENTS.md` (code-over-stale-docs rule + `ARCHITECTURE.md` link, `< 50` lines), `REVIEW.md` (`Blocking` vs `Non-Blocking` severity rubric, protected base-branch policy, lockfile/generated-artifact exclusions), `tools/capabilities.json` (`U1`, `U12`), and recorded Rule #48 in `CODING_STANDARDS.md`.

## [v0.8.0] - 2026-12-02

### Highlights
- **Wave 40 — Semantic Claim CSR Edges (`Supersedes`/`ConflictsWith`), Counterfactual Hub-Impact (`F18`), Historical Git-Blob Hydration (`Issue #7 U3/R2`), Live Hub-Overload Reflex, and `tb-mcp` Modularization (`tb-syntax`, `tb-cognition`, `tb-fs-git`, `tb-app`, `tb-mcp`, `two-brain`):**
  - **Slice 40A — Typed Semantic Claim Edges & Counterfactual Hub-Impact (`F18`):**
    - Added `EdgeKind::Supersedes` and `EdgeKind::ConflictsWith` (`is_structural() == true`, serde `"supersedes"` / `"conflicts_with"`) in `tb-syntax`, mapping top-level frontmatter `supersedes` / `conflicts_with` `[[...]]` links directly to those kinds (keeping nested maps as `EdgeKind::Field`, eliminating duplicate `(Field + Supersedes/ConflictsWith)` edges).
    - Updated `tb-cognition` exhaustive matches (`experiment::edge_provenance_weight = 1.0`, `surprising::edge_kind_strength = 1.0`, distinct Merkle PPR `cache::edge_kind_tag` bytes `4`/`5`), added ONE shared `collect_note_edges` helper across all 4 `tb-fs-git` graph builders (`load_snapshot_inner`, `refresh_snapshot_incremental`, `load_snapshot_at_git_ref`, `check_workspace_inner`) emitting deduplicated `supersedes`/`conflicts_with` edges under Rules #4/#18/#28, and upgraded PPR `graph_bridge` companion poles in `tb_context` to `role = "exception_or_pole"` at `fidelity_tier = "L0"` full body (preserving ETag & budget parity).
    - Extended `HubFragilityEntry` additively (`#[serde(default)]`) with `components_created` (`fragments - 1`) and `inter_community_bridges_severed` computed over the truncated top-`limit` hubs using ONE compacted single-seed Leiden pass (Rule #18/#31, pure-domain, Miri-clean, surfaced in `2brain fragility` stdout and JSON).
  - **Slice 40B — Read-Only Historical Git-Blob Hydration (`Issue #7 U3/R2` `retention.retained = true`):**
    - Added default `WorkspaceStore::read_exact_at_git_ref` and `ContentQuery.at_commit: Option<String>` in `tb-app`; implemented `FsWorkspaceStore::read_exact_at_git_ref` with `MAX_NOTE_BYTES = 8 MiB`, `root_for_dirfd` + `fchdir(git_dir_fd)` (`GIT_DIR=.`, zero `-C <path>` TOCTOU across standalone repos, shared-`.git` monorepo subdirs, and detached worktrees), local-only `git_readonly_cmd` (`GIT_NO_LAZY_FETCH=1`, `GIT_ALLOW_PROTOCOL=""`, `GIT_TERMINAL_PROMPT=0`, `-c gc.auto=0`, `-c maintenance.auto=false`), `validate_git_ref`, `rev-parse --verify --end-of-options <ref>^{commit}`, `--literal-pathspecs ls-tree -z` (no `-r`, no `--full-tree`), Rule #10 member-scoped `.2brain/ignore` at `commit_sha`, `mode 120000 -> SymlinkEscape`, bounded pre-allocation `cat-file --batch` with clean child reaping, and strict UTF-8 (`SEM-04`).
    - Wired strict non-empty `at_commit` parsing in `AppDispatcher::call_read("content")` and `App::content` (emitting `retention: { retained: true, source: "git_object", git_commit }` on both CAS `match` and `stale`, keeping live reads bit-identical `retention: { retained: false }`), added optional `at_commit: string` to `tb_content` schema, and enforced complete write-arming/cache isolation in `tb-mcp` (historical reads NEVER emit `read_receipt`, NEVER arm `ReadLedger`, NEVER touch `ResponseRing`/`SavingsLedger` even with `dedup: true`, and enforce Rule #18 `--policy` repo allowlists BEFORE touching Git).
  - **Slice 40C — Live Hub-Overload Reflex (100% Parity with `2brain doctor`):**
    - Exported SSOT constants `OVERLOADED_HUB_DEGREE = 6`, `OVERLOADED_HUB_DETACHED = 2`, and pure-domain Miri-clean `check_hub_overloaded_scoped` in `tb-cognition`, and wired `collect_post_write_diagnostics` (`tb-app`) to emit `code: "hub-overloaded"` (`Severity::Warning`) for both the mutated note and deduplicated same-repo resolved targets strictly when `degree >= 6 && detached_nodes >= 2` (exact parity with `2brain doctor`'s `overloaded-hub` check; well-connected non-fragile MOCs stay silent; O(1) fast-skip when `degree < 6`; Rule #18 `scope_repo` isolation and `Severity::Error`-first sorting + caps intact).
  - **Slice 40D — `tb-mcp/src/lib.rs` Modularization (`6,060` LOC → `1,232` LOC):**
    - Split `crates/adapters/tb-mcp/src/lib.rs` cleanly into sibling modules `policy.rs`, `subscriptions.rs`, `handlers_read.rs`, `handlers_write.rs`, `handlers_workflow.rs`, and `mcp_tests.rs` with 100% preserved public re-exports and exact `38` RO / `54` core / `15` cognitive / `5` workflow MCP catalog parity.
    - Recorded Wave 40 structural invariants as Rule #47 in `CODING_STANDARDS.md` and updated `tools/capabilities.json` (`U3`, `U5`, `U7`).

## [v0.7.3] - 2026-12-02

### Highlights
- **Wave 39 — Durable `RunReceipt` (`D10`) Persistence & Inspection (`Issue #7 U11 / R15 / G4`) and `tb-app` Modularization (`tb-app`, `tb-journal`, `tb-mcp`, `two-brain`):**
  - **Slice 39A — Crash-Safe Dirfd-Confined `RunReceipt` Persistence & `2brain procedure history`:**
    - Extended `RunReceipt` (`2brain.run-receipt/v1`) additively with `recorded_unix_ms: Option<u64>` (`skip_serializing_if = "Option::is_none"`) and `persisted: bool`, plus `RunReceipt::compute_content_sha256`, `RunReceipt::validate_persisted`, `RunReceiptHistory` (`2brain.run-receipt-history/v1`), `MAX_STORED_RUN_RECEIPTS = 1000`, and hexagonal `RunReceiptStorePort` wired via `App::with_run_receipt_store` and `App::procedure_history`.
    - Enforced full persistence lifecycle in `App::run_procedure_scoped`: `dry_run: true` never touches `run_receipt_store` or `.2brain/engine/runs/`; non-`dry_run` runs read-only `check_ready()` before step 0, persists ALL outcomes (`committed`, `failed`, `unknown`), and escalates post-mutation persistence errors to `AppError::OutcomeUnknown` naming `receipt_sha256` (Rules #7/#18/#19).
    - Implemented zero-`unsafe` `tb_journal::RunReceiptStore` under `<ws>/.2brain/engine/runs/<unix_ms>-<sha16>.json` with component-by-component `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK` confinement, post-lock `(st_dev, st_ino)` verified `runs.lock`, strictly monotonic `unix_ms`, `rustix::fs::Dir::read_from` enumeration, atomic `openat(O_CREAT|O_EXCL|O_NOFOLLOW)` + `sync_all` + `renameat` + `fsync(dir_fd)`, bounded pruning at `1000` receipts, and fail-closed reads on symlinks, corrupt/oversized (`> 2 MiB`) JSON, tampered digests, or unexpected/renamed `.json` files (empty `Ok` strictly on `ENOENT`).
    - Attached `RunReceiptStore::for_workspace` in `daemon start`, `mcp --in-process`, and `procedure run`; added CLI `2brain procedure history <ws> [--limit 20] [--in-process] [--json]` (fail-closed exit `2` on `0` or `> 1000`, IPC-first via `"procedure_history"` with zero-snapshot-load `--in-process` fallback, full `2brain.cli-schema/v1` clap bijection) while keeping `"procedure_history"` strictly off `tb-mcp::catalog::TOOL_CATALOG` (preserving exact `38` RO / `54` core / `15` cognitive / `5` workflow MCP counts and Rule #18 isolation) and `2brain doctor` at 13 checks unchanged.
  - **Slice 39B — `tb-app/src/lib.rs` Modularization (`6,943` LOC → `829` LOC):**
    - Split `crates/app/tb-app/src/lib.rs` cleanly into sibling modules `read_core.rs`, `analytics.rs`, `write_core.rs`, `dispatch.rs`, and `lib_tests.rs` (`#[cfg(test)] #[path = "lib_tests.rs"] mod wave12_tests;`) with 100% preserved public re-exports and zero breaking changes to downstream crates.
    - Recorded Wave 39 structural invariants as Rule #46 in `CODING_STANDARDS.md`.

## [v0.7.2] - 2026-12-02

### Highlights
- **Wave 38 — Physical Optimization: Structural Sharing (`Arc<IndexedFile>` + CoW `SearchIndex`), Bounded Daemon Arenas & Transparent Read-Only CLI-over-IPC (`tb-syntax`, `tb-search`, `tb-app`, `tb-fs-git`, `tb-ipc`, `two-brain`):**
  - **Slice 38A — Structural Sharing, CoW Incremental Refresh & Bounded Daemon Runtime (0 `unsafe`, Miri-clean, 0 wire breaks):**
    - Tightened `IndexedFile.raw_text` to `Box<str>` (eliminating `Vec` slack via `.into_boxed_str()`), shrunk `ParsedDocument::{wikilinks, anchors}` at the end of `tb_syntax::parse_document`, and wrapped `VaultSnapshot::{members, registry, graph, search, diagnostics}` plus `VaultSnapshot.files` values (`Arc<IndexedFile>`) in `Arc` so incremental refreshes share untouched notes and registries in O(1).
    - Interned `Bm25Index` vocabulary terms once as `Arc<str>` shared identically across `term_ids` and `stem_to_terms`, and switched `postings` to `Vec<Arc<PostingBlock<N>>>` (CoW via `Arc::make_mut` on upsert/remove) and `doc_terms` to `Vec<Arc<[u32]>>` so 1-file edits share ~99.7% of posting blocks with the prior snapshot (Miri-clean).
    - Added default `WorkspaceStore::{reload_snapshot_incremental, workspace_root}` (`FsWorkspaceStore` delegating single-/two-file mutations to `refresh_snapshot_incremental`), serialized all snapshot reloads/swaps behind `App::refresh_lock` (`refresh_snapshot_serialized`, `refresh_after_mutation_for`, `reload_full_serialized`) eliminating concurrent lost-update / `Generation` races, and added a content-unchanged short-circuit in `refresh_snapshot_incremental` using dirfd-derived symlink status (`confined_read_bytes_with_symlink`, zero extra pathname `lstat`) returning an O(1) bumped-generation clone when every targeted `.md` file matches `prev` SHA-256 and symlink status.
    - Replaced `EventNotifyingDispatcher.last_published`'s pinned `Arc<VaultSnapshot>` with a lightweight `(Generation, BTreeMap<Locator, RevisionDigest>)` cursor (plus `Arc::ptr_eq` fast-path in `diff_changed_locators`), bounded `2brain daemon start` Tokio threads via `build_daemon_runtime()` (`worker_threads(2)`, `max_blocking_threads(32)`, `thread_keep_alive(10s)`), and isolated `spawn_watcher` reloads onto a dedicated OS thread (`"2brain-watcher"`) so long-polling `tb_watch` clients can never starve watcher reloads.
  - **Slice 38B — Transparent Read-Only CLI-over-IPC (9 Commands, Fail-Closed 3-Way Handshake & Bit-for-Bit JSON Schema Parity):**
    - Added `CLI_IPC_PROTOCOL_VERSION = 1`, `IpcClient::with_timeout`, and lossless `SnapshotStale`/`NotFound` error decoding in `tb-ipc`, plus 4 new read verbs in `AppDispatcher::call_read` (`daemon_info`, `unlinked_mentions` with fail-closed empty/unknown `repo` check, atomic single-snapshot `cli_analyze` with Rule #31 `topology_cache` reuse, and `find_duplicates`).
    - Added `crates/bin/two-brain/src/ipc_cli.rs` (`try_verified_ipc_client`, `call_read_over_ipc`) with per-subcommand `--in-process` flags (zero Clap collision with `mcp --in-process <PATH>`) and `TWOBRAIN_IN_PROCESS=1` bypass across all 9 read-only CLI commands (`wakeup`, `mentions`, `analyze`, `health`, `fragility`, `surprising`, `audit-claims`, `blast-radius`, `duplicates`) while keeping `check`/`doctor`/`diff` strictly `--in-process`.
    - Enforced symlink-safe `run_dir` confinement (`openat(O_DIRECTORY | O_NOFOLLOW)` + `fstat` verifying `st_uid == geteuid()` and non-world-writable) and dirfd-relative socket `statat(..., SYMLINK_NOFOLLOW)` (`FileType::Socket` + `st_uid == geteuid()`) before `connect()`, `250 ms` `"daemon_info"` 3-way match (`version`, `ipc_protocol`, canonical `workspace_root`), fail-closed exit `2` on empty/whitespace `--repo`/`--scope-repo`, 1 retry on `SnapshotStale`, exit-2 propagation on `InvalidArguments`/`NotFound`, silent fallback on transport/version/workspace/confinement mismatch, and bit-for-bit `2brain.cli-schema/v1` JSON parity (Rule #38).
    - Recorded Wave 38 structural invariants as Rule #45 in `CODING_STANDARDS.md`.

## [v0.7.1] - 2026-12-02

### Highlights
- **Wave 37 — Issue #7 Contract Precision (`R8`/`R9`/`R12`/`R14`), Generation-Fenced `MinHashDedupIndex` Cache & `2brain duplicates`, Eval CLI `--k`/`--top-k` Symmetry, and U13 Bundle Builder Fixes (`tb-cognition`, `tb-app`, `tb-fs-git`, `tb-ipc`, `tb-mcp`, `two-brain`, `tools/`):**
  - **Slice 37A — Issue #7 Contract Precision (`tb-cognition`, `tb-app`, `tb-ipc`, `tb-mcp`):**
    - **`tb_context` `as_of` (`R14`):** Added `ContextOptions.as_of` validated fail-closed via `tb_cognition::parse_iso_date_prefix` BEFORE snapshot/disk access (Rule #34), wired canonical 10-byte `as_of` into search freshness decay (`tb_search::parse_iso_date_exact`), excluded retrospective `NotYetKnown` claims (`observed_at > as_of`) from candidate selection (lexical/PPR bridges/feedback), `related_neighbors`, note rationale hints, Pass 1 companion hydration, and `supersession_summaries` while preserving full `relevant_claims` for `run_contradictions` `temporal_summary`, hashed canonical 10-byte `as_of` into `compute_context_etag`, and exposed `"as_of"` + `"temporal_summary"` on `context` across `AppDispatcher`, `tb-mcp` (`schemas.rs`), and `tb-ipc`.
    - **`tb_context` `cost.elapsed_ms` (`R9`):** Measured wall-clock latency from `App::context_with_options` entry AFTER ETag computation and the Rule #18 `Generation` release fence, emitting `"cost": { "elapsed_ms": ... }` on both full (`not_modified: false`) and delta (`not_modified: true`) envelopes without ever entering `compute_context_etag`.
    - **`AE8` Partial `why` Degradation for Corrupt `review-decisions.jsonl`:** Updated `project_rationale_hints` to return `Result<(Vec<Value>, Vec<String>, Assessment<usize>), AppError>` with typed `why.rationale_decisions` (`Available` / `Incomplete` / `AssessedEmpty` / `Unassessed` / `Unavailable`), surfacing corrupt/unreadable JSONL explicitly and hashing the error digest into ETag so corruption and repair always bust cache while preserving healthy fragments/note hints and keeping `parse_review_decisions_strict` 100% fail-closed everywhere else (Rule #13; Rule #29 amended).
    - **`R12` `ReviewDecision` (`keep_separate` + `wording_revision`):** Added `"keep_separate"` and optional `wording_revision: Option<u32>` (`#[serde(default, skip_serializing_if = "Option::is_none")]`, backward-compatible with legacy JSONL), shared `tb_cognition::is_suppressive_decision` across both `detect_structural_gaps_with_evidence` (covering `tb_orient`) and `detect_unlinked_mentions_with_caps`, enforced strict `u32` parsing in `AppDispatcher::call_read("record_decision")`, and advertised `"keep_separate"` + `"wording_revision"` across `tb-mcp` `schemas.rs`, `catalog.rs`, and SEP-2663 `build_review_decision_elicitation`.
  - **Slice 37B — Cached `MinHashDedupIndex` & Vault Near-Duplicate Audit (`tb-cognition`, `tb-app`, `two-brain`):**
    - Added pure-domain Miri-clean `MinHashDedupIndex::find_all_pairs` / `find_all_pairs_with_total`, `DuplicatePair`, and `DuplicateAuditReport` (`2brain.near-duplicates/v1`) in `tb-cognition/src/dedup.rs` (zero $O(N^2)$ scan via length-stratified LSH probes, canonical `a < b`, deterministic `jaccard DESC, a ASC, b ASC`).
    - Added `Generation`-fenced, repo-scoped `App::dedup_cache` (Rule #18 repo-filtered before `MinHashDedupIndex::build`, Rule #31 monotonic lock-inside fence, cleared immediately in `swap_snapshot_arc`), reused across `ingest_payload` (dry-run & commit) and `App::find_duplicates`.
    - Added CLI `2brain duplicates <workspace> [--repo <slug>] [--min-jaccard 0.65] [--limit 50] [--json]` with fail-closed exit `2` on invalid bounds or unknown `--repo` and full `2brain.cli-schema/v1` clap bijection while preserving bit-identical MCP tool catalog counts (`38` RO / `54` core / `15` cognitive / `5` workflow).
  - **Slice 37C — Eval CLI `--k` / `--top-k` Symmetry (`two-brain`):**
    - Added symmetric clap-visible `--k` / `--top-k` aliases across `experiment replay-ranker`, `experiment hybrid-eval`, `experiment context-eval`, and `enrich evaluate` (reflected live in `2brain schema`), plus fail-closed exit `2` on zero cutoff across all 4 commands in both default and `--features hybrid-rerank` builds.
  - **Slice 37D — U13 Lesson Bundle Builder Fixes (`tools/build_u13_lesson_bundle.py`):**
    - Fixed AGY transcript ID derivation (`.../<conv-id>/.system_generated/logs/transcript.jsonl` now walks past `logs` and `.system_generated` to derive `<conv-id>` without `"logs"` collisions), accepted vault `type: error` alongside `correction.open::tb-govern` and `error-fix` without `--allow-any-note`, added per-transcript `<arm>=<path>` syntax on `--transcript` (100% backward compatible with plain `<path>` + `--transcript-arm`), and extended `--selftest` coverage for all three fixes.
    - Amended Rule #29 and added Rule #44 in `CODING_STANDARDS.md`.

## [v0.7.0] - 2026-12-01

### Highlights
- **Wave 36 — Self-Verifying Mutations, Precision Recovery Hints, Offline Unlinked-Mention Detector (`ADR-0011` Spike 2 Graduated), and Governor CLI/Tooling Hygiene (`tb-cognition`, `tb-app`, `tb-ipc`, `tb-mcp`, `two-brain`, `tools/`):**
  - **Self-Verifying Bounded Mutation Diagnostics (`tb-app`, `tb-mcp`, `tb-ipc`):**
    - Upgraded `App::refresh_after_mutation` to return `Option<Arc<VaultSnapshot>>` (`KTD9` honesty: emit `post_write_diagnostics`, `post_write_diagnostics_total`, and `post_write_diagnostics_truncated` sibling keys on `tb_create_file`, `tb_write_file`, and `tb_edit_file` ONLY when reload succeeds; omit all three when reload returns `None`).
    - Added zero-extra-disk-scan `collect_post_write_diagnostics` combining schema/frontmatter/UTF-8 diagnostics with in-memory wikilink resolution (`unresolved-link`, `ambiguous-link`), enforcing Rule #18 `scope_repo` isolation (skipping out-of-scope `::repo` link probes under `--policy` across single-file writes and `tb_batch`), sorting `Severity::Error` ahead of warnings/drift (Rule #36), capping at `MAX_POST_WRITE_DIAGNOSTICS = 20` and `<= 256`-char UTF-8 messages (safely below ADR-0009's 64 KiB journal frame cap), and recording inside `execute_with_outcomes` before `finish_committed` so ADR-0009 replays stay bit-for-bit identical.
    - Deleted the dead `store_loc`/`content_owned` allocation in `App::create_file`.
  - **Precision Recovery Hints (`tb-mcp/src/schemas.rs`):**
    - Added exact match classification for `"invalid_arguments: target text not found in current file"` (and `operation[<n>]: ...` wrapped `tb_batch` variants) -> `reason_code = "target_not_found"` with a targeted `tb_content` + verbatim `old_str` hint, without allowing echoed user values to hijack `invalid_arguments` (Rule #42).
    - Preserved 100% fail-closed `SEM-02` enforcement on tampered/stale `read_receipt` (`reason_code = "prior_read"` even after an armed `ReadLedger`), while splitting `recovery_hint` and updating `read_receipt` schema descriptions across all 8 guarded mutation tools to explain stateful stdio omission vs verbatim stateless MCP 2.0 receipts.
  - **Offline Hypothesis-Only Unlinked-Mention Detector (`ADR-0011` Trial Spike 2 Graduated in `v0.7.0`, `tb-cognition`, `tb-app`, `tb-mcp`, `two-brain`):**
    - Added pure-domain `crates/domain/tb-cognition/src/mentions.rs` (`0` I/O, `0` new deps, Miri-clean): deterministic `TokenTrie` (`BTreeMap` children, `MAX_TRIE_NODES = 65_536`, `MAX_MATCHES_PER_NOTE = 32`, `MAX_PHRASES_PER_TARGET = 16`, `2..=6` tokens, `>= 2` non-stopword tokens) over `tb_syntax::extract_prose_spans` + `tb_syntax::tokenize`, enforcing Rule #18 `RepoMask`-before-longest-match, `C4` anti-hub-collapse (`max_df = 10`, `min_graph_distance = 3` excluding `d=1` & `d=2`), default segment exclusions (`templates/`, `ops/sessions/`), `GapFinding { cause_kind: "structural_opportunity", cause_label: "unlinked_mention", validity: "hypothesis" }`, and unified `R12` negative-memory suppression & endpoint-edit reopening via shared `question_id` and `gap_evidence_fingerprint`.
    - Wired standalone CLI `2brain mentions <ws> [--repo ...] [--max-df 10] [--min-distance 3] [--exclude-prefix ...] [--include-defaults] [--limit 20] [--json]` (with `2brain.cli-schema/v1` + strict clap bijection) AND opt-in `include_mentions` / `mention_max_df` / `mention_min_distance` on `tb_detect_gaps` (preserving exact `38` RO / `54` core / `15` cognitive MCP catalog counts and bit-identical default output).
  - **Governor CLI & Tooling Hygiene (`two-brain`, `tb-mcp`, `tools/`, `Justfile`):**
    - Made `--suite` and `--tasks` symmetric across all 4 evaluation CLI subcommands (`experiment replay-ranker`, `experiment hybrid-eval`, `experiment context-eval`, `enrich evaluate`) with visible clap aliases, clarified `health_grade.score` in `2brain schema health --fields`, replaced silent `let _ = record_audit_if_needed(...)` on facade denial paths in `tb-mcp`, hardened `tools/extract_transcript_corrections.py` with Rule #40 `O_NOFOLLOW` single-FD reads, `os.walk(..., followlinks=False)`, atomic `O_CREAT|O_EXCL|O_NOFOLLOW` output, and `json.dumps` YAML escaping, aligned `_has_recurring_detector_hit` in `tools/build_u13_lesson_bundle.py`, and gated `python3 tools/extract_transcript_corrections.py --selftest` inside `Justfile` `gate`.
    - Recorded Wave 36 structural invariants as Rule #43 in `CODING_STANDARDS.md`.

## [v0.6.9] - 2026-12-01

### Highlights
- **Wave 35 — Agent-Friendly MCP 2.0 Surface (`ADR-0010`) & Syntax-Masked Token Matching (`ADR-0011` Adopt Slices) (`tb-syntax`, `tb-search`, `tb-app`, `tb-ipc`, `tb-mcp`, `two-brain`):**
  - **Algebraic `ToolsMode` & Pit-of-Success Default `--tools full` (`tb-mcp`, `two-brain`):**
    - Replaced `(full_schemas: bool, facade_mode: bool)` on `LaunchPolicy` with algebraic `pub enum ToolsMode { #[default] Full, Concise, Facade }`, making invalid flag combinations unrepresentable at compile time and promoting `--tools full` to the out-of-the-box CLI default (`2brain mcp --info` updated).
    - Repaired `--tools concise` (`schemas::compact_schema_for`): `tb_describe_tool` and `tb_search_tools` ALWAYS emit their complete `inputSchema`, while all other tools emit compact typed schemas (`type`, `required`, typed `properties` with nested prose `description` strings stripped) — never empty `"properties": {}` for parameterized tools, and omitting `additionalProperties: false` so legacy aliases remain valid.
  - **Self-Healing Single-Round Argument Validation, Visible Recovery Hints & Clean IPC Errors (`tb-mcp`, `tb-ipc`):**
    - Added one schema-driven pre-dispatch validator (`schemas::validate_tool_args`) backed directly by `schemas::full_schema_for` (zero hardcoded per-tool parameter lists; preserving supported legacy aliases and fail-closed launch-grant precedence) across both direct and unwrapped facade calls, returning ONE `policy/arguments:` error listing ALL missing required fields and top-level type mismatches plus a compact `expected: {k: type*, ...}` signature.
    - Updated `tb-mcp::err_text()` to append ` | hint: {recovery_hint}` directly inside `content[0].text` (unless already present) while keeping `structured_content` (`error`, `reason_code`, `recovery_hint`) intact.
    - Fixed `tb-ipc::decode_ipc_error` so `"invalid_arguments: ..."` decodes cleanly to `AppError::InvalidArguments(...)` without bogus `io_error: invalid_arguments:` prefixes.
  - **Single-Source MCP `ToolAnnotations` & Optional `tb_diagnostics.severity` Filter (`tb-mcp`, `tb-app`):**
    - Added explicit `read_only`, `destructive`, and `idempotent` booleans on `ToolSpec` in `tb-mcp/src/catalog.rs` (accurately marking `tb_record_decision` and `tb_record_feedback` as `read_only: false, destructive: false`, destructive overwrites/deletes/renames as `destructive: true`, pure reads & deterministic setters like `tb_set_workspace_member_role` as `idempotent: true`, and `open_world_hint: Some(false)` across all tools), plus dynamic facade router folding (`annotations_for_router`: `read_only = all`, `destructive = any`, `idempotent = all`, `open_world = false`).
    - Added optional `severity` (`error | warning | drift | info`, case-insensitive trim, fail-closed `invalid_arguments` on unknown/empty values, post-filter paging) to `App::diagnostics_filtered` and `tb_diagnostics`.
  - **Longest-Match Synonym Covering & Syntax-Masked Prose Enrichment (`tb-search`, `tb-syntax`, `tb-app`, `ADR-0011`):**
    - Added `covered: Vec<bool>` longest-match span covering to `SynonymTable::expand_query` so matched multi-word phrases suppress single-word sub-triggers and never exhaust `MAX_EXPANDED_SYNONYMS_PER_QUERY = 24` (Miri-clean, `SEM-48` & `SEM-09` intact).
    - Shared one internal Markdown body scanner in `tb-syntax` to expose zero-extra-pass `extract_prose_spans(body: &str) -> Vec<(usize, usize)>` (excluding fenced code blocks, CommonMark inline backtick spans, `[[wikilinks]]`, and trailing `^block-id` anchors with zero `ParsedDocument` RAM overhead) and wired `tb-app::enrich::{heuristic_enrich, detect_note_language}` to score prose spans only.
    - Recorded Wave 35 structural invariants as Rule #42 in `CODING_STANDARDS.md`.

## [v0.6.8] - 2026-12-01

### Highlights
- **Waves 33B + 34A & 13-Crate Debt Fixes — Configurable 5th BM25 Field `title`, Zero-Weight Posting Gate, Single-Pass `run_check`, U13 Operational Tooling (`tools/build_u13_lesson_bundle.py`), and Adapter/CLI Hardening (`tb-search`, `tb-cognition`, `tb-app`, `tb-fs-git`, `tb-ipc`, `tb-skills`, `tb-mcp`, `two-brain`, `tools/`):**
  - **Configurable 5th BM25 Field `title` (Filename Stem) & Zero-Weight Posting Gate (`tb-search`, `tb-fs-git`, `tb-app`, `tb-cognition`, `two-brain`):**
    - Upgraded `SearchIndex` from `Bm25Index<4>` to `Bm25Index<5>` adding opt-in filename stem field `title` (`SearchWeights.title: f64`, `DEFAULT_TITLE_WEIGHT = 0.0` via `#[serde(default = "default_title_weight")]`) populated from `file_stem(&locator.path)` strictly when `weights.title > 0.0` (preserving bit-identical baseline DF/IDF and scores when unconfigured, keeping 0-byte stub notes excluded via the 4-content-field guard, and applying Rule #23 `non_empty_docs[4]` length normalization, EN+RU stemming, declarative synonyms, `SEM-09` exact safety, Rule #18 `DocMask` isolation, and bit-exact incremental upsert/remove/compaction parity).
    - Added defense-in-depth zero-weight posting gates in `Bm25Index::score_term_into` (`score <= 0.0`), `Bm25Index::exact` (per-term `term_score <= 0.0`), and `posting_block_admits_any` so any zero-weighted field (e.g., `keywords: 0.0`) can never fabricate phantom `score == 0.0` hits.
    - Wired `search.weights.title` through `workspace.yaml` (P1) > `.2brain/repo.yaml` (P2) Rule #24 diagnostics, incremental compaction, `update_repo_deps`, `tb-app::enrich::build_simulated_enriched_index_with_options`, `RankerConfigSnapshot::{approx_eq, validate_ranker_config, format_proposed_yaml}`, and `2brain experiment replay-ranker --candidate-weights` (rejecting negative/non-finite weights with exit `2`).
  - **Single-Pass `run_check`, Tightened Schema & U13 Operational Tooling (`tb-app`, `tb-fs-git`, `two-brain`, `tools/`):**
    - Extracted shared `tb_app::ingest::audit_descriptions_iter` and added `tb_fs_git::check_workspace_with_descriptions`, eliminating `run_check`'s redundant second disk scan + BM25 index build and `.ok()` silent error-swallowing into `descriptions: null`; tightened `2brain check --json` schema (`descriptions.summary.*` and `descriptions.findings` now non-optional).
    - Added pure-tooling Python 3 stdlib `tools/build_u13_lesson_bundle.py` (`--selftest` wired into `Justfile` `gate`) bridging vault `correction.open::tb-govern` (with `recurs` & body evidence lines) and `error-fix` notes + `--observations` / `--health-audit` / `--transcript` sources into schema-valid `2brain experiment evaluate-lesson` bundles with optional `--evaluate --bin <2brain>`, single-FD `O_NOFOLLOW` reads, atomic `O_CREAT|O_EXCL` output, and strict exit-2 validation (rejecting symlinks, malformed JSONL, invalid `arm`, and `bool`-as-`int` `tokens_used`).
  - **13-Crate Debt Fixes (`tb-ipc`, `tb-skills`, `tb-mcp`, `two-brain`):**
    - Eliminated `DaemonLock::try_acquire` TOCTOU in `tb-ipc` via atomic `rustix::fs::openat(O_RDWR | O_CREAT | O_NOFOLLOW | O_CLOEXEC, 0o600)` + `fstat` regular-file verification (refusing both live and dangling symlinks).
    - Hardened `tb-skills::yaml_quote` to escape `\n`, `\r`, `\t`, and all ASCII control characters so multiline vault `mcp.skill` descriptions always produce valid parseable `SKILL.md` frontmatter.
    - Made `procedure run`, `mcp --in-process`, and `ingest` fail closed (exit `1`) on corrupt outcome registries (`tb_journal::recover_outcome_registry`), matching `daemon start`.
    - Wired paired `ndcg_at_k` into `2brain experiment context-eval` (populating `baseline_mean_ndcg`, `candidate_mean_ndcg`, `ndcg_delta` under Rule #37 and declaring them in `2brain.cli-schema/v1`).
    - Made `handle_response_ring` fail closed on poisoned `self.ring` locks before live SHA-256 verification and logged explicit warnings in `spawn_watcher` when filesystem watchers fail to initialize.
    - Recorded Wave 33B+34A structural invariants as Rule #41 in `CODING_STANDARDS.md`.

## [v0.6.7] - 2026-11-30

### Highlights
- **Waves 31A + 32A & Debt Fixes — Pure-Domain EN+RU Stemmer, Declarative `search.synonyms`, `SEM-09` Exact-Mode Fix, Governor CLI v3 (`2brain schema --fields` + Nested `key_paths`), and Tooling Hardening (`tb-search`, `tb-cognition`, `tb-fs-git`, `tb-app`, `two-brain`, `scripts/`):**
  - **Pure-Domain Unconditional `SEM-48` Negation, Conservative EN+RU Stemmer & Declarative `SynonymTable` (`tb-search`):**
    - Extracted `tb_search::negation` (`NEGATION_TOKENS` with expanded RU morphological forms, `is_negation_token`, `contains_negation_cue`) unconditionally out of `hybrid.rs` (0 I/O, Miri-clean) and re-exported from both `tb-search` and `tb-search::hybrid`.
    - Added zero-dep pure-domain EN+RU conservative suffix stemmer (`tb_search::stem::{stem_token, stem_key}`, Miri-clean) with `ё -> е` normalization and hard safety guards (`SEM-48` negation tokens never stemmed or produced, digits/mixed-script/`< 4` chars untouched, `>= 3` chars + `>= 1` vowel retained).
    - Added declarative `tb_search::synonyms::SynonymTable` (zero domain hardcoding, Miri-clean, `DEFAULT_SYNONYM_WEIGHT = 0.45`, hard caps `512` groups / `16` terms / `6` phrase tokens / `24` expanded synonyms per query, strict `SEM-48` rejection of any group containing a negation cue, stem-aware bidirectional RU/EN multi-word phrase expansion).
    - Fixed `SEM-09` defect in `Bm25Index::exact` (no longer folds plurals via `word_forms`; exact mode strictly rejects plurals, stems, and synonyms).
    - Added `SearchConfig` (`weights`, `freshness`, `stemming: true`, `synonym_weight`, `synonyms`) and dual-lookup per-slot max-scoring (`exact 1.0 > stem 0.85 > synonym 0.45`, no exact-shadowing, slot-deduped `matched_terms`, all-token conjunction for multi-word synonym phrases, strict bypass on `exact == true`, `QueryClass::Locator`, and `QueryClass::Symbol`, bit-identical incremental upsert/remove/compaction parity, and Rule #18 `DocMask` isolation).
  - **Config Parsing, Compaction/Replay Parity & `--synonyms` G5 Evaluation (`tb-fs-git`, `tb-app`, `tb-cognition`, `two-brain`):**
    - Parsed `search.{stemming, synonym_weight, synonyms}` from `workspace.yaml` (P1) > `.2brain/repo.yaml` (P2) with strict Rule #24 `invalid-repo-config` diagnostics (no silent drops), preserving `SearchConfig` across `load_snapshot_at_git_ref`, `refresh_snapshot_incremental` compaction, `update_repo_deps` splicing, and `tb-app::enrich::build_simulated_enriched_index_with_options` (Rule #23).
    - Extended `RankerConfigSnapshot` and `2brain experiment replay-ranker` with `--candidate-synonyms` (alias `--synonyms`, YAML/JSON via single-FD `O_NOFOLLOW`), `--candidate-synonym-weight`, and `--candidate-stemming` so stemming and declarative synonyms can be paired G5-evaluated before editing manifests (emitted in advisory YAML snippet; never false-flagged as identity replay).
  - **Governor CLI v3 (`2brain schema --fields` + Complete Nested `key_paths` + Runtime Type Assertions) & Debt Fixes (`tb-cognition`, `two-brain`, `scripts/`):**
    - Added `critical_regressions: usize` to `ExperimentEvaluation` (`tb-cognition::experiment`) and rejected empty/whitespace `lesson_id` and extreme bounds in `evaluate_experience_promotion` (`tb-cognition::experience`).
    - Added `--fields` to `2brain schema [cmd]` (conflicts with `--json` exit 2; emits compact `path (kind)` lines), populated complete nested `key_paths` across all 12 core JSON commands, and upgraded `tests/schema_cli.rs` to assert runtime JSON value kinds on every non-optional and present optional `key_path`.
    - Fixed `2brain enrich plan|heuristic|apply` to fail closed (exit 2) on unknown `--repo` and `2brain enrich evaluate` to fail closed (exit 2) on `--top-k 0`.
    - Hardened `scripts/enrich_llm.py` (`--selftest`, `O_NOFOLLOW` + `fstat` on `--system-prompt-file`, segment-boundary `--path-prefix`, `--top-k >= 1`, printing `ndcg_delta` + `critical_regressions`) and `scripts/extract_error_fixes.py` (`fd_owned` guard eliminating FD double-close in `_write_regular_nofollow`, expanded `--selftest`).
    - Recorded Wave 31A+32A structural invariants as Rule #40 in `CODING_STANDARDS.md`.

## [v0.6.6] - 2026-11-30

### Highlights
- **Wave 30 — Clean Bilingual Enrichment, 3 Latent Splicing/Wikilink Fixes, Complete CLI Loader Hardening & Governor Doc Sync (`tb-app`, `two-brain`, `scripts/`):**
  - **Clean Bilingual Offline Enrichment & Path Hygiene (`tb-app/src/enrich.rs`, `two-brain/src/enrich.rs`):**
    - Added segment-boundary path prefix exclusion (`DEFAULT_EXCLUDE_PREFIXES = &["templates/"]`, `normalize_exclude_prefix`, `is_excluded_path`, repeatable `--exclude-prefix`, `--include-templates`) across all 4 `2brain enrich plan|heuristic|apply|evaluate` subcommands, rejecting empty/whitespace/slash-only user prefixes fail-closed with exit 2 before workspace load and reporting `skipped_excluded` in all 4 JSON payloads.
    - Added `EnrichmentOptions`, `*_with_options` functions, `SimulatedEnrichedIndex`, and `--keywords-only` across `plan`, `heuristic`, `apply`, and `evaluate` (plus `--repo` on `evaluate`): fixed `has_enrichment_fields` to ignore empty/whitespace entries (`[""]`) and honor `keywords_only`, ensured `apply` never emits `search_questions: []` and preserves existing `search_questions` untouched, and kept `build_simulated_enriched_index_with_options` in 1:1 parity with `apply`.
    - Upgraded `heuristic_enrich` with per-fragment Cyrillic/Latin script detection (`NoteLanguage::{English, Russian}`, `detect_script_language`, `detect_note_language`), clean `[[target|alias]]` / `[[target]]` / unclosed `[[` wikilink stripping (zero `[[` or `]]` in output), word-boundary truncation, double-`??` prevention, EN/RU boilerplate heading skipping (`References`, `Ссылки`, etc.), and deterministic hex-hash / expanded EN+RU stopword filtering.
    - Hardened `apply_enrichment_to_note` and `strip_yaml_keys`: rejected flow-root (`{...}`) frontmatter fail-closed, spliced new fields BEFORE YAML trailing `...` document-end markers (rejecting non-comment content after `...`), fixed closed single-line flow collections (`keywords: ["a"]`) swallowing trailing blank lines, and added round-trip verification asserting every replaced key is present and every non-replaced frontmatter key (`description`, `type`, `status`, etc.) survived unchanged.
  - **Complete CLI JSON & Cache Loader Hardening (`two-brain/src/main.rs`, `two-brain/src/enrich.rs`):**
    - Added `MAX_CLI_JSON_BYTES` (`16 MiB`), `MAX_ENRICH_CACHE_BYTES` (`64 MiB`), and `read_regular_file_to_string_nofollow_optional` (`openat(O_RDONLY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK)` + `fstat` regular-file check + `BoundedReader`, returning `Ok(None)` strictly on `ENOENT` and failing closed on live or dangling symlinks, directories, FIFOs, and oversized files).
    - Routed ALL remaining user-supplied CLI JSON/cache reads (`task checkpoint`, `procedure run`, `experiment evaluate-lesson|evaluate-arm|context-eval|replay-ranker|hybrid-eval`, `enrich evaluate` suite, and `enrich` `load_cache`) through single-FD nofollow bounded reads (validating JSON inputs before workspace load) and added `O_CLOEXEC` to `write_file_atomic_nofollow`.
  - **Governor Schema, Guide, Tooling & Standards Sync (`schema_cmd.rs`, `guide.rs`, `SKILL.md`, `llms.txt`, `scripts/enrich_llm.py`):**
    - Added `skipped_excluded` to `2brain schema enrich plan|heuristic|apply|evaluate` (`2brain.cli-schema/v1`), updated `2brain guide overview` Step 1 (`SKILL.md`) to recommend `2brain schema <cmd>` before scripting, updated `2brain guide enrich`, `docs/llms.txt`, `README.md`, `tools/capabilities.json`, and `scripts/enrich_llm.py` flag forwarding (`--exclude-prefix`, `--include-templates`, `--keywords-only`).
    - Recorded Wave 30 structural invariants as Rule #39 in `CODING_STANDARDS.md`.

## [v0.6.5] - 2026-11-30

### Highlights
- **Waves 28A + 29A & Hardening — First-Stage Semantic Recall + RRF Fusion, `env/stale-worktrees`, Clap-Derived `2brain schema` Flags, and O(1)-FD Large-Batch Commits (`tb-search`, `tb-cognition`, `tb-fs-git`, `tb-app`, `two-brain`):**
  - **First-Stage Semantic Recall + RRF Fusion (`tb-search`, `tb-app`, `two-brain`, opt-in under `--features hybrid-rerank`):**
    - Added pure-domain Miri-clean `SearchIndex::freshness_multiplier_for`, `SemanticRecallConfig` (with fail-closed `validate()`), `SemanticCandidate`, `HybridDocVectors::semantic_top_k_scoped` (enforcing Rule #18 repo filtering and strict `SEM-48` negation polarity guard BEFORE top-K admission + Rule #25 deterministic `(cosine DESC, locator ASC)` ordering), `fuse_lexical_and_semantic_rrf_preserving_tail`, and `fuse_lexical_and_semantic_rrf` (`alpha <= 0.0` exact lexical identity, tail promotion without duplicates, Rule #33 monotonic RRF-scale tail projection).
    - Wired zero-BM25 semantic recall into `App::search_with_options` (strictly bypassing `exact == true` and `QueryClass::Locator`, falling back to description excerpts for frontmatter-only semantic hits, and gracefully degrading to bounded O(pool) rerank on `max_ram_bytes` overflow without OOM or caching).
    - Added `--semantic-recall`, `--recall-top-k`, `--recall-min-cos`, and `--rrf-k` to `2brain daemon start`, `2brain mcp --in-process`, and `2brain experiment hybrid-eval` with shared fail-closed validation, `QueryClass::Locator` eval/serving parity (Debt #1), and `semantic_recall` / `semantic_only_recalls` JSON telemetry.
  - **`env/stale-worktrees` Doctor Check & Clap-Derived `2brain schema` (`tb-cognition`, `tb-app`, `two-brain`):**
    - Added pure-domain Miri-clean `WorktreeEntry`, `parse_git_worktree_porcelain`, and `evaluate_stale_worktrees_check` (exempting the main worktree even inside `/tmp/*`, warning on `prunable`, missing paths, or linked `/tmp/*` & `/var/tmp/*` worktrees) and read-only host probe `check_stale_worktrees` (`13` total doctor checks; `SKIP` on non-Git dirs, `PASS` on clean Git repos, zero disk writes).
    - Wired `&Cli::command()` (`clap::CommandFactory`) into `2brain schema` (`2brain.cli-schema/v1`) to emit exact clap-derived `flags` (including aliases, `takes_value`, `required`, `help`) and `positionals` for every JSON-capable command, enforced by a bidirectional `Cli::command()` <-> `CLI_SCHEMAS` bijection test.
  - **O(1) Open-FD Large-Batch Commits & Security/Eval Debt Closure (`tb-fs-git`, `two-brain`):**
    - Fixed live rehearsal `EMFILE` (`os error 24`) on >1,024-note `2brain enrich apply` / `commit_ingest_batch` batches by dropping per-item confined parent dirfds immediately after `atomic_write_in_dirfd`, reopening confined parent dirfds per item during `rollback_applied_batch`, and streaming NUL-delimited pathspecs via `git add/commit --pathspec-from-file=- --pathspec-file-nul` above 256 paths (eliminating `ARG_MAX`/`E2BIG` risk).
    - Hardened `check_legacy_drift` (`tb-engine-health.sh`), `--http-token-file` (`resolve_http_token`), and `--policy` (`load_egress_policy`) onto single-FD `read_regular_file_to_string_nofollow` (Debt #2 & #3), and wired paired `ndcg_at_k` into `2brain enrich evaluate` so Rule #37's graded-rank non-regression guard applies to enrichment evaluations (Debt #4).
  - Recorded Wave 28A+29A structural invariants as Rule #38 in `CODING_STANDARDS.md`.

## [v0.6.4] - 2026-11-30

### Highlights
- **Waves 25 + 26 — Streaming Binary `.tbvec` Format, Strict G5 Gate, Declarative `2brain schema`, Active Governance Wakeup & Operator Tooling (`tb-search`, `tb-cognition`, `tb-app`, `tb-mcp`, `two-brain`, `tools/`):**
  - **Streaming Binary `TBVEC\x00\x01` Codec & Flat F16 Slab (`tb-search::tbvec`, `tb-search::hybrid`, `two-brain`, `tools/eval/export_model2vec.py`):** refactored `StaticEmbeddingModel` from per-token `Vec<u16>` allocations to one contiguous flat `Vec<u16>` slab (+ optional explicit char-trigram table), eliminating 50k+ tiny allocations and JSON peak-RSS spikes. Added pure-domain Miri-clean `from_tbvec_reader` / `from_tbvec_bytes` / `write_tbvec` / `validate_tbvec_header_and_stream` with pre-allocation `checked_mul` + `max_ram_bytes` bounds, O(1) NaN/Inf rejection, norm validation, and strict EOF checks. Auto-detected `.tbvec` vs legacy JSON via shared single-FD `open_regular_file_nofollow_bounded` + `BoundedReader` (also eliminating `TaskCommand::NextStep` path-to-FD TOCTOU), updated `export_model2vec.py` to default to `--format binary` with corrected `out_dim * 2 + 48` f16 RAM reporting and `--selftest`.
  - **Strict G5 Gate (`tb-cognition::experiment`, `tb-cognition::replay`, `two-brain`):** added `reject_rank_regression` and `require_positive_lift` (default `true`) to `ExperimentPolicy` and `EvalSuite`, optional paired `baseline_ndcg`/`candidate_ndcg` with fail-closed finiteness/pair validation, and `rank_delta`/`baseline_mean_ndcg`/`candidate_mean_ndcg`/`ndcg_delta` on `ExperimentEvaluation`; rejected rank/NDCG regressions (`< -1e-9`) and zero-lift ties; computed `ndcg_at_k` in `run_hybrid_eval`; and synchronized `RankerReplayReport::g5_evaluation.verdict` with `recommendation.action` on every downgrade.
  - **Declarative CLI JSON Schema Introspection (`2brain schema [cmd]`) & Missing `--json` Parity:** added `--json` to `analyze`, `audit-claims`, `fragility`, and `diff`; shipped `2brain schema [COMMAND...] [--json]` (`2brain.cli-schema/v1`) covering all 33 JSON-capable CLI commands with live CLI integration verification (`tests/schema_cli.rs`).
  - **Scoped Active Governance Injection in `2brain wakeup` / `tb_wakeup`:** extracted shared whitespace-trimmed `collect_open_governance_notes`, added Miri-clean compacted `fast_top_communities_scoped`, implemented `App::wakeup_scoped(max_tokens, repo_filter)` injecting `## Active Governance` (top 3 `correction.open` sorted by `recurs_count DESC, locator ASC` + open `finding.open` count) strictly when non-empty (zero extra noise on clean vaults) while obeying `max_tokens` and Rule #18 isolation; added `--repo` to `2brain wakeup` & `tb_wakeup` and enabled `tb_wakeup` with explicit allowed `repo` under `--policy`.
  - **Pure Tooling Additions (`tools/`):** added `tools/extract_transcript_corrections.py` (Python 3 stdlib only, 6 recurring failure detectors, fail-closed JSONL parsing, valid `correction.open::tb-govern` Markdown drafts, `--selftest`) and `tools/procedures/release-wave-v1.json` (`2brain.procedure/v1`, `dry_run: true` default, validated & dry-run tested in `tests/wave25_cli.rs`).
  - Recorded Wave 25+26 structural invariants as Rule #37 in `CODING_STANDARDS.md`.

## [v0.6.3] - 2026-11-30

### Highlights
- **Wave 24 — Single-Source MCP Catalog, `tb_task_next_step` Parity, Governance Doctor & Mechanical Coherence Gate (`tb-contracts`, `tb-cognition`, `tb-app`, `tb-ipc`, `tb-mcp`, `tb-skills`, `two-brain`):**
  - **Declarative Single-Source MCP Catalog (`tb-mcp/src/catalog.rs`):** unified 6 fragmented tool lists into `TOOL_CATALOG` + `catalog_summary()`, preserving the exact `38` read-only / `54` core baseline (`+15` cognitive, `+1` ingest, `+5` workflows, plus session-internal `tb_response_ring`), driving `build_tool_catalog`, `facade.rs`, `budget.rs`, Rule #18 policy blocklists/scope-injection, `2brain mcp --info`, and new `2brain info --json`.
  - **`tb_task_next_step` MCP/CLI/IPC Parity & Completion/Tie-Break Invariants:** extracted shared `tb_app::evaluate_task_next_step` + `"task_next_step"` `AppDispatcher` read verb (working identically in-process and over Unix socket `IpcClient`), exposed `tb_task_next_step` under `--allow-workflows` and facade `tb_query`, added `TaskPacket::has_unresolved_pending_operations()` refusing `TaskStatus::Completed` while `unchecked_steps` or unresolved `pending_operations` remain, and added `&cand.route_params` to `InvestigationSession` deterministic tie-breaking (Rule #25).
  - **Outcome Fidelity & Rule #18 Closure:** preserved `outcome_state == Some("unknown")` across `App::run_procedure_scoped` and `IpcClient::call_mutation`; blocked workspace-wide `tb_mutation_outcome` under active `--policy` repo restrictions; confined `Postcondition::LinkResolves` and schema reads (`tb_type`, `tb_type_tree`, `tb_subtypes`, `tb_instances_of`, `tb_candidates`, `tb_validate_value`) strictly to `scope_repo`; and added normalized qualified type resolution (`finding.open::tb-govern`) + optional `include_subtypes` to `App::instances_of_scoped`.
  - **MCP Schema Parity & `hybrid-eval` Validation Unification:** added `tb_task_next_step`, `case_sensitive`/`offset` on `tb_grep`, `limit`/`offset` on `tb_instances`/`tb_typed`/`tb_instances_of`/`tb_candidates`, raised `tb_search_tools` limit to `1..=100` including `tb_response_ring`, removed dead `tb_describe_tool` fallbacks, and unified `hybrid-eval` model loading (`is_file()`, 128 MiB cap, `deny_unknown_fields`), `--alpha`/`--auto-alpha` conflict checks, and `--repo` filtering.
  - **Executable Governance Check (`governance/open-work`):** consolidated `PLACEHOLDER_DIR_PREFIXES`, added `CheckCategory::Governance` and pure-domain `evaluate_governance_check` in `tb-cognition::doctor`, wired into `tb-app::doctor`, `tb_doctor`, and `2brain doctor` (`12/12 PASS` on clean vaults; `WARN` on open `finding.open`/`correction.open` with `recurs` chain counts or blocked tasks; `ERROR` on unresolved `pending_operations`, strictly isolated by `--repo`).
  - **Doc/Guide/Skill Sync & Mechanical Coherence Gate:** refreshed `guide.rs` (added `doctor` topic, fixed `23` semantic cases), `docs/llms.txt`, `skill/2brain/SKILL.md`, `tb-skills`, `README.md`, `spec/03-mcp-2.0-skills-and-contracts.md`, and `tools/capabilities.json`; added Rust reflection tests verifying catalog/schema/facade/dispatcher/doc bijection; wired `python3 tools/check_capabilities.py` (with `capture.py` scenario-count parity) into `Justfile` `gate`; and recorded Rule #36 in `CODING_STANDARDS.md`.

## [v0.6.2] - 2026-11-30

### Highlights
- **Wave 19 — IPC Outcome Fidelity, MCP Schema/Catalog Parity & Rule #18 Graph-Read Isolation (`tb-ipc`, `tb-app`, `tb-mcp`, `two-brain`):**
  - Fixed `tb-ipc::decode_ipc_error` and `IpcClient::call_mutation` to preserve `AppError::OutcomeUnknown` (`outcome_state == "unknown"`) as well as `"preview"`/`"failed"` states across the Unix daemon socket, preserving post-effect SEM-02 `ReadLedger`/`ResponseRing` invalidation and `RunReceipt` ambiguity reporting.
  - Aligned `AppDispatcher` with `schemas.rs` required keys (`pattern` for `tb_grep`, `type` for `tb_type`/`tb_subtypes`, retaining legacy aliases `query`/`name`), and registered `tb_blast_radius`, `tb_health_grade`, and `tb_record_feedback` in `build_tool_catalog` under `--allow-cognitive` (`38` default read-only tools unchanged).
  - Closed Rule #18 repo-isolation gaps under `--policy`: blocked workspace-wide `tb_graph_health`, rejected `::revoked` qualifiers in `tb_follow`, and confined `tb_references`, `tb_children`, `tb_neighborhood` (repo-scoped BFS), `tb_follow`, and `tb_resolved` to `scope_repo`.
  - Fixed poisoned-mutex fail-open on SEM-02 `ReadLedger` verification in `handle_guarded_mutation` and `handle_run_procedure`, rejected `--allow-workflows` with raw `.sock` targets lacking a workspace path, included `active_obligations` in `2brain task next-step` output, and recorded Rule #35 in `CODING_STANDARDS.md`.

## [v0.6.1] - 2026-11-29

### Highlights
- **Wave 16 — Issue #7 Closure (`U4`/`R7`/`R26` Criterion, `R11`/`R12` Reopening, `R14` `observed_at` + Origin Dedup, `U8` CLI Controller, Honest `R23` Capabilities):**
  - Added pure-domain `tb-cognition::criterion` (`0` I/O, Miri-clean, `2brain.criterion/v1`): caller-supplied typed `CriterionSpec` (1–8 OR alternatives, 1–8 AND `require`/`exclude` atoms, exact-unit `quantity: {value, unit, comparator}` without implicit unit conversion, comma-number boundary safety, honest truncation semantics where bounded bundles return `unknown` unless all alternatives are contradicted). Wired into `App::context_with_options`, `tb_context` schema, and content-addressed ETag hashing; without a caller criterion `tb_context` honestly reports `method: "none"`, `sufficiency: "unknown"`, `satisfied: false` and discloses `budget.estimator: "utf8_bytes_div_4"`, `exact: false`, `full_task: "unavailable"`.
  - Upgraded `tb-cognition::claims` (`R14`/`AE14`): added `TemporalStatus::NotYetKnown` for retrospective `observed_at`/`known_time > as_of` (strictly excluded from supersession, cycles, and ambiguity passes), fail-closed `as_of` validation in `App::audit_contradictions` and `2brain audit-claims`, and per-conflict `unique_origins` / `origin_counts` (ten-copy deduplication via explicit `origin` or `content_sha256`).
  - Upgraded `tb-cognition::detect_structural_gaps_with_evidence` and `build_orient_hint_with_evidence` (`U7`/`U8`, `R11`/`R12`): every gap now emits a `GapFinding` (`cause_kind: "structural_opportunity"`, `validity: "hypothesis"`, `not_checked`) and a content-bound 16-hex `evidence_fingerprint`; recording a decision with `evidence_fingerprint` preserves history and reopens the question (`reopened: true`, `prior_decision`) whenever either endpoint note changes.
  - Wired `tb-cognition::InvestigationSession` (`U8`/`R13`/`CV1`) into CLI `2brain task next-step <workspace> <task-id> --candidates <json>` over persisted `D08 TaskPacket`s and scoped workspace content hashes, with strict unresolved-operation filtering, persisted `TaskStatus` enforcement, and scope-bound route fingerprints.
  - Hardened `tools/check_capabilities.py` and `tools/capabilities.json` (`R23`) to require explicit non-empty `limits` on all 14 units, exclude `#[ignore]`d tests, and distinguish default-enabled vs opt-in (`--allow-cognitive`, `--allow-workflows`, `outcomes enable`, G5-gated) capabilities.
  - Expanded black-box semantic suite to `23/23` scenarios (`126/126` mandatory assertions + `SEM-48 1/1`) adding `SEM-45` and `AE07-26`, and captured Wave 16 defect classes as Rule #34 in `CODING_STANDARDS.md`.

## [v0.6.0] - 2026-11-29

### Highlights
- **Wave 15 — Live F16 Hybrid Reranker + 30m Idle-TTL Sweeper (`tb-search`, `tb-app`, `two-brain`):**
  - Wired optional `--hybrid-model`, `--hybrid-alpha`, `--hybrid-auto-alpha`, `--hybrid-pool`, `--hybrid-idle-ttl-secs`, `--hybrid-max-ram-mib`, and `--hybrid-no-negation-guard` flags into `2brain daemon start` and `2brain mcp --in-process` with background idle-TTL sweeping, monotonic tail score continuity (`rerank_hits_preserving_tail`), O(1) RAM ceiling pre-checks with bounded O(pool) on-the-fly fallback, and Rule #33 in `CODING_STANDARDS.md`.

## [v0.5.9] - 2026-11-29

### Highlights
- **Wave 14C — Offline Ranker Replay, F16 30m Idle TTL & Zero-Dep Hot-Path `FxHash` (`tb-contracts`, `tb-search`, `tb-cognition`, `tb-app`, `two-brain`):**
  - Shipped `2brain experiment replay-ranker` (`2brain.ranker-replay/v1`, G5-gated advisory Kendall τ / NDCG@K / MRR@K / Ratio12), pure-domain `ResidentHybridVectors` + `tb-app` 30m idle-TTL cache, zero-dep Miri-clean `FxHash` on internal integer/digest maps (`cold_load -12.3%`, `orient -20.3%`, `audit_contradictions -54.6%`), and Rule #32 in `CODING_STANDARDS.md`.

## [v0.5.8] - 2026-11-29

### Highlights
- **Wave 14B — Incremental Leiden, Merkle PPR Walk Cache (`LazyCull`) & Surprising Connections (`tb-cognition`, `tb-app`, `tb-mcp`, `two-brain`):**
  - Added pure-domain `tb-cognition::cache` (`0` I/O, Miri-clean):
    - **Merkle PPR Walk Cache (`PprWalkCache` + `compute_ppr_merkle_key`)**: 256-bit length-prefixed SHA-256 walk keys covering exact reachable unmasked components and co-change edges (with full scoped SHA-256 fallback when `overflowed`, `visited.len() < top_k`, or extreme `cochange_scale`), monotonic `last_seen_gen`, separate `lazy_evictions` vs `capacity_evictions`, and STITCH++-style `LazyCull` staleness pruning across unrelated `Generation` increments.
    - **Incremental Leiden (`update_communities_incremental` + `folder_merkle_fingerprints`)**: per-`(repo, dir)` SHA-256 digests with `CacheHit`, frozen-boundary `Incremental` warm-start (`<= 25%` node churn + isolated-node pruning), and compacted unmasked `build_compacted_adj` (closing Rule #18 community-ID note-count oracles and RNG shuffle drift from revoked repos) plus deterministic `BTreeMap` modularity tie-breaking.
  - Added pure-domain `tb-cognition::surprising` (`0` I/O, Miri-clean, `2brain.surprising/v1`):
    - Surfaces rare direct `CrossCommunityBridge` edges and best-mediator `UnexpectedTwoHopBridge` pairs (`degree <= 12`, low Jaccard neighborhood overlap, highest-scoring mediator per pair) strictly isolated by `repo_filter`.
  - Wired `PprWalkCache` and `IncrementalCommunityState` into `App::context_with_options` and `App::community_map_cached` with lock-inside Generation fences (Rule #9); exposed read-only `tb_surprising_connections` under `--allow-cognitive` and on the `--tools facade` `tb_analyze` router (preserving the default 38-tool read-only baseline) and CLI `2brain surprising [workspace] [--repo] [--limit] [--json]`.
  - Documented Wave 14B defect classes as Rule #31 in `CODING_STANDARDS.md`.

## [v0.5.7] - 2026-11-29

### Highlights
- **Wave 14A — `2brain doctor` & MCP `tb_doctor` (`tb-cognition`, `tb-fs-git`, `tb-journal`, `tb-app`, `tb-mcp`, `two-brain`):**
  - Added pure-domain `tb-cognition::doctor` (`0` I/O, Miri-clean) implementing the versioned `2brain.doctor/v1` structured check contract (`PASS | WARN | ERROR | SKIP`), fixed-point DAG `cascade-skip` evaluation with `--limit`-invariant summary counts, 3-tier fix safety (`Manual`, `Safe`, `Unsafe`), 6-class broken-link root-cause classifier (`TemplatePlaceholder`, `GitRenamed`, `CaseOrFolderDrift`, `FuzzyAliasOrMoc`, `BrokenAnchor`, `MissingConcept`), hub-authority-aware fuzzy MOC ranker (`FUZZY_AUTOFIX_MIN_SCORE = 0.85`), heading/`^block-id` anchor-drift probe, and unknown schema-type suggestions.
  - Added `analyze_fragility_scoped` (`tb-cognition::evolution`) with iterative masked Tarjan articulation/bridge discovery and `extract_claims_scoped` (`tb-app`) so Rule #18 repo-restricted doctor runs never leak cross-repo degrees, member existence oracles, claim relevance counts, or raw `review-decisions.jsonl` parse details.
  - Added per-commit NUL-delimited offline Git rename history (`FsWorkspaceStore::load_git_renames` using `git log --diff-filter=R -M --name-status -z --pretty=format:__2BRAIN_COMMIT__ --relative -- .`) preserving simultaneous same-commit shifts/swaps, and zero-write `Registry::inspect_readonly` (`tb-journal`) detecting recoverable/executing/corrupt outcome journals without touching `usage.json`.
  - Built `tb-app::doctor` DAG orchestrator + span-exact `SpeculativeOverlay`-verified `DoctorFixPlan` preserving canonical `[[target[:field][::repo][#anchor][|alias]]]` grammar, skipping YAML inline comments, rejecting YAML breakage or wikilink-count drift, enforcing `--only`/cascade-skip guards and writable-role allowlists, and reporting `AppError::OutcomeUnknown` on multi-repo partial apply failures.
  - Exposed read-only `tb_doctor` under `--allow-cognitive` and on the `--tools facade` `tb_analyze` router (preserving the default 38-tool read-only baseline), and shipped CLI `2brain doctor [workspace] [--repo] [--only] [--fix] [--unsafe-fixes] [--dry-run] [--strict] [--limit] [--audit-log] [--json]` with TOCTOU-free host checks (`env/daemon-socket`, `env/legacy-drift`, `journals/outcome-registry`, `journals/audit-log`), honest post-fix rescan, and POSIX exit codes `0/1/2`.
  - Documented Wave 14A defect classes as Rule #30 in `CODING_STANDARDS.md`.

## [v0.5.6] - 2026-11-29

### Highlights
- **Wave 13A — Fail-Closed Risk-Ack Gate (`tb-contracts`, `tb-app`, `tb-mcp`, `two-brain`):**
  - Added opt-in `--require-risk-ack` launch flag on `2brain mcp` (`LaunchPolicy::require_risk_ack`), enforcing short-lived (4h TTL) length-prefixed HMAC-SHA256 `risk_ack_token` tokens minted by `tb_preview_mutation` before destructive high blast-radius mutations (`tb_delete_file`, `tb_rename`, `tb_batch`, and `tb_rename_type`).
  - Bound exact case-sensitive destinations (`new_path` for `tb_rename`, `new_name` for `tb_rename_type`) into the MAC input so tokens cannot be replayed across operations, targets, destinations, or case-swapped type names.
  - Hardened `Locator::new` to reject empty path segments (`a//b.md`) and backslashes, closing non-canonical path normalization bypasses against graph-indexed policy gates.
  - Added `op: "rename_type"` support and Rule #18 `scope_repo` enforcement to `tb_preview_mutation`, enabling repo-restricted sessions to preview and obtain scoped `risk_ack_token`s without cross-repo leakage.
- **Wave 13B — Zero-Clone Speculative Overlay Preview (`tb-app/src/overlay.rs`, `mutations.rs`):**
  - Added `SpeculativeOverlay` (`evaluate_overlay`) over `&VaultSnapshot` (zero snapshot/index/graph cloning) reporting exact `newly_broken_links`, `resolved_broken_links`, `net_broken_links_delta`, `newly_ambiguous_stems`, and `schema_errors_before`/`after` inside `tb_preview_mutation`.
  - Preserved rename lineage (`renamed_from`) and per-target link multiplicities (`.md`-only resolution) so renamed notes diff accurately against their pre-rename source and duplicate wikilinks match net delta counts.
- **Wave 13C — Offline Git Co-Change PPR Channel & Rationale Projection (`tb-cognition`, `tb-fs-git`, `tb-app`, `two-brain`):**
  - Added pure-domain `tb-cognition::cochange` (`0` I/O, Miri-clean) computing cosine-normalized co-change edges (`count / sqrt(freq_a * freq_b)`, skipping bulk commits `> 25` notes, top-16 neighbors/node) and `run_kernel_seeded_ppr_with_cochange` (`provenance_scale = 0.4`, `NonFiniteDetected` guard on `out_weight_sum` overflow, strict Rule #18 repo isolation).
  - Wired member-scoped offline `git log --no-merges --name-only --relative -- .` extraction in `tb-fs-git`, live-snapshot filtering in `App::cochange_edges_cached`, `ContextStrategy::V2Cochange` (`strategy: "v2_cochange"`), and `--baseline-strategy` / `--candidate-strategy` flags on `2brain experiment context-eval`.
  - Added live-disk SHA-256 verified **Rationale Projection** (`rationale_hints` from same-repo linked `error-fix`/`decision`/`adr` notes + unrestricted `review-decisions.jsonl` rationales, hashed into `tb_context` ETag and summarized in `tb_wakeup`).
- **Wave 13D — Conservative Session `savings` Ledger (`tb-mcp/src/savings.rs`):**
  - Added session-isolated `SavingsLedger` tracking `ResponseRing` dedup and `tb_context` ETag `not_modified` token savings strictly once per underlying `(repo, path)` per session (`MAX_FILES_CREDITED_PER_CALL = 8`, saturating `u128`, Rule #18 repo-filtered reporting), surfaced via `tb_response_ring(op: "savings")` and `tb_help(action: "capabilities")`.
  - Documented Wave 13 defect classes as Rule #29 in `CODING_STANDARDS.md`.

## [v0.5.5] - 2026-11-29

### Highlights
- **Wave 12A — Epistemic Blast Radius, Vault Health Grade (A–F), HITS, K-Core & Sampled Brandes (`tb-cognition`, `tb-app`):**
  - Added pure-domain `tb-cognition::health` (`0` I/O, Miri-clean, repo-isolated):
    - **Epistemic Blast Radius (`compute_blast_radius`):** reverse-reachability dependent analysis with `fan_in` risk-ack gating (`>= 8`) and the hard epistemic lower-bound invariant (`lower_bound == true` on broken links, ambiguous stems, or depth truncation forbids `RiskLevel::Low`, clamping minimum risk to `Medium`).
    - **Vault Health Grade (`compute_health_grade`):** transparent multi-axis `A`–`F` grade with exact degree Gini inequality, linear-time $O(V+E)$ Batagelj-Zaveršnik K-Core decomposition (`compute_k_core`), directed HITS canonical authority separation (`authority / (1 + hub)` via `compute_hits`), ambiguous-link accounting, fail-closed `0`-note schema-error grading (`Grade F`), and missing-axis re-normalization.
    - **Zero-oracle scoped link classification (`tb-app::snapshot_link_health_counts`):** resolves wikilinks directly via `VaultSnapshot::resolve_link` while skipping cross-repo links outside `repo_filter` so revoked repositories can never be probed as an existence oracle (Rule #18).
  - Upgraded `brandes_betweenness` to automatically switch to deterministic 256-pivot sampled Brandes (`brandes_betweenness_with_pivots`, sampling strictly over connected unmasked nodes) above `2,000` active nodes while remaining exact below that threshold.
- **Wave 12B — F16 Resident Static Embeddings (`tb-search::hybrid`):**
  - Replaced `Vec<f32>` storage in `StaticEmbeddingModel` and `HybridDocVectors` with packed IEEE-754 binary16 (`Vec<u16>`, pure-Rust round-to-nearest-even `f32_to_f16`/`f16_to_f32` with post-rounding overflow clamp to `±65504.0`, zero external dependencies, Miri-clean), halving resident vector RAM with on-the-fly `f16 -> f32` cosine scoring and upfront RAM-budget enforcement.
- **Wave 12C — MCP, Facade, `preview_mutation` & CLI Wiring (`tb-app`, `tb-mcp`, `two-brain`):**
  - Enriched `tb_preview_mutation` with live `blast_radius` payloads across all operations (including missing-target dry-runs).
  - Exposed `tb_blast_radius` and `tb_health_grade` under `--allow-cognitive` and on the `--tools facade` `tb_analyze` router with strict Rule #18 `scope_repo` enforcement under `--policy` revocation, while preserving default `38`/`54`/`48` catalog counts.
  - Added `2brain health` and `2brain blast-radius` (`--repo`, `--scope-repo`, `--max-hops`, `--json`) CLI subcommands and recorded Wave 12 defect classes as Rule #28 in `CODING_STANDARDS.md`.

## [v0.5.4] - 2026-11-29

### Highlights
- **Wave 11 — Compact Static MCP Facade, Live-Verified `ResponseRing`, Scoped Feedback & MinHash+CMS+LSH Ingest Dedup (`tb-mcp`, `tb-search`, `tb-cognition`, `tb-app`, `two-brain`):**
  - **Static compact MCP facade (`--tools facade`, `tb-mcp/src/facade.rs`):** Collapses 38–68 individual tool schemas into 2–4 strict effect-partitioned domain routers (`tb_query` read-only, `tb_help` capabilities/schemas, `tb_mutate` for `--allow-mutations` / mutating workflows, `tb_analyze` for `--allow-cognitive`). Resolves facade routing before SEP-2663 `async_task`/elicitation dispatch while preserving default `38`/`54` core catalog counts under `--tools concise|full`.
  - **Per-session `ResponseRing` (`tb-mcp/src/ring.rs`):** Bounded session-isolated read cache (`32` entries / `2 MiB`) enabling `tb_content(dedup: true)` body deduplication while still issuing fresh live-verified SEM-02 HMAC `read_receipt`s, plus live-SHA-256-verified `peek`/`slice`/`grep` inspection and full invalidation across all mutating operations.
  - **Non-poisonable Scoped Feedback (`tb-search/src/feedback.rs`):** Pure-domain `Combo` + `Keyword` + `skip-above` feedback ledger with `max()` keyword merge, `>= 0.0` clamping (zero negative poisoning), repo-scoped `force_inject_candidates` (`cap <= 3`) rescuing zero-lexical-hit queries, and `feedback_rev` inclusion in `tb_context` `ETag` hashing.
  - **64-slot MinHash + Count-Min Sketch + Length-Stratified LSH (`tb-cognition/src/dedup.rs`, `tb-app/src/ingest.rs`):** CPU-only structural clone detector with 64 KiB CMS boilerplate filtering and repo-scoped `minhash_threshold` fail-closed gating in `tb_ingest` and `2brain ingest`.
- **Wave 10B & 10C — Adaptive `QueryClass` search, `tb_context` v2 & paired G5 multi-hop verification (`tb-search`, `tb-cognition`, `tb-app`, `tb-mcp`, `two-brain`):**
  - **Adaptive lexical & hybrid search (`tb-search`, `tb-app`):** Wired `QueryClass::KeywordSoup` disjunctive branch fusion (capped to 16 branches; bypassed when `exact=true` or `min_should_match` is explicit to preserve SEM-09) and exact-over-suffix `QueryClass::Locator` path lift into `SearchIndex::query_with_options`; added `query_class` and continuous `alpha` telemetry to `tb_search` and `auto_alpha` support (`--auto-alpha`) to `HybridRerankConfig` / `2brain experiment hybrid-eval`.
  - **`tb_context` v2 (`tb-app/src/context.rs`, `tb-cognition`, `tb-mcp`):** Upgraded `tb_context` with repo-isolated `run_kernel_seeded_ppr_scoped`, generation+repo-cached `fast_community_map_scoped`, submodular `select_orthogonal_slots`, Graded-Fidelity Packing (`L0` full / `L1` headings+excerpt / `L2` compact metadata under `max_tokens`), companion-pole priority eviction over peripheral PPR bridges, `ratio12`/`low_confidence`, live-disk SHA-256 verified content-addressed `ETag` / `if_none_match` delta (`not_modified: true`), and `strategy: "v2" | "baseline"` paired A/B switch. Exempted `tb_context` from post-hoc `ResponseBudget` trimming so `etag` and `why` assessments stay strictly consistent.
  - **G5 multi-hop context evaluator (`two-brain`):** Added `2brain experiment context-eval` with matched `max_tokens`, honest wire-JSON token accounting, and fail-closed `min_null_z_score = 2.0` (`PromoteCandidate` verified on a 48-task, 7-family bilingual + `multi_hop` holdout).
- **Wave 9 & 10A — Clean-room synthesis of Gortex, STITCH++, and CPU-Memorilla++ primitives (`tb-syntax`, `tb-search`, `tb-cognition`, `tb-app`, `tb-mcp`, `two-brain`, `tb-fs-git`):**
  - **CommonMark inline code-span & indented fence correctness (`tb-syntax`):** Match exact closing backtick run lengths, skip backslash-escaped opening backticks (`\``), and recognize up to 3-space indented fenced code blocks so wikilinks inside inline code or indented fences are never misparsed as graph edges.
  - **Unified MCP response budget & fast cold-start wakeup (`tb-mcp`, `tb-app`, `tb-cognition`, `two-brain`):**
    - Added `budget.rs` (`max_response_bytes` / `max_tokens` with 40 KiB default) targeting the byte-heaviest array, stripping non-essential fields (`excerpt`/`raw`) before binary-search trimming, adjusting `next_offset`, and exempting `tb_content` and workflow/integrity-critical tools (`tb_task_*`, `tb_run_procedure`, `tb_mutation_outcome`, `tb_reconcile`, `tb_describe_tool`).
    - Added `App::wakeup` (`2brain wakeup <path>` + `tb_wakeup` under `--allow-cognitive`), backed by O(E) single-seed `tb_cognition::fast_top_communities` (zero Brandes/null-model cost, zero `topology_cache` mutation, strict char-counted token budget including truncation notice).
  - **Single-source agent distribution (`two-brain`, `skill/`, `docs/`):** Added `skill/2brain/SKILL.md`, `docs/llms.txt`, and `2brain guide [topic]` embedding `SKILL.md` at compile time via `include_str!`.
  - **STITCH++-style typed stateful test harness (`tb-fs-git`):** Added `tests/stateful_stitch.rs` exercising randomized `Create`/`Edit`/`Delete`/`Rename`/`AddDep`/`RemoveDep`/`BadEditStaleHash` sequences with `require` vs `check` accounting, `StoreError::CasMismatch` / `AlreadyExists` precision, incremental-vs-full snapshot/diagnostics/search parity, and deterministic delta-debugging shrinking.
  - **Pure-domain CPU-Memorilla++ primitives (`tb-search`, `tb-cognition`):**
    - Added `query_class.rs` (`QueryClass`, continuous `alpha`, bilingual EN+RU `KeywordSoup` splitter, `ProseMode`, exact-ID / path-literal detection).
    - Added `kernel_weights_iqr` (overflow-safe Nadaraya-Watson IQR bandwidth), `edge_provenance_weight`, `run_kernel_seeded_ppr` (fail-closed `NonFiniteDetected`, honest `"unverified:"` origin tags), and `select_orthogonal_slots` (input-order-invariant MMR/Jaccard + community diversity).
- **Workspace-level `workspace.yaml` `search:` precedence & fail-closed manifest splicing (`tb-fs-git`):**
  - Promoted `workspace.yaml` `search:` (`weights` + `freshness`) as the top-priority workspace-wide search config (with `.2brain/repo.yaml` kept as single-repo / `own`-member fallback), wired into both live snapshots and `load_snapshot_at_git_ref`.
  - Generalized non-destructive YAML top-level splicing (`splice_yaml_top_level_section`) across `update_repo_deps` and `update_workspace_member`, handling zero-indented block sequences, multiline flow sequences, comments, `...` document end markers, scalar quoting, and post-splice YAML round-trip validation before atomic write.
  - Hardened `load_snapshot_inner` so escaping/malformed `workspace.yaml` fails closed with explicit diagnostics instead of falling back to single-repo `"primary"` scanning, and always validates member `.2brain/repo.yaml` confinement even when `workspace.yaml` provides `search:`.
- **CI & tooling hardening (`.github/workflows/`, `scripts/`):**
  - Upgraded GitHub Actions pins in `ci.yml` and `release.yml` to Node 24 releases (`checkout@v7.0.1`, `upload-artifact@v7.0.2`, `download-artifact@v8.0.2`) and added a dedicated `macos-check` (`macos-latest`) job to `ci.yml`.
  - Added `--concurrency`, exponential backoff (skipping permanent 4xx errors), `note_hash` deduplication, `fsync` + `S_ISREG` cache safety, and accurate cache-eligible hit-rate reporting to `scripts/enrich_llm.py`.
  - Added declarative recurring-error extractor `scripts/extract_error_fixes.py` (`--rules`, `--selftest`, `O_NOFOLLOW` + `S_ISREG`, level-aware JSONL filtering) driving `2brain ingest --format error-fix`.

## [v0.5.3] - 2026-11-28

### Highlights
- **Sparse-field 4-field BM25 normalization & `.2brain/repo.yaml` search config (`tb-search`, `tb-fs-git`, `tb-app`):**
  - Normalized BM25 field average lengths by `non_empty_docs[field]` instead of corpus-wide `live_docs`, eliminating the ~35x length-normalization penalty on partially enriched corpora (verified on a 40-task, 6-family bilingual live-vault holdout: `fulfillment 0.900 -> 0.950`, `MRR 0.847 -> 0.9375`, `paraphrase_ru +28.6 pp` / `+0.215 MRR`, `0` critical violations).
  - Split frontmatter enrichment into separate `keywords`/`aliases` (`2.2`) and `search_questions`/`questions` (`1.4`) fields behind configurable `SearchWeights` and `FreshnessPolicy::sanitized()`.
  - Added optional `search.weights` and `search.freshness` configuration in `.2brain/repo.yaml` (honored in single-repo, multi-member `workspace.yaml` `own` repos, and historical Git snapshots) with strict finite/range diagnostics (`invalid-repo-config` / `duplicate-search-config`) and non-destructive `deps:` splicing in `tb_add_dep` / `tb_remove_dep`.
- **Shared metadata projection, typed ingest actions & honest G5 token accounting (`tb-app`, `tb-fs-git`, `two-brain`):**
  - Extracted `tb_app::search_doc` as the single source of truth for BM25 enrichment fields, `FreshnessMeta`, and hybrid document text across `tb-fs-git`, `tb-app::enrich`, and `two-brain`.
  - Replaced `IngestGateReport.action: String` with the typed `IngestAction` enum (`create` / `refresh` / `conflict`).
  - Consolidated G5 paired evaluation into `two-brain/src/eval_common.rs` with real excerpt/metadata token accounting (`ceil(chars / 4)` instead of flat per-hit estimates), `--min-should-match`, and `repo::path` matching across `enrich evaluate` and `hybrid-eval`.
  - Aligned `build_simulated_enriched_index` with `build_enrichment_apply_plan`, refused explicit `--repo <dependency>` across ingest paths, and added Russian stopwords to `heuristic_enrich`.
- **`error-fix` schema compatibility & YAML key safety (`tb-app`):**
  - Replaced string-prefix merge checks in `ErrorFixAtom` with `Option<String>`, preserved safe unconsumed workspace schema keys (`extra_fields`) fail-closed (`[A-Za-z_][A-Za-z0-9_-]{0,63}`), and hardened `write_yaml_field` against frontmatter breakout.
- **Cross-platform prebuilt releases, SLSA provenance & tooling (`scripts/`, `tools/`, `.github/workflows/release.yml`):**
  - Expanded `.github/workflows/release.yml` to build both `x86_64-unknown-linux-gnu` (`ubuntu-latest`) and `aarch64-apple-darwin` (`macos-latest`) with `--target` CycloneDX 1.5 SBOMs, `COPYFILE_DISABLE=1` tarballs, portable Python SHA-256 manifests, and per-target SLSA provenance (`actions/attest-build-provenance@v4.2.2`).
  - Hardened `scripts/enrich_llm.py` (`max_tokens: 4096`, bounded `--retries`, bilingual EN+RU prompt, `--system-prompt-file`), hardened `tools/eval/export_model2vec.py`, and tightened `tools/check_capabilities.py` to require `#[test]`/`#[tokio::test]` attributes.

### Prebuilt Assets (`x86_64-unknown-linux-gnu`, `aarch64-apple-darwin`)
- `2brain-<target>.tar.gz` — standalone `cargo-auditable` release binary.
- `2brain-<target>.cdx.json` — CycloneDX 1.5 Software Bill of Materials (SBOM).
- `SHA256SUMS.txt` / `2brain-<target>.sha256` — SHA-256 checksums + GitHub SLSA build provenance attestations.

**Full Changelog**: https://github.com/rager306/2brain/compare/v0.5.2...v0.5.3

---

## [v0.5.2] - 2026-11-28

### Highlights
- **3-field BM25 enrichment & type-aware freshness (`tb-search`, `tb-app`):** Index `keywords`, `search_questions`, and `aliases` alongside body text, with configurable type-aware freshness decay (`durable` types do not decay; transient notes use half-life decay).
- **Offline note enrichment & deterministic cache (`2brain enrich`, `scripts/enrich_llm.py`):** Added `2brain enrich plan|heuristic|apply|evaluate` backed by a fail-closed `(note_hash, model, prompt_version)` JSONL cache, safe frontmatter splicing (`O_CREAT|O_EXCL|O_NOFOLLOW` + `renameat` + `fsync`), and an external tooling driver supporting both OpenAI-compatible and Anthropic-compatible endpoints gated by `2brain experiment evaluate-arm`.
- **`error-fix` ingest atoms (`tb-app`, `tb-mcp`):** Added canonical `--format error-fix` ingestion with normalized error-signature deduplication, `occurrences` accumulation, and `freshness: "durable"` output.
- **MCP `resources/subscribe` push notifications — in-process & daemon Unix-socket (`tb-ipc`, `tb-mcp`, `two-brain`):**
  - Added `ResourceUpdateHub` supporting both legacy `resources/subscribe` and MCP 2.0 `2026-07-28` `subscriptions/listen` over `2brain://<repo>/<path>` URIs, bounded per-session fan-out (`Weak` + `DropGuard`), and full `EgressPolicy` revocation enforcement.
  - Added daemon-side `IpcEventHub`, `serve_unix_socket_with_events`, monotonic `last_published` snapshot-delta publishing across watcher reloads and non-replayed mutations, and reconnecting `spawn_resource_event_bridge_with_initial` with upfront capability probing and envelope isolation.
- **Feature-gated U14 hybrid reranker (`--features hybrid-rerank`, `tb-search`, `tools/eval/`):** Pure-domain, zero-I/O Miri-clean static token embedding reranker (`StaticEmbeddingModel`, `HybridDocVectors`, `rerank_hits`) with `SEM-48` negation/contraction polarity guard, strict RAM ceiling enforcement, zero-dependency Model2Vec `safetensors` exporter (`tools/eval/export_model2vec.py`), and paired G5 evaluation (`2brain experiment hybrid-eval`).
- **Prebuilt auditable release pipeline (`.github/workflows/release.yml`):** Automated `cargo-auditable` release binary packaging, CycloneDX 1.5 SBOM generation, and SHA-256 verification manifests.
- **Semantic & security verification:** Expanded the black-box semantic suite to 21 E0/G1–G5 cases (110 assertions + `SEM-48` control), rejected `/` and `..` in `Locator::new` repository slugs, and recorded defect classes #21–#22 in `CODING_STANDARDS.md`.

### Prebuilt Assets (`x86_64-unknown-linux-gnu`)
- `2brain-x86_64-unknown-linux-gnu.tar.gz` — standalone `cargo-auditable` release binary.
- `2brain-x86_64-unknown-linux-gnu.cdx.json` — CycloneDX 1.5 Software Bill of Materials (SBOM).
- `SHA256SUMS.txt` / `2brain-x86_64-unknown-linux-gnu.sha256` — SHA-256 checksums.

```sh
sha256sum -c SHA256SUMS.txt
tar -xzf 2brain-x86_64-unknown-linux-gnu.tar.gz
./2brain --version
```

**Full Changelog**: https://github.com/rager306/2brain/compare/v0.5.1...v0.5.2

---

## [v0.5.1] - 2026-11-28

### Highlights
- **Description quality audit & inline `tb_ingest`:** Added `2brain check --audit-descriptions` (`missing`, `weak`, `stale` descriptions) and the opt-in fail-closed `tb_ingest` MCP tool (`--allow-ingest`) with SEM-02 prior-read enforcement.
- **Revocation, egress boundaries & hash-chained audit log (`--policy`, `--audit-log`):** Enforced `EgressPolicy` (`allowed_repos`, `revoked_repos`, `allow_external_egress`) across tools, resources, prompts, skills, and `tb_context`, backed by a hash-chained JSONL audit log and `2brain outcomes` CLI.
- **SHA-256 backup/restore & black-box semantic harness:** Added `2brain backup` / `2brain restore` (symlink-safe, atomic staging, manifest verification), `tools/check_capabilities.py`, and `tools/semantic/run_semantic_suite.py`.
- **Durable cross-client workflows (`--allow-workflows`):** Added D08 `TaskPacket` (`2brain task`), D09/D10 declarative `ProcedureSpec` + `RunReceipt` (`2brain procedure`), and bounded investigation sessions.
- **G5 evaluation gates (`2brain experiment`):** Added U13 experience promotion (`evaluate-lesson`), U14 paired arm evaluation (`evaluate-arm`), and diagnostic origin-deduplicated Personalized PageRank (`ppr`).

**Full Changelog**: https://github.com/rager306/2brain/compare/v0.5.0...v0.5.1

---

## [v0.5.0] - 2026-11-28

### Highlights
- **Clean-room `2brain ingest` pipeline:** Fail-closed conversion of `.md`, `.txt`, `.html`, `.csv`, `.json`, and `.jsonl` into typed Markdown notes with zero-TOCTOU `openat(O_NOFOLLOW)` reads, schema/link validation, BM25 near-duplicate detection, and atomic multi-note Git commits (`FsWorkspaceStore::commit_ingest_batch`).
- **Hardened Streamable HTTP deployment template:** Added production-ready `systemd` unit templates and documentation for loopback/authenticated Streamable HTTP MCP 2.0 serving.

**Full Changelog**: https://github.com/rager306/2brain/compare/v0.4.0...v0.5.0

---

## [v0.4.0] - 2026-11-28

### Highlights
- **Streamable HTTP MCP 2.0 transport (`--http`):** Added stateless MCP `2026-07-28` + optional legacy SSE sessions (`--http-legacy-sessions`), Bearer auth, DNS-rebinding `Host`/`Origin` validation, and bounded POST body timeouts.
- **Incremental search & gap-detection speedup:** Added incremental `SearchIndex` updates with deterministic `Locator` tie-breaking and tombstone compaction (~8x faster incremental reload, ~3.2x faster structural gap detection).
- **Read-only benchmark CLI:** Added `2brain bench` measuring cold load, incremental refresh, BM25 query latency, cognitive analytics suite, and RSS.

**Full Changelog**: https://github.com/rager306/2brain/compare/v0.3.0...v0.4.0

---

## [v0.3.0] - 2026-11-28

### Highlights
- **Full 54-tool MCP catalog & multi-member `workspace.yaml`:** Completed all 54 core tools (38 read-only, 16 gated mutating) plus multi-repository workspace composition.
- **Persistent Negative Memory & SEP-2663 elicitation:** Added fail-closed `review-decisions.jsonl` persistence (`tb_record_decision`, `tb_list_decisions`), full tool schemas (`--tools full`), structured error recovery hints, and interactive elicitation.
- **Incremental watcher refresh & overflow safety:** Added single-file incremental snapshot reload (`tb_fs_git::refresh_snapshot_incremental`), overflow-safe `notify` channels with atomic full-reload fallback, and Miri-clean randomized property tests in `tb-syntax` and `tb-graph`.

**Full Changelog**: https://github.com/rager306/2brain/compare/v0.2.1...v0.3.0

---

## [v0.2.1] - 2026-11-28

### Highlights
- **Inotify watcher self-trigger fix:** Filtered `notify::recommended_watcher` strictly to mutating filesystem events (`Create`, `Remove`, `Modify(Data|Name|Any|Other)`, `Access(Close(Write))`), ignoring `Access(Open/Read/Close(NoWrite))` and `Modify(Metadata)` (`atime`) updates that caused a 100% CPU reload loop.

**Full Changelog**: https://github.com/rager306/2brain/compare/v0.2.0...v0.2.1

---

## [v0.2.0] - 2026-11-28

### Highlights
- **Clean-room MIT hexagonal monorepo (13 crates, 1 binary):** Pure zero-I/O Miri-clean domain crates (`tb-contracts`, `tb-syntax`, `tb-schema`, `tb-graph`, `tb-search`, `tb-cognition`), application core (`tb-app`), zero-TOCTOU dirfd-confined Git/FS store (`tb-fs-git`), durable outcome journal (`tb-journal`), SEP-2640 skills (`tb-skills`), Unix-socket IPC daemon (`tb-ipc`), and MCP 2.0 server (`tb-mcp`).
- **Cognitive & epistemic analytics:** Pure CSR Louvain/betweenness topology (`2brain analyze`), D03/R14 temporal claims & contradiction auditing (`2brain audit-claims`), hub fragility (`2brain fragility`), and historical Git diff graphs (`2brain diff`).
- **Fail-closed write safety:** SEM-02 full-read gate (stateful `ReadLedger` + stateless CSPRNG HMAC `read_receipt`), interprocess `write.lock`, CAS SHA-256 verification, and durable outcome registry.
