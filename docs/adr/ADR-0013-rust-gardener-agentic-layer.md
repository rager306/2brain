# ADR-0013: Rust-Only Agentic Gardener Layer (`--features gardener`, Sans-IO Core & Thin `tb-llm` Adapter)

- **Status:** Implemented (Wave 43, MVP-1)
- **Date:** 2026-12-07
- **Scope:** `crates/domain/tb-gardener`, `crates/adapters/tb-llm`, `crates/app/tb-app`, `crates/bin/two-brain`, `scripts/check_layer_deps.py`

## Context & Measurements

`2brain` (`v0.8.2`) already ships pure zero-I/O InfraNodus-grade structural analytics (`tb-cognition`), fail-closed write gates (`SEM-02`, `2brain.procedure/v1`, `evaluate_overlay`), crash-safe journaling (`tb-journal`), and offline `enrich`/`ingest` commands inside a single MIT Rust binary (`/usr/local/bin/2brain` at `15 MB` with zero external C libraries: `ldd` links only `libc`, `libm`, and `libgcc_s`).

However, LLM note curation, log extraction, and backlog triage still rely on external Python scripts (`scripts/enrich_llm.py`, `scripts/extract_error_fixes.py`, `tools/extract_transcript_corrections.py`, plus ad-hoc batch runners). Continuing to grow a Python orchestration zoo undermines single-binary deployment, duplicates YAML/link hygiene logic, and lacks compile-time egress/DLP enforcement.

Inspection of `Cargo.lock`, `deny.toml`, and the host Cargo cache establishes the exact dependency baseline:

- **Zero-bloat HTTP/DLP primitives already in `Cargo.lock`:** `hyper 1.13.0`, `hyper-util 0.1.21`, `http 1.5.0`, `http-body-util 0.1.5`, `aho-corasick 1.1.5`, and `regex-automata 0.4.19`.
- **`deny.toml`-compliant pure-Rust TLS already cached locally:** `hyper-rustls 0.27.10` (`Apache-2.0 OR ISC OR MIT`), `rustls 0.23.46` (`Apache-2.0 OR ISC OR MIT`), `rustls-webpki 0.103.17` (`ISC`), `webpki-roots 1.0.12` (`CDLA-Permissive-2.0`), and `ring 0.17.14` (`Apache-2.0 AND ISC`).
- **Single-binary feature flag vs. separate binary:** Extracting a separate `2brain-gardener` binary would duplicate roughly 90% of the dependency graph (~32 MB combined across two binaries, 2× `lto = "thin"` release linking, dual SBOM/rollback artifacts, and version-drift risk). Gating gardener capabilities behind `--features gardener` (default OFF, mirroring `--features hybrid-rerank`) keeps the default `2brain` serving binary completely free of TLS/LLM dependencies while adding only ~2–3 MB of pure-Rust TLS when enabled, with zero OpenSSL.

## Decision

1. **Single-Binary Feature-Gated Packaging (`--features gardener`, Default OFF):**
   - Expose `2brain garden <dlp|intake|hygiene>` and `2brain enrich llm` in `crates/bin/two-brain` behind `--features gardener`.
   - Default builds (`cargo build --release -p two-brain --bin 2brain`) compile zero TLS or external LLM client code.
   - Production OS privilege separation uses two `systemd` units pointing to one binary: a keyless, network-denied `2brain-engine.service` (`daemon`/`mcp`) and a scheduled `2brain-gardener.timer` receiving API credentials via `LoadCredential=`.

