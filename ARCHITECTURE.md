# Architecture

This document gives a bird's-eye map of **2brain** — its 17-crate hexagonal
layout, core data types, negative architectural invariants, and concurrency and
storage boundaries. Following the matklad pattern, it names crates, modules,
and types directly rather than brittle line-number links.

## Bird's-Eye Overview

`2brain` treats plain Git-tracked Markdown files (`*.md`) and declarative YAML
schemas (`type/*.type.yaml`, `workspace.yaml`, `.2brain/repo.yaml`,
`.2brain/ignore`) as the sole durable source of truth. There is no embedded
database: at startup (and incrementally on edits), the engine scans workspace
members via `O_NOFOLLOW` directory descriptors into an immutable in-memory
`VaultSnapshot` containing the parsed notes, `SchemaRegistry`, compressed
sparse-row `TypedLinkGraph`, and 5-field `SearchIndex`.

A single binary (`2brain`) exposes three runtime surfaces over the same
application core (`tb-app`):

1. **Direct CLI:** Onboarding (`init`), diagnostics (`check`, `doctor`,
   `health`), analytics (`wakeup`, `analyze`, `audit-claims`, `fragility`,
   `surprising`, `mentions`, `duplicates`, `blast-radius`, `diff`), offline
   enrichment/ingest/backup, durable workflows (`task`, `procedure`), and paired
   G5 evaluations (`experiment`).
2. **Unix-Socket Daemon (`2brain daemon`):** Keeps one hot `VaultSnapshot` in
   memory behind `ArcSwap`, refreshes incrementally via a dedicated OS watcher
   thread, and serves concurrent CLI and MCP clients over a length-prefixed IPC
   protocol (`tb-ipc`).
3. **MCP 2.0 Server (`2brain mcp`):** Serves `2026-07-28` (plus legacy
   `2024-11-05..2025-11-25`) over stdio or Streamable HTTP, with SEP-2640
   skills (`tb-skills`), SEP-2663 async tasks/elicitation, and fail-closed
   write gating (`SEM-02`).

## 17-Crate Hexagonal Codemap

Dependencies point strictly inward (`binary -> adapters -> app -> domain`) and
are enforced mechanically in CI by `scripts/check_layer_deps.py`.

### Domain Layer (`crates/domain/*`)

Pure deterministic Rust: zero filesystem I/O, zero networking, zero async
runtime, `#![forbid(unsafe_code)]` across all 8 domain crates, Miri-clean.

- **`tb-contracts`**: Shared algebraic value types and identity newtypes
  (`Locator`, `NodeId`, `TermId`, `TypeId`, `Generation`, `RevisionDigest`,
  `WriteGuardHash`), `Assessment<T>`, typestate `WriteIntent`, durable
  `TaskPacket` (`task` module), and `OutcomeState`.
- **`tb-syntax`**: Strict UTF-8 validation (`SEM-04`), YAML 1.2 frontmatter
  parsing (`saphyr`), single-pass `memchr` `[[wiki-link]]` and heading /
  `^block-id` extraction (`ParsedDocument`, `EdgeKind`), syntax-masked prose
  spans (`extract_prose_spans`), and EN/RU tokenization (`tokenize`).
- **`tb-schema`**: `*.type.yaml` definition parser (`parse_type_def`),
  `SchemaRegistry`, single inheritance (`extends`), repo-scoped field
  validation (`effective_fields_scoped`, `validate_document`), and typed
  `Diagnostic` / `Severity` records.
- **`tb-graph`**: Compact `u32` CSR `TypedLinkGraph` (structural, navigational,
  `Supersedes`, and `ConflictsWith` edges), iterative Tarjan SCCs, undirected
  bridges and articulation points, triangle transitivity, and bounded N-hop
  neighborhoods.
- **`tb-search`**: Configurable 5-field (`body`, `description`, `keywords`,
  `search_questions`, opt-in filename stem `title`) delta-varint `Bm25Index`
  with CoW `Arc<PostingBlock>` sharing (`posting`), sparse-field length
  normalization, body proximity, type-aware `FreshnessPolicy`, and literal
  `grep_text` (`SEM-09`) (`scoring`), conservative EN+RU suffix stemming
  (`stem`), declarative `SynonymTable` (`synonyms`), unconditional `SEM-48`
  negation guards (`negation`), query classification (`query_class`), feedback
  ledger (`feedback`), and feature-gated (`hybrid-rerank`) flat-slab F16
  `.tbvec` codec (`tbvec`) plus RRF semantic recall (`hybrid`).
