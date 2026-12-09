---
title: Wave 46 Bounded SPARC Deep-Research Engine - Plan
type: feat
date: 2026-12-09
artifact_contract: ce-unified-plan/v1
product_contract_source: ce-plan-bootstrap
execution: code
---

# Wave 46 Bounded SPARC Deep-Research Engine - Plan

## Goal Capsule

- **Objective:** Enable vault operators and offline coding agents to execute bounded multi-angle research that exhausts local vault knowledge first, gathers external evidence under strict SSRF and DLP controls without blowing context budgets, preserves unresolved contradictions, and promotes grounded captures into Git-rehearsed vault notes while keeping the live serving path 100% deterministic, network-free, and LLM-free.
- **Means:** Introduce a pure-domain Miri-clean `crates/domain/tb-research` SPARC typestate engine paired with zero-I/O `tb-app` ports, a dedicated feature-gated `crates/adapters/tb-web` HTTPS adapter (`--features research`), and a `2brain research` offline CLI surface (KTD1, KTD2, KTD5).
- **Authority hierarchy:** `STRATEGY.md` and `docs/adr/ADR-0014-deep-research-and-aktualization-cascades.md` govern product positioning and serving-path isolation; `CODING_STANDARDS.md` (Rules #1–#52) and `scripts/check_layer_deps.py` govern safety and crate boundaries; Product Requirements (`R1`–`R14`) govern behavior; Key Technical Decisions (`KTD1`–`KTD8`) govern implementation mechanisms within those requirements.
- **Execution profile:** Single delivery unit (one coherent Wave 46 milestone landing on `main`) across six dependency-ordered units (`U1`–`U6`), verified across default, `--features research`, `--features gardener`, and `--all-features` matrices.
- **Stop conditions:** Stop and escalate if any requirement cannot be met without linking network or LLM dependencies into `2brain daemon`, `2brain mcp`, `tb-app`, or `crates/domain/*`; if `just miri tb-research` fails UB or determinism checks; or if `cargo deny --offline -L error` rejects a dependency license.
- **Ownership:** Implementing agent (`ce-work`) executes `U1`–`U6`, verifies all gates and CodeScene health, and lands the milestone; live `/usr/local/bin/2brain` swaps and `/root/vault` edits remain strictly outside this plan.

---

## Product Contract

### Summary

Wave 46 delivers a zero-I/O, Miri-clean 5-phase `SPARC` deep-research crate (`crates/domain/tb-research`), zero-I/O external search/fetch ports in `tb-app`, an SSRF- and DLP-hardened HTTPS adapter (`crates/adapters/tb-web`) gated behind `--features research`, and an offline `2brain research` CLI supporting both `--local-only` / fixture replay and live HTTPS research with dry-run staged previews by default and Git-worktree-rehearsed `--apply` writeback.

### Problem Frame

`2brain` currently runs investigations strictly through `tb-cognition::InvestigationSession`, which selects one local route at a time with no parallel branch planning, straggler cutoff, bounded summary compression, intermediate discourse gap checking, statistical early stopping, or controlled external retrieval. When agents face multi-angle questions that exceed the local vault, they either over-fetch into bloated contexts or bypass `2brain` altogether, dropping local-first recall, contradiction preservation, and `SpeculativeOverlay` writeback safety. Shipping bounded deep research strictly outside `daemon` and `mcp` closes this gap before Wave 47 trains adaptive routing on real episode trails.

### Key Decisions

- **Keep serving path (`daemon`, `mcp`, `crates/domain/*`) 100% network-free and LLM-free** (session-settled: user-approved — chosen over linking external search or LLM clients into the daemon so serving stays deterministic and keyless). Governs R1, R11, R12.
- **Ship Wave 46 (`tb-research`) ahead of Wave 47 Thompson bandit without neural weight mutation or distributed consensus** (session-settled: user-approved — chosen over early bandit routing or Raft/BFT coordination per `STRATEGY.md` and `ADR-0014`). Governs R2, R10.
- **Gate external research behind a dedicated `--features research` flag independent of `--features gardener`** (user-confirmed in scoping synthesis — chosen over bundling inside `--features gardener` so bounded research builds and runs without gardener LLM providers). Governs R11, R13.
- **Default `2brain research` to staged previews and dry-run `ProcedureSpec` plans, requiring explicit `--apply` with overlay and Git worktree rehearsal for live writes** (user-confirmed in scoping synthesis — chosen over direct vault writes to preserve zero-TOCTOU safety and reversible commits). Governs R8, R9.
- **Freeze `2brain mcp` tool catalog counts in Wave 46** (user-confirmed in scoping synthesis — chosen over exposing external research over MCP to keep the MCP server strictly network-free and preserve catalog parity). Governs R12.

### Requirements

**Domain Purity & SPARC Lifecycle**

- R1. `crates/domain/tb-research` MUST be `#![forbid(unsafe_code)]`, zero-I/O, deterministic under `just miri tb-research`, and verified as a domain crate by `scripts/check_layer_deps.py` with zero new non-MIT dependencies under `deny.toml`.
- R2. The SPARC state machine MUST enforce five ordered phases (`Specification -> Plan -> FanOut -> Refinement -> Completion`) such that illegal transitions — including scheduling external search before recording a `LocalRecallWitness`, running more than one `(M, C, E)` refinement pass, or promoting a synthesis note without non-empty `Support(s)` evidence pointers — are rejected fail-closed or unrepresentable at compile time.
- R3. Phase 1 (`Specification`) MUST validate at least 3 conjunctive acceptance criteria (`>= 3` ACs, each carrying deterministic phrase/quantity/exclusion checks) and execute mandatory local `2brain` recall (`wakeup`, `search`, `context`, `detect_gaps` including cluster gaps) before any external call, short-circuiting external fan-out (`0` external ops) when local recall already satisfies all ACs with zero unresolved contradictions and zero truncation.
- R4. Phase 2 (`Plan`) MUST compile `max_depth`, `max_breadth` (`2..=5` non-overlapping read-only tracks), per-branch operation cap (`8..=12` ops), total token/cost caps, and wall-clock straggler cutoff into a deterministic `ResearchPlan` and `ResearchBudget`.

**Parallel Compression, Refinement & Stopping**

- R5. Phase 3 (`FanOut`) MUST compress branch findings into bounded `ReTree` nodes (`<= 140` words per node plus canonical `^ev-<sha8>-p<NN>` passage anchors and `source_url` + `content_sha256` provenance), record timed-out or cancelled branches explicitly via straggler cutoff metadata rather than silently dropping them, and sanitize untrusted external text against `[[wikilink]]`, `^block-id`, HTML, and YAML frontmatter injection.
- R6. Phase 4 (`Refinement`) MUST evaluate the intermediate research graph via ephemeral InfraNodus `(M, C, E)` (`tb-cognition::optimize_reasoning`) without mutating `TypedLinkGraph` CSR edges, permit at most 1 targeted gap-filling pass, and preserve all unresolved conflicts side-by-side in a mandatory `## Unresolved & Conflicting Evidence` section.
- R7. Phase 4 (`EvidenceTree` e-process) MUST accumulate two-sided support and refutation evidence in log-space over canonically sorted, `(canonical_url, content_sha256)`-deduplicated observations, fail closed on invalid `alpha` or non-finite inputs, and refuse to certify `Sufficient` whenever unresolved contradictions exist or straggler cutoff / truncation left branches incomplete.

**Grounded Writeback & Experience Telemetry**

- R8. Phase 5 (`Completion`) MUST emit Evidence Plane capture drafts (`sources/` carrying `source_url`, `content_sha256`, `^block-id` anchors, and `scope`, content-addressed for idempotent reruns) and Synthesis Plane candidate notes (`knowledge/` requiring non-empty `Support(s)` links to Evidence Plane notes) compatible with the workspace `SchemaRegistry`, wrapped in a `2brain.procedure/v1` `ProcedureSpec` evaluated by zero-clone `SpeculativeOverlay`.
- R9. Default `2brain research` runs MUST write only to a confined stage directory (`.2brain/research-stage/<run-id>/`) via dirfd-relative `O_NOFOLLOW` atomic writes and emit a dry-run `ProcedureSpec`; live writes MUST require explicit `--apply`, a clean Git working tree (excluding `.2brain/engine`, `.2brain/gardener-stage`, `.2brain/research-stage`), isolated `git worktree` + `doctor --strict` rehearsal, `write.lock` CAS + rollback tag commit, and persisted `D10 RunReceipt`.
- R10. Phase 5 MUST emit optional `tb-cognition::experience::EpisodeObservation` JSONL records (`--emit-episodes`) via confined `O_NOFOLLOW` appends so Wave 47 can consume verified research trajectories.

**Hexagonal Isolation, Egress Security & CLI Parity**

- R11. External search and fetch MUST sit behind zero-I/O hexagonal port traits in `tb-app` (`impl Future + Send`, no `tokio`/`hyper` in `tb-app`) implemented by a feature-gated adapter (`crates/adapters/tb-web`, wired only in `two-brain` under `--features research`), while `2brain daemon`, `2brain mcp`, `tb-ipc`, and `tb-mcp` remain 100% free of `tb-web`, `tb-llm`, `hyper-rustls`, and `rustls`.
- R12. `2brain mcp` MUST retain exact existing catalog counts (`38` RO / `54` core / `16` cognitive / `1` ingest / `5` workflow) with zero new MCP tools added in Wave 46.
- R13. Outbound research queries MUST pass two-layer `tb-gardener::DlpEngine` protection (source-note taint filtering excluding `HardBlocked`/`LocalOnly` notes before outbound query derivation plus non-`Deserialize` fail-closed `ScreenedQuery` rejecting `HardBlocked`, `LocalOnly`, and `redact_count > 0` PII without URL/`[[...]]` entropy exemptions), and every outbound fetch MUST enforce HTTPS port `443` only, DNS-pinned `SocketAddr` SSRF validation (IPv6 `2000::/3` allowlist minus IANA special-use sub-blocks plus full IANA IPv4 special-use denylist, rejecting `%` zone IDs and any failing DNS record), outer timeout covering DNS+connect+TLS+HTTP, zero `3xx` redirects, `Accept-Encoding: identity` (rejecting compressed responses and binary `Content-Type`), streaming body cap (`<= 2 MiB`), strict RFC 3986 query percent-encoding, and header-only `RedactedSecret::from_file_nofollow` key loading (never in query strings).
- R14. `2brain research` MUST expose deterministic `--json` output registered in `2brain.cli-schema/v1` with strict Clap-to-schema bijection and `README.md`/`docs/llms.txt` default schema count parity across all feature combinations (`default`, `gardener`, `research`, `--all-features`), plus `--local-only` and `--fixtures <path>` offline modes requiring zero network sockets.

### Success Criteria

- `python3 scripts/check_layer_deps.py` passes with 17 workspace crates (`domain=8`, `app=1`, `adapters=7`, `bin=1`) and verifies `tb-web` and `tb-llm` remain absent from `tb-mcp`/`tb-ipc` and optional in `two-brain`.
- `just miri tb-research` passes with 0 UB and 0 nondeterministic float/order failures across all non-regex domain tests.
- `just gate`, `cargo test -p two-brain --features research`, `cargo clippy --workspace --all-targets --all-features --offline -- -D warnings`, `cargo test --workspace --all-features --offline`, and CodeScene `pre_commit_code_health_safeguard` all pass after the final edit.
- End-to-end CLI tests prove local-only short-circuit (`0` external ops), multi-branch fixture fan-out with straggler cutoff and conflict preservation, SSRF/DLP fail-closed denial, staged dry-run preview, and Git-worktree-rehearsed `--apply` producing a verified `RunReceipt`.

### Acceptance Examples

- AE1. **Mandatory local-recall short-circuit** (Covers R2, R3)
  - **Given:** A vault containing notes that already satisfy all 3 conjunctive acceptance criteria with zero contradictions.
  - **When:** `2brain research <ws> --criteria <file> --fixtures <file> --json` runs.
  - **Then:** Phase 1 records `LocalRecallWitness`, external fan-out executes `0` external ops, and the run completes with `stopped_reason = "local_sufficient"`.
- AE2. **Straggler cutoff blocks false sufficiency** (Covers R5, R7)
  - **Given:** A 3-branch research plan where 2 branches return high-support passages crossing `1/alpha` and branch 3 hits the straggler timeout.
  - **When:** Phase 4 evaluates the `EvidenceTree` e-process.
  - **Then:** Branch 3 is recorded as `straggler_cutoff`, sufficiency remains `unknown` (never `sufficient`), and the partial coverage flag is surfaced in the JSON report and Markdown synthesis.
- AE3. **Unresolved contradiction preservation & duplicate anti-inflation** (Covers R6, R7)
  - **Given:** Two branches fetching the same mirrored URL/SHA-256 supporting claim X, plus a third branch fetching an authoritative source refuting X.
  - **When:** Phase 4 deduplicates observations and evaluates two-sided `(E_t^+, E_t^-)`.
  - **Then:** Duplicate `(canonical_url, content_sha256)` contributes only once, sufficiency refuses `sufficient` (`conflicted`), and the emitted synthesis includes both poles under `## Unresolved & Conflicting Evidence`.
- AE4. **DLP & SSRF fail-closed egress boundaries** (Covers R11, R13)
  - **Given:** A local vault note containing a Tier-1 secret token that surfaces as a blind-spot term, or a search result pointing to `http://127.0.0.1`, `https://169.254.169.254/latest`, `https://[::ffff:127.0.0.1]/`, or a `302` redirect.
  - **When:** Phase 2/4 prepares outbound queries or `tb-web` fetches the result URL.
  - **Then:** Outbound cloud queries carrying Tier-1/Tier-2 vault terms are refused before socket creation, and non-HTTPS, private/mapped-IP, or `3xx` targets fail closed with typed policy errors.
- AE5. **Rehearsed `--apply` vs default staged dry-run** (Covers R8, R9, R10)
  - **Given:** A clean Git workspace with valid schemas and a fixture research run emitting 2 Evidence notes and 1 Synthesis note citing both via `[[...]]`.
  - **When:** Run first without `--apply`, then with `--apply --emit-episodes <jsonl>`.
  - **Then:** The default run leaves tracked workspace files untouched and writes staged drafts plus a `dry_run: true` `ProcedureSpec` under `.2brain/research-stage/`; `--apply` passes `SpeculativeOverlay` + detached `git worktree` `doctor --strict`, commits atomically with a rollback tag, persists a `RunReceipt`, and appends valid `EpisodeObservation` JSONL.

### Scope Boundaries

**In scope:** `crates/domain/tb-research`, `crates/app/tb-app/src/research_port.rs` and writeback planner, `crates/adapters/tb-web`, shared `crates/bin/two-brain/src/rehearsal.rs`, feature-gated `2brain research` CLI + `CLI_SCHEMAS` + feature-matrix `tests/schema_cli.rs`, `scripts/check_layer_deps.py`, `tools/capabilities.json`, and architecture/standards docs (`ARCHITECTURE.md`, `CODING_STANDARDS.md`, `CHANGELOG.md`, `ADR-0014`).

**Considered and not built (non-goals):**
- **Interactive HTTP streaming or SSE progress output for `2brain research`:** Not built because Wave 46 targets deterministic single-shot JSON/stage outputs for agents and CI; revisit only if human interactive terminal runs exceed minutes.
- **Full headless browser rendering (Chromium/JS execution) inside `tb-web`:** Not built because Wave 46 keeps a single pure-Rust MIT binary with zero browser binaries; revisit only if static HTML extraction proves insufficient on primary docs.
- **Per-host distributed rate-limit persistence across processes:** Not built because single-coordinator runs are bounded to `2..=5` branches and `8..=12` ops/branch; in-run concurrency and per-request timeouts bound load without cross-process state.

#### Deferred to Follow-Up Work

- Wave 47 pure-Rust Miri-clean `Beta(α, β)` Thompson sampling bandit cascade consuming persisted `RunReceipt` and `EpisodeObservation` trails.
- Operator-authorized `/usr/local/bin/2brain` release swap and live `/root/vault` migration.
- Retirement of legacy Python scripts (`scripts/enrich_llm.py`, `scripts/extract_error_fixes.py`, `tools/extract_transcript_corrections.py`) from `Justfile`/`ci.yml`/`tools/capabilities.json`.

---

## Planning Contract

### Key Technical Decisions

- KTD1. **Dedicated pure-domain `crates/domain/tb-research` with compile-time SPARC typestates** — Create a separate `#![forbid(unsafe_code)]`, zero-I/O domain crate depending only on `tb-contracts`, `tb-syntax`, `tb-graph`, `tb-cognition`, `serde`, `serde_json`, `sha2`, and `thiserror`. Separating research from `tb-cognition` keeps topology analytics lean while making illegal SPARC transitions unrepresentable in the type system (R1, R2).
- KTD2. **Dedicated feature-gated `crates/adapters/tb-web` crate isolated from `tb-llm` and `tb-mcp`** (session-settled: user-approved — chosen over extending `tb-llm` or wiring into `daemon`/`mcp` so untrusted public-web SSRF hardening stays cleanly decoupled from operator-configured LLM clients). `scripts/check_layer_deps.py` permits TLS crates (`rustls`, `hyper-rustls`, `tokio-rustls`, `webpki-roots`) strictly in `{"tb-llm", "tb-web"}`, forbids `tb-web <-> tb-llm` cross-dependencies and `tb-web` in all other adapters/app/domain, and verifies both `tb-llm` and `tb-web` stay `optional = true` and excluded from `two-brain`'s `features["default"]` (R11, R12, R13).
- KTD3. **DNS-pinned `SocketAddr` TLS connector with IPv6 `2000::/3` allowlist & strict port/header bounds** — Rather than calling `hyper_util`'s unpinned `HttpConnector` (TOCTOU window), `tb-web` wraps DNS resolution (`tokio::net::lookup_host`), TCP dial to the exact validated `SocketAddr`, `tokio-rustls` TLS 1.2/1.3 handshake (`ring` + `webpki-roots`), and `hyper::client::conn::http1` request/response inside a single outer `tokio::time::timeout`. Validation rejects non-HTTPS, non-`443` fetch ports, `@`/`?`/`#`/control chars on `--search-endpoint`, `%` IPv6 zone IDs, 0 DNS addresses, or ANY IP failing the IPv6 `2000::/3`-minus-IANA-special-use allowlist / full IANA IPv4 special-use denylist; enforces 3-way `validated host == SNI == Host` binding, `http1::Builder` `max_buf_size(64 KiB)` + `max_headers(100)`, zero `3xx` redirects, `Accept-Encoding: identity` (rejecting non-`identity` `Content-Encoding` and binary `Content-Type`), fast `Content-Length` pre-check, and a `2 MiB` streaming body cap (R13).
- KTD4. **Two-layer DLP query screening via `dep:tb-gardener` under `--features research`** — Enable `dep:tb-gardener` in `two-brain`'s `research` feature (`research = ["dep:tb-research", "dep:tb-web", "dep:tb-gardener"]`) while keeping pure-domain `tb-research` free of heavy `regex-automata` compile overhead under Miri by exposing an injectable `QueryScreener` trait and non-`Deserialize` `ScreenedQuery` wrapper (with no public unchecked constructor). Before outbound `BranchPlan` or `optimize_reasoning` blind-spot extraction, every local vault note is classified with `DlpEngine::classify(loc.path, raw_text)` so `HardBlocked` and path-classified `LocalOnly` notes never supply outbound query terms (while still satisfying local ACs in Phase 1 / `--local-only`); outbound query strings are then screened fail-closed without URL/`[[...]]` entropy exemptions, rejecting `HardBlocked`, `LocalOnly`, `redact_count > 0` PII, and high-entropy short tokens (`min_len = 16`) (R1, R13).
- KTD5. **Conjunctive `ResearchSpec` (`>= 3` ACs) wrapping `tb-cognition::CriterionSpec` + two-sided canonical log-space `EvidenceTree` e-process** — Because `CriterionSpec` uses disjunctive OR-alternatives, `ResearchSpec` enforces `criteria.len() >= 3` where every criterion must hold (each delegating phrase/quantity/exclusion evaluation to `tb_cognition::evaluate_criterion`). `EvidenceTree` deduplicates passages by `(canonical_url, content_sha256)`, sorts observations canonically by `(phase, branch_id, step_seq, content_sha256)`, accumulates bounded per-observation log e-values (`ln_e_support`, `ln_e_refute`) with `-0.0 -> +0.0` canonicalization, and refuses `Sufficient` whenever `refute` crosses its alert threshold, conflicts remain unresolved, or any branch suffered straggler cutoff / truncation (R3, R5, R6, R7).
- KTD6. **Full-surface untrusted-content sanitizer, strict slug grammar, & registry-aware Evidence/Synthesis emission** — Pure-domain `tb-research::retree` and `writeback.rs` decode HTML entities BEFORE stripping HTML/scripts/styles and defanging `[[`/`]]`, `^block-id`, and `` ``` ``/`~~~` code fences across BOTH body prose and every untrusted frontmatter scalar (`title`, `description`, `source_url`, `query`), validate `source_url` syntax inside pure-domain `writeback.rs` (so `--fixtures` cannot bypass `tb-web`), enforce `<= 140`-word `ReTree` summaries, JSON-quote all frontmatter scalars per Rule #41, enforce strict single-segment `[a-z0-9-]` (`1..=64` chars, zero `/`/`.`/leading `-`) on `<slug>` and `<run-id>`, verify full SHA-256 parity before skipping an existing `sources/<slug>-<sha8>.md` (failing closed on 8-hex collision mismatch or existing `knowledge/<slug>.md`), and inspect `VaultSnapshot.registry` so emitted notes pass `SpeculativeOverlay` and `doctor --strict` on any vault schema (R5, R8).
- KTD7. **Shared `Result`-returning `git worktree` rehearsal module with create-only support & `AE15` postcondition verification** — Extract `crates/bin/two-brain/src/garden/rehearsal.rs` into `crates/bin/two-brain/src/rehearsal.rs` gated by `#[cfg(any(feature = "gardener", feature = "research"))]`, updating all callers (`garden/{mod,intake,intake_glue,moc}.rs`), returning `Result<_, String>` instead of `std::process::exit(1)`, parameterizing caller labels/commit messages/rollback tag prefixes, adding a create-only `rehearse_and_apply_creates` entry point (`Locator::new` + `check_absent_rel_nofollow` under `write.lock`), excluding `.2brain/research-stage` in `check_git_clean_excluding_stage`, and independently evaluating every emitted `ProcedureSpec` `Postcondition` against live disk + reloaded snapshot before persisting `RunReceipt` (escalating post-commit receipt failures to `OutcomeUnknown` naming `receipt_sha256` per Rule #46) (R9).
- KTD8. **Feature-matrix-aware `CLI_SCHEMAS` bijection & typed error discipline** — Keep `Command::Research` and its `CLI_SCHEMAS` entry gated by `#[cfg(feature = "research")]`, generalize `tests/schema_cli.rs` count arithmetic across `(cfg!(feature = "gardener"), cfg!(feature = "research"))` so `README.md`/`docs/llms.txt` `"all 40 JSON"` parity holds under default, `gardener`, `research`, and `--all-features`, and enforce typed `Result`/`?` error propagation with zero `.unwrap()`/`.expect()`/unchecked indexing in runtime/parser paths `(pack: rust-workspace-harness, no-unwrap-or-expect-in-production-paths.md)` (R14).

### High-Level Technical Design

#### Hexagonal Crate & Egress Isolation Topology

```mermaid
flowchart TB
  subgraph Serving["Default Serving Binary (0 network, 0 LLM)"]
    Daemon["2brain daemon / tb-ipc"]
    Mcp["2brain mcp / tb-mcp (catalog frozen)"]
  end

  subgraph OfflineResearch["Optional CLI (--features research, default OFF)"]
    Cli["2brain research CLI + shared rehearsal.rs"]
    Web["crates/adapters/tb-web (DNS-pinned HTTPS + SSRF deny)"]
    Fix["FixtureResearchPort (offline JSON replay)"]
    Dlp["tb-gardener::DlpEngine (ScreenedQuery)"]
  end

  subgraph App["crates/app/tb-app (0 I/O, 0 tokio, 0 hyper)"]
    Port["research_port::{ResearchSearchPort, ResearchFetchPort}"]
    Overlay["SpeculativeOverlay + ProcedureSpec + RunReceipt"]
  end

  subgraph Domain["crates/domain/* (0 I/O, Miri-clean)"]
    Res["tb-research (#![forbid(unsafe_code)])"]
    Cog["tb-cognition (CriterionSpec, optimize_reasoning, experience)"]
  end

  Daemon --> App
  Mcp --> App
  Cli --> Dlp
  Cli --> Web
  Cli --> Fix
  Cli --> App
  Web --> Port
  Fix --> Port
  App --> Res
  Res --> Cog
```

#### SPARC 5-Phase Typestate Machine

```mermaid
stateDiagram-v2
  [*] --> Specified : validate >= 3 conjunctive ACs
  Specified --> Recalled : record LocalRecallWitness (wakeup+search+context+gaps)
  Recalled --> Finalized : local ACs met & 0 conflicts & !truncated (0 external ops)
  Recalled --> Planned : compile ResearchPlan (2..=5 branches, 8..=12 ops, budgets)
  Planned --> FannedOut : ingest BranchOutcomes + StragglerCutoff into ReTree (<=140 words)
  FannedOut --> Refined : optimize_reasoning (M,C,E) + at most 1 DLP-screened gap pass
  Refined --> Evaluated : canonical log-space two-sided EvidenceTree e-process
  Evaluated --> Finalized : Evidence + Synthesis drafts + ProcedureSpec + EpisodeObservation
  Finalized --> [*]
```

### Output Structure

```text
crates/
├── domain/
│   └── tb-research/
│       ├── Cargo.toml
│       └── src/
│           ├── lib.rs              # #![forbid(unsafe_code)], public exports
│           ├── spec.rs             # ResearchSpec (>=3 ACs), ResearchBudget, ResearchPlan
│           ├── sparc.rs            # Compile-time SPARC 5-phase typestate FSM
│           ├── retree.rs           # <=140-word ReTree compression + untrusted content sanitizer
│           ├── evidence.rs         # Canonical two-sided log-space EvidenceTree e-process + conflicts
│           ├── writeback.rs        # Evidence/Synthesis Markdown emitter + Support(s) verification
│           └── tests.rs            # Unit + determinism + Miri-clean suite
├── app/tb-app/src/
│   ├── research_port.rs            # Zero-I/O ResearchSearchPort, ResearchFetchPort, ScreenedQuery
│   └── research.rs                 # Local recall assembly, ProcedureSpec/Overlay builder, EpisodeObservation
├── adapters/
│   └── tb-web/
│       ├── Cargo.toml
│       └── src/
│           ├── lib.rs              # #![forbid(unsafe_code)], public exports
│           ├── ssrf.rs             # Exhaustive IPv4/IPv6/mapped-IP validator + URL canonicalizer
│           ├── connector.rs        # DNS-pinned SocketAddr + rustls SNI TLS client (no redirects, <=2 MiB)
│           ├── search.rs           # Generic HTTPS JSON search client + RedactedSecret header auth
│           ├── fixture.rs          # Deterministic offline FixtureResearchPort
│           └── tests.rs            # SSRF, redirect, cap, parser, and loopback-mock tests
└── bin/two-brain/src/
    ├── rehearsal.rs                # Shared Result-returning git worktree rehearsal (gardener + research)
    └── cmd_research.rs             # Feature-gated `2brain research` CLI orchestrator (JoinSet + cutoff)
```

### System-Wide Impact

- **Layer & CI enforcement:** `scripts/check_layer_deps.py` expands from 15 to 17 crates (`domain=8`, `adapters=7`) and enforces optional-only wiring of `tb-web`/`tb-llm` in `two-brain`. `two-brain/src/main.rs` updates `2brain info` crate count (`17 crates, 1 binary`) and advertises `"research"` in `features` under `#[cfg(feature = "research")]`.
- **Feature-matrix parity:** `two-brain` now has 4 relevant feature builds (`default`, `--features gardener`, `--features research`, `--all-features`). `rehearsal.rs` extraction prevents `--features research` (without `gardener`) compile breaks, and `tests/schema_cli.rs` verifies schema bijection across every matrix cell.
- **macOS portability:** `crates/adapters/tb-web` and `cmd_research.rs` use only portable `tokio`, `hyper`, `rustls`, and existing `rustix` helpers (`O_NOFOLLOW`/`fstat`), preserving `.github/workflows/ci.yml`'s `macos-latest` check.
- **CodeScene maintainability:** Every new module stays cohesive, under `400`–`600` LoC, with functions `<= 4` arguments and low cyclomatic complexity so `pre_commit_code_health_safeguard` passes with zero degraded files.

### Risks & Dependencies

| Risk | Severity | Mitigation |
|---|---|---|
| DNS-rebinding TOCTOU bypassing SSRF IP check | Critical | Resolve DNS once and dial the exact validated `SocketAddr` with hostname SNI inside `tb-web::connector` (KTD3); never call unpinned `HttpConnector`. |
| Vault secrets leaking into cloud search queries from Phase 1/4 blind spots | Critical | Enforce `ScreenedQuery` construction exclusively through `tb-gardener::DlpEngine` before any `ResearchSearchPort` call (KTD4); reject `HardBlocked` and `LocalOnly`. |
| Untrusted web text injecting broken `[[links]]`, forged `^block-id`s, or malformed YAML | Critical | Run pure-domain `tb-research::retree` sanitizer + Rule #41 JSON-quoted YAML frontmatter before emitting Evidence notes, gated by `SpeculativeOverlay` and `doctor --strict` (KTD6). |
| Miri nondeterminism in e-process float math or slow `regex-automata` under Miri | High | Keep `tb-research` free of `regex-automata`, sort observations canonically before log-space accumulation, canonicalize `-0.0 -> +0.0`, and hash discrete states rather than transcendental float bits (KTD1, KTD5). |
| CI `--all-features` breakage in `tests/schema_cli.rs` or `--features research` missing `rehearsal` | High | Update `tests/schema_cli.rs` count arithmetic for both feature flags and extract `rehearsal.rs` behind `any(feature = "gardener", feature = "research")` (KTD7, KTD8). |
| New third-party crates breaking offline `cargo deny` | Medium | Reuse ONLY crates already pinned in `Cargo.lock`, promoting locked `tokio-rustls = "0.26"`, `webpki-roots = "1"`, and `rustls-pki-types = "1"` into root `[workspace.dependencies]` alongside `hyper`/`rustls`/`tokio`/`rustix` — zero new external downloads or `Cargo.lock` additions needed! |

---

## Implementation Units

### U1. Workspace Registration, Layer Guard Hardening, & Shared Worktree Rehearsal Extraction

- **Goal:** Register `tb-research` and `tb-web` in the workspace, harden `scripts/check_layer_deps.py` to enforce adapter and optional-feature isolation, and extract `git worktree` rehearsal out of `garden/` so both `--features gardener` and `--features research` share one `Result`-returning rehearsal gate.
- **Requirements:** R1, R9, R11, R12.
- **Dependencies:** None.
- **Files:**
  - Modify: `Cargo.toml`, `scripts/check_layer_deps.py`, `crates/bin/two-brain/Cargo.toml`, `crates/bin/two-brain/src/main.rs`, `crates/bin/two-brain/src/garden/mod.rs`, `crates/bin/two-brain/src/garden/intake.rs`, `crates/bin/two-brain/src/garden/intake_glue.rs`, `crates/bin/two-brain/src/garden/moc.rs`
  - Create: `crates/domain/tb-research/Cargo.toml`, `crates/domain/tb-research/src/lib.rs`, `crates/adapters/tb-web/Cargo.toml`, `crates/adapters/tb-web/src/lib.rs`, `crates/bin/two-brain/src/rehearsal.rs`
  - Delete (moved): `crates/bin/two-brain/src/garden/rehearsal.rs`
- **Approach:**
  1. Add `crates/domain/tb-research` (`#![forbid(unsafe_code)]`, pure domain deps only) and `crates/adapters/tb-web` (`#![forbid(unsafe_code)]`, promoting already-locked `tokio-rustls = "0.26"`, `webpki-roots = "1"`, `rustls-pki-types = "1"` to `[workspace.dependencies]` and enabling `hyper` `"client"`/`"http1"` + `hyper-util` `"tokio"` in `tb-web/Cargo.toml`) to root `Cargo.toml`.
  2. Update `scripts/check_layer_deps.py` to add `"tb-research"` to `DOMAIN_CRATES`, `"tb-web"` to `ADAPTER_CRATES`, permit TLS crates (`rustls`, `hyper-rustls`, `tokio-rustls`, `webpki-roots`) strictly in `{"tb-llm", "tb-web"}`, forbid `tb-web <-> tb-llm` cross-dependencies and `"tb-web"` in all other adapters/app/domain, and assert `"tb-llm"` and `"tb-web"` remain `optional: true` and excluded from `two-brain`'s `features["default"]` (KTD2).
  3. Add `research = ["dep:tb-research", "dep:tb-web", "dep:tb-gardener"]` in `crates/bin/two-brain/Cargo.toml` (mirroring optional `tb-graph`, leaving `default = []` untouched) and update `run_info_command` in `main.rs` to report `17 crates, 1 binary` and `"research"` when enabled.
  4. Move `garden/rehearsal.rs` to `crates/bin/two-brain/src/rehearsal.rs` gated by `#[cfg(any(feature = "gardener", feature = "research"))]`, update `garden/{mod,intake,intake_glue,moc}.rs` imports (`crate::rehearsal`), convert internal `std::process::exit(1)` calls to `Result<_, String>` `(pack: rust-workspace-harness, no-unwrap-or-expect-in-production-paths.md)`, parameterize caller labels/commit messages/rollback tag prefixes, add `rehearse_and_apply_creates` for brand-new notes (`check_absent_rel_nofollow` under `write.lock`), and add `:!.2brain/research-stage` exclusions alongside `:!.2brain/gardener-stage` and `:!.2brain/engine` (KTD7).
- **Patterns to follow:** `crates/domain/tb-gardener/Cargo.toml`, `crates/adapters/tb-llm/Cargo.toml`, `crates/bin/two-brain/src/garden/rehearsal.rs`.
- **Test scenarios:**
  - `python3 scripts/check_layer_deps.py` passes with `17 crates verified (domain=8, app=1, adapters=7, bin=1)` and rejects any simulated non-optional `tb-web` or `tb-mcp -> tb-web` edge.
  - Existing gardener rehearsal integration tests (`gardener_cli.rs`) continue passing unchanged after migrating to shared `rehearsal.rs`.
  - Compiling `two-brain` under default features, `--features research` alone (without `gardener`), `--features gardener` alone, and `--all-features` all succeed cleanly.
- **Verification:** Layer check script exits `0`, `cargo check -p two-brain` passes across all 4 feature combinations, and existing gardener CLI tests pass without regression.

### U2. Pure-Domain `tb-research` Core: SPARC Typestate FSM, Mandatory Local Recall, & Bounded Planning

- **Goal:** Implement Phases 1 and 2 of the pure-domain SPARC state machine in `tb-research`: conjunctive `>= 3` acceptance criteria validation, mandatory `LocalRecallWitness` gating with local-sufficiency short-circuit, and deterministic `2..=5` branch / `8..=12` op budget planning.
- **Requirements:** R1, R2, R3, R4.
- **Dependencies:** U1.
- **Files:**
  - Create: `crates/domain/tb-research/src/spec.rs`, `crates/domain/tb-research/src/sparc.rs`, `crates/domain/tb-research/src/tests.rs`
  - Modify: `crates/domain/tb-research/src/lib.rs`
- **Approach:**
  1. In `spec.rs`, define `ResearchSpec`, `ResearchCriterion` (wrapping `tb_cognition::CriterionSpec` with `MIN_ACCEPTANCE_CRITERIA = 3`), `ResearchBudget` (extending `InvestigationBudget` with `max_depth`, `max_breadth` in `2..=5`, `per_branch_ops` in `8..=12`, `max_tokens`, `max_cost_microusd`, `wall_clock_ms`, `straggler_cutoff_ms`), `BranchPlan` (disjoint read-only tracks with deterministic `route_fingerprint` IDs), and `ScreenedQuery` (private constructor requiring a `QueryScreener` pass, KTD4/KTD5).
  2. In `sparc.rs`, model the 5 phases as explicit typestate structs (`SparcInit -> SparcSpecified -> SparcRecalled -> SparcPlanned -> SparcFannedOut -> SparcRefined -> SparcEvaluated -> SparcFinalized`) with fail-closed validation and zero `.unwrap()`/`.expect()` in production paths `(pack: rust-workspace-harness, no-unwrap-or-expect-in-production-paths.md)`.
  3. Require `LocalRecallWitness` (bound to snapshot `Generation`, optional `scope_repo`, local fragment summaries, gap findings, and content-bound SHA-256 digest) before entering `SparcPlanned`; expose `short_circuit_if_local_sufficient` when all `>= 3` conjunctive criteria pass with `bundle_truncated = false` and zero contradictions (AE1).
  4. Partition unmet criteria + local gap prompts into `2..=5` non-overlapping deterministic `BranchPlan`s sorted canonically by `(branch_id, query)` with checked saturating budget reservation.
- **Execution note:** Implement domain state-machine transitions test-first and verify under `just miri tb-research` `(pack: rust-workspace-harness, minimal-rust-verification-ladder.md)`.
- **Patterns to follow:** `crates/domain/tb-cognition/src/investigation.rs`, `crates/domain/tb-cognition/src/criterion.rs`, `crates/domain/tb-gardener/src/dlp.rs`.
- **Test scenarios:**
  - Happy path: valid 3-AC `ResearchSpec` + `LocalRecallWitness` with unmet ACs compiles a deterministic 3-branch `ResearchPlan` within `2..=5` breadth and `8..=12` per-branch op bounds.
  - Covers AE1: `LocalRecallWitness` satisfying all 3 conjunctive criteria with zero contradictions and `bundle_truncated = false` short-circuits directly to completion with `0` external ops.
  - Edge cases: `ResearchSpec` with `< 3` criteria, duplicate criterion IDs, `max_breadth = 1` or `6`, `per_branch_ops = 7` or `13`, `alpha` outside `(0.0, 1.0)`, or non-finite numbers fail closed with typed `ResearchError`.
  - Truncation honesty: local recall matching all phrases when `bundle_truncated = true` does NOT short-circuit and proceeds to planning.
  - Determinism: shuffled criterion/gap inputs produce identical branch IDs, plans, and SHA-256 digests; passes `just miri tb-research`.
- **Verification:** `cargo test -p tb-research` and `just miri tb-research` pass with zero warnings and zero UB.

### U3. Pure-Domain `tb-research` Engine: `ReTree` Sanitization, 1-Pass `(M, C, E)` Refinement, & `EvidenceTree` e-process

- **Goal:** Implement Phases 3 and 4 of `tb-research`: bounded `ReTree` (`<= 140`-word) summarization and untrusted-content sanitization, explicit straggler cutoff recording, single-pass ephemeral InfraNodus `(M, C, E)` refinement, canonical two-sided log-space `EvidenceTree` e-process stopping, and mandatory conflict preservation.
- **Requirements:** R1, R2, R5, R6, R7.
- **Dependencies:** U2.
- **Files:**
  - Create: `crates/domain/tb-research/src/retree.rs`, `crates/domain/tb-research/src/evidence.rs`, `crates/domain/tb-research/src/writeback.rs`
  - Modify: `crates/domain/tb-research/src/sparc.rs`, `crates/domain/tb-research/src/lib.rs`, `crates/domain/tb-research/src/tests.rs`
- **Approach:**
  1. In `retree.rs`, implement deterministic HTML/script/style stripping and prose sanitization (defanging raw `[[` / `]]`, stripping forged `^block-id` tokens, normalizing whitespace, truncating strictly to `<= 140` words on UTF-8 word boundaries, and stamping canonical `^ev-<sha8>-p<NN>` anchors + `content_sha256` provenance, KTD6).
  2. In `sparc.rs`, ingest `Vec<BranchOutcome>` (including `BranchStatus::{Completed, StragglerCutoff, Failed}`) into `ReTree` nodes while preserving `incomplete_branches` count; run `tb_cognition::optimize_reasoning` over local recall sources vs. concatenated `ReTree` summaries and allow at most **1** targeted gap-filling pass (typestate flag `refinement_passes <= 1`, rejecting any second pass fail-closed).
  3. In `evidence.rs`, deduplicate passages by `(canonical_url, content_sha256)`, sort observations canonically by `(phase, branch_id, step_seq, content_sha256)`, compute calibrated bounded per-observation likelihood ratios (`e_support`, `e_refute`) in log-space (`ln_e_support`, `ln_e_refute`, canonicalizing `-0.0 -> +0.0`), evaluate anytime-valid stopping (`ln_e_support >= -ln(alpha)` AND all conjunctive ACs satisfied), and refuse `Sufficient` whenever `refute` triggers, explicit conflicts exist, or `incomplete_branches > 0 || any_truncated` (KTD5).
  4. In `writeback.rs`, render Evidence Plane Markdown captures (`sources/<slug>-<sha8>.md`) and Synthesis Plane Markdown notes (`knowledge/<slug>.md`) with JSON-quoted YAML frontmatter (Rule #41), mandatory `## Unresolved & Conflicting Evidence` section whenever conflicts exist (never silently resolved), verified non-empty `Support(s)` wikilinks on every synthesis note, and registry-aware type selection (KTD6).
- **Execution note:** Keep `tb-research` zero-regex and test deterministic order-invariance and adversarial sanitization inputs directly under `just miri tb-research` `(pack: rust-workspace-harness, minimal-rust-verification-ladder.md)`.
- **Patterns to follow:** `crates/domain/tb-cognition/src/reasoning.rs`, `crates/domain/tb-cognition/src/actualization.rs`, `crates/domain/tb-cognition/src/discourse.rs`, `crates/app/tb-app/src/ingest.rs`.
- **Test scenarios:**
  - Happy path: 3 branches yield distinct sources satisfying all 3 ACs with high `ln_e_support` and 0 conflicts -> `EvidenceTree` certifies `Sufficient` and emits schema-valid Evidence + Synthesis notes with `Support(s)` links.
  - Covers AE2: straggler cutoff on 1 of 3 branches records `incomplete_branches = 1` and forces verdict `Unknown` even when the 2 finished branches exceed `1/alpha`.
  - Covers AE3: duplicate `(canonical_url, content_sha256)` across two branches is deduplicated to a single e-value update; opposing refutation evidence sets verdict `Conflicted` and populates `## Unresolved & Conflicting Evidence` with both poles.
  - Sanitization & bounds: fetched HTML containing `<script>`, `[[broken-link]]`, `^forged-id`, `---` YAML delimiters, `\u{2028}`, and 400 words produces a `<= 140`-word `ReTree` node with zero raw wikilinks, zero forged block IDs, and round-trip-valid `tb_syntax::parse_document` output.
  - Single refinement cap: attempting a second `(M, C, E)` refinement pass fails closed; parallel branch arrival permutations produce bit-identical log e-values and rendered Markdown under Miri.
- **Verification:** `cargo test -p tb-research`, `just miri tb-research`, and `cargo clippy -p tb-research --all-targets -- -D warnings` all pass cleanly.

### U4. Hexagonal `tb-app::research_port` & Grounded Writeback Procedure/Episode Compiler

- **Goal:** Define zero-I/O async external search/fetch port traits in `tb-app` and wire application-level local recall assembly, `SpeculativeOverlay` validation, `ProcedureSpec` compilation, and `EpisodeObservation` generation.
- **Requirements:** R3, R8, R9, R10, R11.
- **Dependencies:** U2, U3.
- **Files:**
  - Create: `crates/app/tb-app/src/research_port.rs`, `crates/app/tb-app/src/research.rs`
  - Modify: `crates/app/tb-app/Cargo.toml`, `crates/app/tb-app/src/lib.rs`, `crates/app/tb-app/src/analytics.rs`
- **Approach:**
  1. Add `tb-research = { workspace = true }` to `crates/app/tb-app/Cargo.toml` (pure domain dep only; `tb-app` stays 100% free of `tokio`, `hyper`, `rustls`, and `tb-web`, R11; `two-brain` keeps `tb-research` optional for direct CLI imports just like `tb-graph`).
  2. In `crates/app/tb-app/src/analytics.rs`, add `pub repo_filter: Option<&'a str>` to `DetectGapsOptions` (filtering `snap.files`/`doc_digests` by repo and passing `repo_filter` into `tb_cognition::detect_cluster_gaps`) so `detect_gaps_full` obeys Rule #18 isolation without leaking cross-repo gaps.
  3. In `crates/app/tb-app/src/research_port.rs`, mirror `llm_port.rs` with native RPITIT traits `ResearchSearchPort` (`search(&self, req: &SearchPortRequest) -> impl Future<Output = Result<SearchPortResponse, ResearchPortError>> + Send`) and `ResearchFetchPort` (`fetch(&self, req: &FetchPortRequest) -> impl Future<Output = Result<FetchPortResponse, ResearchPortError>> + Send`), requiring a `ScreenedQuery` DTO on every search request and typed error classes (`PolicyViolation`, `SsrfBlocked`, `Timeout`, `NonRetryableHttp`, `RetryableHttp`, `Transport`, `Parse`).
  4. In `crates/app/tb-app/src/research.rs`, implement:
     - `collect_local_recall_witness(&App<W>, &ResearchSpec, repo_filter)` running `wakeup_scoped`, `search_with_options`, `context_with_options`, and `detect_gaps_full` (with `include_cluster_gaps: true` and `repo_filter`) under Rule #18 repo isolation to build a generation-bound `LocalRecallWitness` carrying source `(Locator, raw_text)` metadata for two-layer DLP taint filtering (KTD4).
     - `build_research_writeback_plan(&VaultSnapshot, &FinalizedResearch, &WritebackOptions)` inspecting `snap.registry`, checking full SHA-256 parity on existing `sources/<slug>-<sha8>.md` (skipping identical captures, failing closed on 8-hex collision mismatch or existing `knowledge/<slug>.md`, KTD6), running `evaluate_overlay` (failing closed on `newly_broken_links_total > 0` or `net_schema_errors_delta > 0`), and emitting a `2brain.procedure/v1` `ProcedureSpec` (`required_grants: vec!["mutations".to_owned()]`, `dry_run: true`, target-repo scoped) with `FileExists`, `Sha256Matches`, `ZeroDiagnostics`, and `LinkResolves` postconditions.
     - `build_research_episode_observation(&FinalizedResearch, task_id, family)` emitting a validated `tb_cognition::EpisodeObservation` for Wave 47 telemetry.
  5. Immediately run `cargo check --workspace` after modifying `tb-app` exports `(pack: rust-workspace-harness, crate-scoped-cargo-iteration.md)`.
- **Patterns to follow:** `crates/app/tb-app/src/llm_port.rs`, `crates/app/tb-app/src/actualize.rs`, `crates/app/tb-app/src/overlay.rs`.
- **Test scenarios:**
  - Local recall honors Rule #18 `repo_filter` so notes in revoked/other repos never enter `LocalRecallWitness`.
  - Writeback planner produces a clean `ProcedureSpec` passing `evaluate_overlay` (`newly_broken_links_total == 0`, `net_schema_errors_delta == 0`) on vaults both with and without custom `source`/`insight` `*.type.yaml` definitions.
  - Idempotent rerun: when `sources/<slug>-<sha8>.md` already exists in `VaultSnapshot` with matching SHA-256, planner skips duplicate `CreateFile` while preserving Synthesis `[[...]]` support links.
  - Invalid/missing target repo or read-only `dependency` repo fails closed before emitting write steps.
- **Verification:** `cargo test -p tb-app research` and `cargo check --workspace` pass; `scripts/check_layer_deps.py` confirms zero network/adapter deps in `tb-app`.

### U5. Feature-Gated SSRF-Hardened `crates/adapters/tb-web` Adapter & Offline Fixture Replay Port

- **Goal:** Implement the pure-Rust HTTPS search/fetch adapter in `crates/adapters/tb-web` with DNS-pinned SSRF protection, no-redirect/no-compression-bomb guards, secret hygiene, and a deterministic `FixtureResearchPort` for offline CI and replay testing.
- **Requirements:** R11, R13, R14.
- **Dependencies:** U1, U4.
- **Files:**
  - Create: `crates/adapters/tb-web/src/ssrf.rs`, `crates/adapters/tb-web/src/connector.rs`, `crates/adapters/tb-web/src/search.rs`, `crates/adapters/tb-web/src/fixture.rs`, `crates/adapters/tb-web/src/tests.rs`
  - Modify: `crates/adapters/tb-web/src/lib.rs`, `crates/adapters/tb-web/Cargo.toml`
- **Approach:**
  1. In `ssrf.rs`, implement URL validation & canonicalization (HTTPS port `443` only for fetches, rejecting `@` userinfo, `%` IPv6 zone IDs, control chars, and `@`/`?`/`#` on `--search-endpoint`) plus `is_globally_routable_ip(IpAddr)` implementing the IPv6 `2000::/3` allowlist minus IANA special-use sub-blocks and full IANA IPv4 special-use denylist (KTD3).
  2. In `connector.rs`, build a DNS-pinned HTTPS client wrapped in one outer `tokio::time::timeout` covering `tokio::net::lookup_host` -> reject if 0 addresses or ANY resolved IP fails `is_globally_routable_ip` -> `tokio::net::TcpStream::connect(pinned_addr)` -> `tokio-rustls` TLS 1.2/1.3 handshake (`ring` + `webpki-roots`) with original hostname SNI -> `hyper::client::conn::http1::Builder` (`max_buf_size(64 KiB)`, `max_headers(100)`) enforcing 3-way `validated host == SNI == Host`, sending `Accept-Encoding: identity` and bounded `User-Agent`, refusing all `3xx` redirects, fast-rejecting `Content-Length > 2 MiB`, non-`identity` `Content-Encoding`, and binary `Content-Type`s, and streaming up to `MAX_FETCH_BYTES = 2 * 1024 * 1024` (aborting on overflow). Support an explicit `#[cfg(test)]` loopback override strictly for in-process mock HTTP tests (mirroring `tb-llm::egress::CloudEndpoint::from_test_http`).
  3. In `search.rs`, define `tb-web`'s own `RedactedSecret::from_file_nofollow` (mirroring `tb-llm::egress` without depending on `tb-llm`, KTD2), implement strict RFC 3986 percent-encoding for `ScreenedQuery`, unconditionally forbid API secrets in query strings (header auth only, scrubbed from error messages), and implement `HttpsSearchClient` (`ResearchSearchPort`, supporting SearXNG `results[]` and Brave `web.results[]` JSON) plus `HttpsFetchClient` (`ResearchFetchPort`).
  4. In `fixture.rs`, implement `FixtureResearchPort` implementing both `ResearchSearchPort` and `ResearchFetchPort` from a validated JSON fixture file (including simulated per-branch latency/timeout injection for deterministic straggler-cutoff testing with zero sockets).
- **Patterns to follow:** `crates/adapters/tb-llm/src/http_client.rs`, `crates/adapters/tb-llm/src/egress.rs`.
- **Test scenarios:**
  - Covers AE4 (SSRF matrix): `http://example.com`, `https://user:pass@example.com`, `https://127.0.0.1/`, `https://10.0.0.1/`, `https://169.254.169.254/latest/meta-data/`, `https://100.64.0.1/`, `https://[::1]/`, `https://[fc00::1]/`, `https://[fe80::1]/`, `https://[::ffff:127.0.0.1]/`, and `https://[::ffff:169.254.169.254]/` all fail closed with `ResearchPortError::SsrfBlocked` before any TCP connect.
  - Mock HTTP server tests: `302 Found` redirect fails closed (`PolicyViolation`); body exceeding `max_fetch_bytes` fails closed; request exceeding timeout fails with `Timeout`; `Accept-Encoding: identity` header is asserted on incoming mock requests; secret header values are scrubbed from HTTP 403/500 error strings.
  - Search parser tests: parses both SearXNG (`results[]`) and Brave (`web.results[]`) JSON payloads cleanly and rejects malformed/non-JSON payloads with `ResearchPortError::Parse` (zero `.unwrap()`).
  - Fixture port test: deterministic offline search, fetch, and simulated straggler timeout without opening any network socket.
- **Verification:** `cargo test -p tb-web` and `cargo clippy -p tb-web --all-targets -- -D warnings` pass with zero warnings.

### U6. Feature-Gated `2brain research` CLI, Schema Matrix Bijection, Capabilities, & Docs

- **Goal:** Wire `2brain research` into `two-brain` under `--features research`, enforce DLP query screening, parallel `JoinSet` fan-out with straggler cutoff, confined stage-dir preview, rehearsed `--apply` writeback, `CLI_SCHEMAS` bijection across all 4 feature builds, and repository documentation updates.
- **Requirements:** R3, R4, R5, R6, R7, R8, R9, R10, R12, R13, R14.
- **Dependencies:** U1, U4, U5.
- **Files:**
  - Create: `crates/bin/two-brain/src/cmd_research.rs`, `crates/bin/two-brain/tests/research_cli.rs`
  - Modify: `crates/bin/two-brain/src/main.rs`, `crates/bin/two-brain/src/schema_cmd.rs`, `crates/bin/two-brain/tests/schema_cli.rs`, `crates/bin/two-brain/src/guide.rs`, `tools/capabilities.json`, `ARCHITECTURE.md`, `CODING_STANDARDS.md`, `CHANGELOG.md`, `docs/adr/ADR-0014-deep-research-and-aktualization-cascades.md`
- **Approach:**
  1. In `cmd_research.rs` (`#[cfg(feature = "research")]`), implement `2brain research <workspace>` supporting `--query`, `--criteria <json-file>` (loaded via `read_regular_file_to_string_nofollow`), `--repo`, `--local-only`, `--fixtures <json-file>`, `--search-endpoint <https-url>`, `--search-key-file <path>`, `--max-depth`, `--max-breadth`, `--branch-budget`, `--alpha`, `--timeout-ms`, `--straggler-cutoff-ms`, `--stage-dir`, `--apply`, `--emit-episodes <jsonl>`, `--evidence-type`, `--synthesis-type`, and `--json`.
  2. Enforce fail-closed preflight (exit `2`) before workspace or network I/O; enforce two-layer DLP (KTD4): classify local recall notes with `tb_gardener::DlpEngine::classify(loc.path, raw_text)` so `HardBlocked`/`LocalOnly` notes never supply outbound query or blind-spot terms, and screen every outbound query (Phase 2 plan + Phase 4 gap-fill pass) through `ScreenedQuery` rejecting `HardBlocked`, `LocalOnly`, `redact_count > 0` PII, and high-entropy short tokens before invoking `ResearchSearchPort` (AE4).
  3. Execute Phase 3 parallel branches (`2..=5`) via `tokio::task::JoinSet` + bounded concurrency + `tokio::time::timeout(straggler_cutoff_ms)` feeding canonical `BranchOutcome`s into `tb-research`, then run Phase 4 `(M, C, E)` refinement (`<= 1` pass) and `EvidenceTree` e-process.
  4. On `--apply`, run `check_git_clean_excluding_stage` and `RunReceiptStore::check_ready()` BEFORE writing staged files so a custom `--stage-dir` cannot dirty or mask the working tree; by default write staged Evidence/Synthesis drafts and `procedure.json` (`dry_run: true`, `required_grants: ["mutations"]`) strictly inside the `O_NOFOLLOW`-confined stage directory; on `--apply`, run `SpeculativeOverlay`, shared `rehearsal.rs::rehearse_and_apply_creates` detached `git worktree` + `doctor --strict`, `write.lock` absence/CAS + rollback-tag commit, independently verify every emitted `Postcondition` against live disk + reloaded snapshot (`AE15`), and persist `D10 RunReceipt` (surfacing `OutcomeUnknown` naming `receipt_sha256` on post-commit receipt error per Rule #46) + optional `EpisodeObservation` JSONL (AE5).
  5. Register `research` (`2brain.research/v1`) in `schema_cmd.rs` behind `#[cfg(feature = "research")]`, generalize `tests/schema_cli.rs` across the exact 4-cell count table (`default=40`, `research=41`, `gardener=47`, `--all-features=48`, subtracting `7 * usize::from(cfg!(feature = "gardener")) + usize::from(cfg!(feature = "research"))` for `README.md`/`docs/llms.txt` `"all 40 JSON"` parity) plus live `assert_matches_schema(&by_cmd["research"], ...)` (KTD8), add a truthful capability entry in `tools/capabilities.json`, and update `ARCHITECTURE.md`, `CODING_STANDARDS.md` (Rule #53), `CHANGELOG.md`, `guide.rs` (referencing CLI `2brain research` only, NEVER a nonexistent `tb_research` MCP identifier so `main_tests.rs:360` stays green), and `ADR-0014`.
- **Execution note:** Prove full Intent -> Registration -> Runtime Wiring -> Live CLI E2E coverage across all 5 Acceptance Examples `(pack: agy-harness-discipline, verify-e2e-wiring-before-claiming-done.md)`.
- **Patterns to follow:** `crates/bin/two-brain/src/garden/intake.rs`, `crates/bin/two-brain/src/garden/hygiene_apply.rs`, `crates/bin/two-brain/src/garden/intake_glue.rs`, `crates/bin/two-brain/tests/gardener_cli.rs`.
- **Test scenarios:**
  - Covers AE1: `2brain research <ws> --criteria ... --fixtures ... --json` on a vault already satisfying all 3 ACs exits `0` with `external_ops == 0` and `stopped_reason == "local_sufficient"`.
  - Covers AE2: 3-branch fixture run with 1 branch exceeding `--straggler-cutoff-ms` records `straggler_cutoff`, `sufficiency == "unknown"`, and valid `2brain.research/v1` JSON matching `2brain schema research`.
  - Covers AE3: duplicate mirrored source + contradicting source emits `sufficiency == "conflicted"` and writes `## Unresolved & Conflicting Evidence` in the staged synthesis note.
  - Covers AE4: local vault note containing a Tier-1 secret blocks cloud query egress (`dlp_blocked > 0`); live `--search-endpoint http://127.0.0.1` fails closed with exit `2` and zero sockets opened.
  - Covers AE5: default run leaves tracked Git tree untouched and populates `.2brain/research-stage/`; `--apply --emit-episodes <jsonl>` rehearses in detached worktree, commits atomically, persists a verified `RunReceipt` visible to `2brain procedure history`, and appends valid `EpisodeObservation` JSONL; `--apply` on a dirty worktree or read-only `dependency` repo fails closed with exit `2`.
  - Feature-matrix & MCP parity: `tests/schema_cli.rs` passes under default, `--features research`, `--features gardener`, and `--all-features`; `tb-mcp` catalog counts remain unchanged (`38` RO / `54` core / `16` cognitive / `1` ingest / `5` workflow).
- **Verification:** `cargo test -p two-brain --features research --test research_cli`, `cargo test -p two-brain --all-features --test schema_cli`, `just gate`, and `tools/check_capabilities.py` all pass.

---

## Verification Contract

| Gate / Check | Command | Scope & Exit Criterion |
|---|---|---|
| Hexagonal layer boundaries | `python3 scripts/check_layer_deps.py` | Exit `0`: `17 crates verified (domain=8, app=1, adapters=7, bin=1)`, zero `tb-web`/`tb-llm`/`rustls` in `tb-mcp`/`tb-ipc`/`tb-app`/domain, optional-only in `two-brain`. |
| Pure-domain UB & determinism | `just miri tb-research` | Exit `0`: `0` failed, `0` UB across SPARC FSM, `ReTree` sanitizer, and canonical `EvidenceTree` e-process. |
| Standalone `research` feature build | `cargo clippy -p two-brain --features research --all-targets --offline -- -D warnings && cargo nextest run -p two-brain --features research --offline` | Exit `0`: proves `--features research` builds and passes tests WITHOUT `--features gardener`. |
| Full `--all-features` lint & tests | `cargo clippy --workspace --all-targets --all-features --offline -- -D warnings && cargo nextest run --workspace --all-features --offline` | Exit `0`: `0` warnings, `0` failed, `0` skipped, including `schema_cli` matrix parity. |
| Tier-1 workspace gate | `just gate` | Exit `0`: `fmt --check`, `check_layer_deps.py`, default `clippy -D warnings`, default `nextest --workspace`, `check_capabilities.py`, both Python `--selftest`s, `cargo deny --offline -L error` `(pack: rust-workspace-harness, quiet-cargo-deny-and-bounded-test-output.md)`. |
| CodeScene quality gate | `pre_commit_code_health_safeguard` | `quality_gates == "passed"`, `0` degraded files across all added/modified Rust files. |

---

## Definition of Done

- All six units (`U1`–`U6`) implemented and wired end-to-end with zero dead-end, commented-out, or abandoned experimental code left in the working tree.
- `crates/domain/tb-research` carries `#![forbid(unsafe_code)]`, `0` I/O, and passes `just miri tb-research`.
- `scripts/check_layer_deps.py` passes with 17 crates and proves `2brain daemon` and `2brain mcp` remain 100% network-free and LLM-free with unchanged MCP catalog counts.
- All five Acceptance Examples (`AE1`–`AE5`) are covered by live automated tests in `crates/domain/tb-research`, `crates/adapters/tb-web`, `crates/app/tb-app`, and `crates/bin/two-brain/tests/research_cli.rs`.
- All Verification Contract commands (`check_layer_deps.py`, `just miri tb-research`, `--features research`, `--all-features`, `just gate`, and CodeScene `pre_commit_code_health_safeguard`) pass AFTER the final edit.
- Documentation (`ARCHITECTURE.md`, `CODING_STANDARDS.md`, `CHANGELOG.md`, `docs/adr/ADR-0014-deep-research-and-aktualization-cascades.md`, `tools/capabilities.json`) accurately reflects the shipped Wave 46 state.