2. **Strict Hexagonal & Compile-Time DLP Boundaries (Enforced by `scripts/check_layer_deps.py`):**
   - **`crates/domain/tb-gardener` (`0` I/O, Miri-clean, always compiled):**
     - Deterministic local DLP scanner (`aho-corasick` + `regex-automata` + Shannon entropy) emitting typestate egress classes: `ClassifiedNote::{HardBlocked, LocalOnly(LocalPayload), CloudEligible(CloudPayload)}`.
     - Sans-IO intake/hygiene state machine (inspired by `nachalnik`: `Scan -> Dlp -> StageA -> StageB -> StageC -> RehearseOverlay -> PlanApply / HoldQueue`).
     - InfraNodus cognitive-state router (`Biased`, `Focused`, `Diversified`, `Dispersed` derived from `tb_cognition::TopologyReport`) and content-hash staleness checks (OpenWiki pattern).
     - Surprise/novelty & feedback-weighted decay scoring (MindGardener `effective_half_life`, scoped strictly to volatile note types without deleting records).
     - Frontmatter YAML scalar sanitizer (preserving `type: claim` `target`/`evidence` and quoting colons) and `superseded`-MOC link remapper.
   - **`crates/app/tb-app` (`0` I/O):** Defines minimal port traits (`LlmDecisionPort`, `LlmGenerationPort`) with zero network dependencies.
   - **`crates/adapters/tb-llm` (optional dependency wired ONLY into `two-brain` under `feature = "gardener"`):**
     - Thin (~400–600 LoC) typed HTTP/TLS adapter built on `hyper 1` + `hyper-rustls 0.27` (`ring` + `webpki-roots`), supporting OpenAI `/v1/decisions`, `/v1/batches`, `/v1/responses`, Anthropic `/v1/messages`, and loopback (`127.0.0.1` / `[::1]`) OpenAI-compatible local servers (`llama-server`, `vLLM`, `Ollama`, `Flide`).
     - **Compile-time egress invariant:** cloud endpoints accept ONLY `CloudPayload`; `LocalPayload` routes ONLY to validated loopback URIs; `HardBlocked` has no serializable transport representation.
   - **Layer guards:** `scripts/check_layer_deps.py` forbids `crates/domain/*`, `tb-app`, `tb-ipc`, and `tb-mcp` from depending on `tb-llm`. `2brain daemon` and `2brain mcp` remain 100% LLM-free (`<1 ms` reads).

3. **Four-Tier Cost Cascade & Fail-Closed Application (Three-Plane Vault Model):**
   - **Three-Plane Separation (`NoeVera`):** preserve strict separation between the **Evidence Plane** (`inbox/`, immutable source notes with `^block-id` anchors), **Synthesis Plane** (`knowledge/` typed claims/insights/MOCs with non-empty support links), and **Agent Memory Plane** (`.2brain/engine/` tasks, receipts, checkpoints, and review decisions).
   - **Four-Tier Cascade (`ruFlo` ADR-026 / ADR-143 pattern — cheapest-first):**
     - **Tier 0 (`$0`, `<1 ms` deterministic Rust):** DLP classification, `diff_source_hashes` staleness, `tb-cognition` topology/claims/fragility/mentions/dedup, and frontmatter/MOC sanitization.
     - **Tier 1 (Decision model via `/v1/decisions` or loopback):** semantic DLP, surprise/novelty gating, routing (`KEEP_VERBATIM` vs. `NORMALIZE/TRANSLATE` vs. `MERGE` vs. `HOLD`), MOC selection, and calibrated Stage C fact-preservation verification.
     - **Tier 2 (Writer model via OpenAI Batch `-50%` or loopback):** invoked only when translation, normalization, or delta merge synthesis is required (`KARMA` schema alignment).
     - **Tier 3 (Deep Research, specified in `ADR-0014`):** bounded parallel evidence-tree expansion only on structural/knowledge gaps.
   - **Fail-closed mutation gate:** every planned batch runs `evaluate_overlay`, isolated `git worktree` rehearsal, `2brain doctor --strict`, and `2brain.procedure/v1` postconditions before live apply with a Git rollback tag (`pre-<step>`) and targeted manifest commit. Ambiguous, low-score, `merge`, conflicting, and `status: superseded` candidates route to `tb-govern` (`HOLD`) instead of silent overwrite; upstream source changes trigger `ReTree`-style dependent-note staleness flags rather than silent deletion.