- **`tb-cognition`**: Pure-domain epistemic and topological algorithms:
  Brandes betweenness and gateways, Peel-the-Onion, compacted 5-seed Leiden
  modularity with Maslov-Sneppen null Z-score, Callon quadrants, dual-layer
  structural gaps, offline unlinked mentions (`mentions`, `TokenTrie`),
  length-stratified LSH + 64-slot MinHash near-duplicate detection (`dedup`),
  temporal claims and Polysingularity contradictions (`claims`), deterministic
  criteria (`criterion`), `2brain.doctor/v1` DAG evaluator (`doctor`), hub
  fragility with counterfactual `F18` hub-impact (`evolution`), InfraNodus `(M, C, E)` top-4 BC entropy + `insightClusters` + cluster-level conductance gaps (`discourse`), ephemeral 4-token co-occurrence `optimize_reasoning` + `compare_with` (`reasoning`), unified `ReTree` actualization queue (`actualization`), bounded investigation controller (`investigation`), and paired G5 evaluators (`experiment`, `experience`, `replay`).
- **`tb-gardener`**: Pure zero-I/O `#![forbid(unsafe_code)]` Miri-clean
  gardener core: deterministic DLP scanner (`aho-corasick` + `regex-automata`
  + Shannon entropy) emitting egress typestates
  (`ClassifiedNote::{HardBlocked, LocalOnly(LocalPayload), CloudEligible(CloudPayload)}`),
  sans-IO meta-prompt `GardenerFsm` + `GardenerCheckpoint`, fail-closed
  `2brain.gardener-policy/v1` YAML loader (`policy.rs`, `policy_yaml.rs`),
  `InfraNodus` cognitive-state router + volatile half-life decay +
  `diff_source_hashes` staleness (`cognitive.rs`), frontmatter /
  `Related`-bullet / superseded-MOC sanitizers (`sanitize.rs`), Repository
  Sleep policy/delta/merge engines (`sleep_policy.rs`, `sleep_delta.rs`,
  `sleep_delta_merge.rs`), and deterministic Unicode numeric claim grounding
  (`claim_grounding.rs`).
- **`tb-research`**: Pure zero-I/O `#![forbid(unsafe_code)]` Miri-clean
  5-phase SPARC deep-research engine (`ADR-0014`): compile-time typestate
  controller (`sparc.rs`), `>= 3` conjunctive acceptance criteria +
  DLP-screened `ScreenedQuery` token (`spec.rs`), bounded `<= 140`-word
  `ReTree` compression + untrusted-content sanitizer (`retree.rs`),
  canonical two-sided log-space `EvidenceTree` e-process with dual
  `(canonical_url, content_sha256)` + `content_sha256` deduplication and
  mandatory conflict preservation (`evidence.rs`), and Evidence/Synthesis
  Markdown draft compiler with verified `Support(s)` links (`writeback.rs`).

### Application Layer (`crates/app/tb-app`)

Orchestrates use cases over domain crates (`#![forbid(unsafe_code)]`) and
defines hexagonal port traits (`WorkspaceStore`, `OutcomeStorePort`,
`TaskStorePort`, `RunReceiptStorePort`, `SleepTombstoneStorePort`,
`LlmDecisionPort`, `LlmGenerationPort`, `LlmBatchPort`,
`ResearchSearchPort`, `ResearchFetchPort`)
with zero concrete I/O dependencies.

- `lib.rs` / `read_core.rs` / `write_core.rs` / `fpa.rs`: `App`, immutable
  `VaultSnapshot` (`ArcSwap`), orthogonal FPA serving admission and
  `rejected_approach` Do-Not-Retry recall, `SpeculativeOverlay`, post-write
  bounded diagnostics, and release-admitted `tb_context` assembly (`context.rs`).
- `analytics.rs` / `actualize.rs` / `doctor.rs` / `enrich.rs` / `ingest.rs` /
  `procedures.rs` / `research.rs` / `sleep.rs` / `sleep_grounding.rs`:
  Generation-fenced topology, fragility, dedup, actualization, and PPR caches;
  workspace doctor orchestration and fix planning; offline enrichment, ingest,
  Repository Sleep planning + live grounding verification, and Rule #18
  local-recall / `SpeculativeOverlay` research writeback pipelines; D09/D10
  procedure execution and independent postcondition verification.
- `dispatch.rs`: Unified `AppDispatcher` verb router consumed identically by
  in-process callers, `tb-ipc`, and `tb-mcp`.

### Adapter Layer (`crates/adapters/*`)

- **`tb-fs-git`**: `FsWorkspaceStore` (`lib.rs`) implementing zero-TOCTOU
  dirfd-relative confinement (`confinement.rs`: `openat`/`O_NOFOLLOW`, atomic
  temp writes, `std::fs::File::lock` `write.lock`), workspace/manifest scanning and incremental
  `Arc`-sharing reloads (`scanner.rs`: `.2brain/ignore`, `collect_note_edges`,
  `load_snapshot*`, `refresh_snapshot_incremental`, `check_workspace*`), and
  local-only Git operations (`git_ops.rs`: `O(1)`-FD atomic batch commits with
  rollback, historical Git-blob hydration `read_exact_at_git_ref`,
  `load_snapshot_at_git_ref`, rename/co-change history loaders).
- **`tb-journal`**: Crash-safe local persistence adapters: CRC-32 framed
  ADR-0009 `FileOutcomeStore` (`outcome_registry`, `outcome_journal`),
  CAS-checked `FileTaskStore` (`task_packets`), bounded `RunReceiptStore`
  (`run_receipts`), `FileFeedbackStore` (`feedback_store.rs`), and hash-chained `AuditLog` (`audit_log`).
- **`tb-skills`**: SEP-2640 `skill://` catalog projecting built-in guides and
  vault `mcp.skill`/`pattern` notes with SHA-256 manifests.
- **`tb-ipc`**: Big-endian `u32` framed Unix-socket client/server (`IpcClient`,
  `DaemonLock`) with `O_NOFOLLOW` lock acquisition, `0700`/`0600` permissions,
  transparent CLI-over-IPC handshake, and resource-update push streaming.
- **`tb-mcp`**: MCP 2.0 server (`TwoBrainMcp`) over stdio and Streamable HTTP,
  `Single-source TOOL_CATALOG` (`catalog.rs`, `38` RO / `54` core + `16` cognitive + `1` ingest + `5` workflows), `ToolsMode::{Full, Concise,
  Facade}` (`facade.rs`, `schemas.rs`), `EgressPolicy` (`policy.rs`),
  `ResourceUpdateHub` (`subscriptions.rs`), and modularized read/write/workflow
  handlers (`handlers_read.rs`, `handlers_write.rs`, `handlers_workflow.rs`).
- **`tb-llm`** *(optional `--features gardener`, default OFF)*: Thin async
  HTTP/TLS LLM adapter built on `hyper 1` + `hyper-rustls` + `ring` +
  `webpki-roots` (zero OpenSSL) implementing `tb-app::llm_port` for OpenAI
  `/v1/decisions`, `/v1/responses`, `/v1/chat/completions`, `/v1/batches`,
  Anthropic `/v1/messages`, and validated loopback endpoints (`egress.rs`
  enforces `EgressClass::admit` fail-closed before any network I/O).
- **`tb-web`** *(optional `--features research`, default OFF)*: Pure-Rust
  SSRF-hardened HTTPS research adapter (`tokio-rustls` + `webpki-roots` +
  `hyper 1`, `#![forbid(unsafe_code)]`, zero OpenSSL) implementing
  `tb-app::research_port` with DNS-pinned `SocketAddr` connection
  (`connector.rs`), strict IPv4/IPv6 special-use blocking (`ssrf.rs`),
  port-443-only zero-redirect `Accept-Encoding: identity` `<= 2 MiB`
  fetches, SearXNG/Brave JSON search (`search.rs`), header-only
  `RedactedSecret`, and zero-socket offline `FixtureResearchPort`
  (`fixture.rs`).

### Composition Root (`crates/bin/two-brain`)