4. **Rejected Alternatives:**
   - **Separate `2brain-gardener` binary:** rejected due to ~90% crate duplication, 2× LTO release link cost, and dual release/rollback management; revisit only if heavy C++/CUDA/ONNX runtime inference (`llama-cpp-2`, `mistralrs`) is embedded directly in-process.
   - **Heavy Rust agent frameworks (`rig-core`, `swiftide`, `adk-rust`, `graph-flow`):** rejected due to `rmcp` version skew (`swiftide` pins `2.2` vs. workspace `3.9`), duplicate memory/tool layers, and unnecessary transitive dependencies (`sqlx`/Postgres, browsers, etc.).
   - **Disqualified supporting crates:** `kingfisher-rules 3.3.0` (`CC-BY-SA-4.0` violates `deny.toml`), `ollama-rs 0.3.7` (`non-standard` license on crates.io), and `gix` (unnecessary binary/API churn over existing `git` CLI invocation in `tb-fs-git`).

## Phased Delivery Plan

- **MVP-1 (Intake, DLP, LLM Adapter & Enrich Replacement):**
  1. Add `crates/domain/tb-gardener` (DLP + typestate + intake state machine + YAML sanitizer + MOC remapper + Miri/unit tests).
  2. Add port traits in `tb-app` and `crates/adapters/tb-llm` (`hyper 1` + `hyper-rustls`, OpenAI `/v1/decisions`, `/v1/batches`, `/v1/responses`, loopback, Anthropic) + update `scripts/check_layer_deps.py`.
  3. Wire `--features gardener` into `crates/bin/two-brain` exposing `2brain garden dlp`, `2brain garden hygiene`, `2brain garden intake` (with `git worktree` rehearsal + `doctor --strict` + commit), and `2brain enrich llm`.
- **MVP-2 & MVP-3 Trajectory (`ADR-0014`):** Multi-layer InfraNodus actualization (`(M, C, E)` top-4 BC entropy, triad `insightClusters`, cross-layer `compare_with`, `ReTree` dependency invalidation) and SPARC + `EvidenceTree` / `ReTree` bounded Deep Research with Thompson Sampling routing are specified in [`ADR-0014`](ADR-0014-deep-research-and-aktualization-cascades.md).

## Verification Gates

- `just miri tb-gardener` — zero UB in pure-domain DLP/state-machine logic.
- `python3 scripts/check_layer_deps.py` — verifies domain/app/MCP/IPC isolation from `tb-llm`.
- `cargo deny --offline -L error check licenses bans sources` — validates pure-Rust TLS/DLP dependencies offline against `deny.toml`.
- `just gate` (both default and `--features gardener`) — formatting, workspace `clippy -D warnings`, `nextest --workspace`, and capability checks pass.
- Dedicated unit tests verifying compile-time/runtime DLP invariants (`HardBlocked` unsendable, `LocalOnly` rejects non-loopback endpoints).

## Implementation & Verification (Wave 43)

- **Shipped modules:** [`crates/domain/tb-gardener`](../../crates/domain/tb-gardener/src/lib.rs) (`#![forbid(unsafe_code)]`, 0 I/O), [`crates/app/tb-app/src/llm_port.rs`](../../crates/app/tb-app/src/llm_port.rs), [`crates/adapters/tb-llm`](../../crates/adapters/tb-llm/src/lib.rs) (`hyper-rustls` + `ring` + `webpki-roots`, zero OpenSSL), and `--features gardener` handlers in [`crates/bin/two-brain/src/garden/mod.rs`](../../crates/bin/two-brain/src/garden/mod.rs) (`dlp_hygiene.rs`, `providers.rs`, `rehearsal.rs`, `moc.rs`, `intake.rs`) and [`crates/bin/two-brain/src/enrich_llm.rs`](../../crates/bin/two-brain/src/enrich_llm.rs).
- **Live `/root/vault` rehearsal & enrichment:** `garden dlp` classified `1,610` notes (`237` `HardBlocked`, `64` `LocalOnly`, `1,309` `CloudEligible`); `garden hygiene` reported `Grade A` (`92.78`, `diversified`, `Q=0.499`); `garden intake --dry-run --limit 5` promoted `3`, held `1` (`no_local_provider`), and hard-blocked `1`; `enrich llm` (`gpt-4.1-mini`) generated `60` entries (`55,117` tokens) and applied commit `2ede171` (rollback tag `pre-wave43-enrich-2026-12-08`) after detached worktree `doctor --strict` rehearsal (`passed=12, warned=1, errored=0`, matching baseline).

### Wave 43.5 Addendum — Multi-Judge Multimodal Wiring, 3 FSM Modes & Live 50-Note Calibration

- **Implemented extensions:**
  - Explicit `--mode pure-fsm | fsm-judge | fsm-judge-llm` execution in `tb_gardener::fsm` (`StageRole::{Generate, Gate}`, `min_confidence` floor, `RunManifest` ledger, `$0` `check_note_substance` + MinHash pre-filters, and `$0` Stage C `audit_response_bias` coverage gate).
  - Pure-Rust RFC 4648 base64 (`tb_llm::base64`), `SystemOneClient` (`POST /v1/systemone` for SubQ Snap `1.3`, Liquid `d1`, OpenRouter, and local loopback engines; object-shaped `{"mediaType", "base64"}` images, rejecting non-image/HTTPS attachments fail-closed), and `GeminiDecisionsClient` (`POST /v1beta/decisions` with `x-goog-api-key`, multimodal `text`/`image`/`document`/`audio`/`video`, and `modality_usage` breakdown).
  - Fail-closed multimodal DLP (`DlpPolicy::admit_media`, default `allow_multimodal_cloud_egress: false`), non-destructive `checkpoint.jsonl` / `hold.jsonl` merging with `2brain garden resume` & `garden review`, cross-family gray-zone `Agreement Gate` (`judge_secondary`), `R12` 16-hex negative-memory matching, and `2brain garden bench-judges`.
- **Live 50-Note Multi-Judge Benchmark (`/root/2brain/tools/judgement/labelled.json`, `threshold=0.70`, `concurrency=4`, `2026-12-08`, `0` errors across all 4 judges):**

| Judge (`spec`) | Input Tok | Cost (USD) | p50 / p95 Latency | Duplicate F1 / κ / ECE | Stale Acc / κ / ECE | Type Acc / κ |
| --- | ---: | ---: | ---: | --- | --- | --- |
| `gemini:gemini-decision-1` | 47,261 | \$0.00473 | 180.1 ms / 216.0 ms | **1.000 / 1.000** / 0.048 | 0.818 / 0.000 / **0.101** | **0.980 / 0.977** |
| `subq:subq-snap-1.3` | 44,296 | \$0.00177 | 198.1 ms / 224.3 ms | 0.933 / 0.921 / **0.035** | 0.805 / **0.388** / 0.217 | 0.920 / 0.907 |
| `liquid:d1` | 44,202 | **\$0.00088** | 315.2 ms / 20,262.5 ms | 0.800 / 0.788 / 0.112 | 0.788 / 0.101 / 0.131 | **0.980 / 0.977** |
| `openai:gpt-6-luna` | 57,486 | \$0.00575 | 378.0 ms / 1,682.1 ms | 0.545 / 0.501 / 0.102 | 0.372 / -0.016 / 0.565 | 0.940 / 0.930 |

- **Cross-family `Agreement Gate` (`subq` primary + `gemini` secondary):** resolved 1/1 gray-zone `duplicate` case cleanly, achieving **100.0% accuracy (49/49 decided)**.
- **Multimodal DLP & Live Smoke Probe (`sample.png` & `sample.pdf`):** default execution without `--allow-multimodal-cloud-egress` exited `2` (`multimodal_cloud_egress_disabled_by_policy`); with opt-in, `gemini:gemini-decision-1` returned `status: ok` on both PNG (`1,188` tok, `242.8 ms`, `modality_usage: text=99, image=1089`) and PDF (`670` tok, `330.0 ms`, `modality_usage: text=141, image=529`), while `subq:subq-snap-1.3` returned `status: ok` on PNG (`159` tok, `204.8 ms`) and refused PDF fail-closed before HTTP (`0.07 ms`).