Wires concrete adapters into `tb-app` and exposes the single `2brain` CLI
(`main.rs`, `cmd_daemon.rs`, `cmd_analytics.rs`, `cmd_extract.rs`,
`cmd_workflows.rs`, `cmd_sleep.rs`, `cmd_sleep_activity.rs`,
`cmd_sleep_apply.rs`, `cmd_sleep_store.rs`, `cmd_experiment_sleep.rs`,
`init.rs`, `doctor.rs`, `backup.rs`, `bench.rs`, `enrich.rs`, `ingest.rs`,
`ipc_cli.rs`, `guide.rs`, `schema_cmd/{mod,core,analytics,workflows,experiments,ingest_enrich,gardener,sleep_extract}.rs`, `eval_common.rs`, plus shared
`rehearsal.rs` and feature-gated `enrich_llm.rs`,
`garden/{mod,dlp_hygiene,hygiene_apply,providers,note_runner,stage_c_judge,moc,intake,intake_glue}.rs`,
and `cmd_research.rs` / `cmd_research_writeback.rs`).

## Explicit Negative Invariants

- **`crates/domain/*` never performs I/O or spawns tasks:** No `std::fs`,
  `std::net`, `tokio`, `rmcp`, `notify`, `fs4`, or `clap` dependencies are
  permitted in any domain crate. Every domain crate must remain Miri-clean.
- **`tb-app` never depends on concrete adapters:** `tb-app` imports only
  `crates/domain/*`; concrete filesystem, journal, IPC, and MCP implementations
  enter strictly through port traits wired in `crates/bin/two-brain`.
- **Zero Python, LLM, or external web calls on the serving path:** Product Rust
  crates never invoke `python3`, and `scripts/check_layer_deps.py` forbids
  `crates/domain/*`, `tb-app`, `tb-ipc`, `tb-mcp`, `tb-fs-git`, `tb-journal`,
  and `tb-skills` from depending on `tb-llm` or `tb-web` (and forbids
  `tb-web <-> tb-llm` cross-coupling). Default builds compile zero TLS, LLM, or
  external-web client code; optional `--features gardener` (`garden`,
  `enrich llm`) and `--features research` (`research`) run strictly outside
  `2brain daemon` and `2brain mcp`. Offline tooling in `scripts/` and `tools/`
  drives the `2brain` binary, never the reverse.
- **No pathname-after-canonicalize TOCTOU:** Confined reads, mutations,
  onboarding (`init`), backups, and journal writes never validate a path and
  reopen it by string; they traverse open directory FDs with `O_NOFOLLOW` and
  verify `fstat` file types on the opened descriptor.
- **No silent write-gate or scope-isolation bypass:** Read-only MCP launches
  omit mutating tools from `tools/list`; historical Git reads
  (`tb_content(at_commit=...)`) never arm `ReadLedger` or emit `read_receipt`;
  revoked repositories under `--policy` are masked before graph, search,
  community, or claim aggregation so out-of-scope notes never leak as existence
  oracles.

## Concurrency & Storage Boundaries

- **Lock-free reads, serialized reloads:** `App` serves concurrent reads from
  an `ArcSwap<VaultSnapshot>` with structural sharing (`Arc<IndexedFile>`,
  CoW `Arc<PostingBlock>`). All snapshot reloads and swaps serialize behind
  `App::refresh_lock` so concurrent mutations and watcher events advance
  `Generation` monotonically without lost updates.
- **Bounded daemon runtime & isolated watcher:** `2brain daemon start` uses a
  bounded Tokio runtime (`worker_threads(2)`, `max_blocking_threads(32)`),
  while `spawn_watcher` runs incremental reloads on a dedicated `"2brain-watcher"`
  OS thread with an atomic overflow flag so long-polling `tb_watch` clients can
  never starve filesystem refreshes.
- **Interprocess coordination:** Cross-process safety relies on standard-library
  `std::fs::File::lock` / `lock_shared` / `try_lock` locks acquired on `O_NOFOLLOW`-verified regular files: `<member>/.2brain/engine/write.lock`
  for CAS + disk write + Git commit atomicity, `<ws>/.2brain/engine/runs/runs.lock`
  for `RunReceipt` persistence/pruning, and `<socket>.lock` before unlinking or
  binding any daemon Unix socket.
- **Generation-fenced caches & release admission:** Derived caches (topology,
  fragility, dedup, PPR, hybrid document vectors) verify
  `snapshot.generation == gen_before` inside their cache mutex before installing
  results, and `tb_context` verifies live-disk SHA-256 digests and runs a final
  `Generation` admission fence before returning fragments.
