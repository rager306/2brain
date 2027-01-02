# ADR-0009: Crash-Safe Durable Outcome Registry (`2brain.outcome-registry/v1`)

- **Status:** Accepted (historical lineage record; implemented in `tb-journal`, `tb-app`, `tb-mcp`)
- **Date:** 2026-11-28
- **Scope:** `tb-journal`, `tb-app`, `tb-mcp`, `two-brain`

## 1. Context

Autonomous agents retrying timed-out or interrupted write RPCs (`tb_create_file`, `tb_write_file`, `tb_edit_file`, `tb_delete_file`, `tb_batch`) can duplicate mutations or misclassify post-effect failures as clean rejections if outcome state is kept only in process memory. `2brain` requires an opt-in, crash-safe, disk-backed outcome registry that preserves exact idempotent replay and fails closed on torn tails, format drift, or symlink tampering (normatively summarized in [`spec/03-mcp-2.0-skills-and-contracts.md`](../../spec/03-mcp-2.0-skills-and-contracts.md) §7).

## 2. Opt-In Format Fence & Canonical Request Binding (D2)

- **Format fence:** Enablement is gated by `<state_root>/outcomes/registry.version` containing exactly `2brain.outcome-registry/v1\n` (created via `2brain outcomes enable`). When absent, workspaces remain in legacy non-registered mode (`tb_mutation_outcome` returns `enabled: false, present: false, state: "unknown", replay: "absent"`). Any unrecognized fence version fails closed.
- **Canonical request identity:** Each caller-supplied `request_id` (exactly 32 lowercase hex characters) is bound once to the SHA-256 `RequestDigest` of canonical `(verb, workspace, arguments, preconditions)`. Reusing an existing `request_id` with a different digest fails closed with `conflict`.

## 3. Framed CRC-32 Journal, Transitions (D4) & Quota Usage Index

- **Per-request append-only journal:** Stored at `<root>/outcomes/<id[..2]>/<id>.journal` with magic header `2BOR` + little-endian version `1`. Each frame encodes `(kind: u8, payload_len: u32, payload_crc32: u32, payload)` with a `64 KiB` maximum payload cap; every append calls `sync_all`, and a torn or CRC-invalid tail refuses the file rather than truncating history.
- **D4 state transitions:** `OutcomeSession` / `FileOutcomeSession` enforces `allowed(from, to)` before appending:
  - `Reserved -> Prepared` before executing the mutation closure;
  - `Prepared -> Rejected` strictly on definite pre-effect failures (bounded UTF-8 reason `<= 4096` B);
  - `Prepared -> Committed` (plus optional terminal `Response` frame `<= 64 KiB` for bit-identical `replayed: true` retries) on success;
  - `Prepared -> Executing` on post-effect `OutcomeUnknown`, with forward-only `Executing -> Committed | Compensating -> Compensated`.
  - `Executing -> Rejected` is forbidden so post-effect failures never masquerade as clean rejections.
- **Derived O(1) quota usage index:** `usage.json` (`2brain.outcome-usage/v1`, IEEE CRC-32 over canonical `schema:records:bytes`) is published atomically (`create_new` unique temp -> `sync_all` -> `rename` -> `sync_dir`). Write-ahead `usage.dirty` is synced BEFORE creating/appending journals or tombstones and unlinked only AFTER `usage.json` is durable; journals and tombstones remain the sole source of truth.

## 4. Admission Quota & Tombstone Retention (D5)

- Default admission quota (`2brain.outcome-quota/v1` override in `quota.json`) caps new reservations at `100,000` live records and `256 MiB`.
- Existing `request_id`s remain observable and replayable under quota pressure: admission limits never evict active recovery evidence.
- Compacted terminal journals may leave compact `2brain.outcome-tombstone/v1` sidecars preserving `(digest, terminal_state)` for duplicate-request conflict detection.

## 5. Locking, Recovery & Pruning (G4)

- Exclusive workspace `registry.lock` (`std::fs::File::lock`) serializes mutations, startup recovery, compaction, pruning, and `usage.json` updates across threads and processes.
- Every service path (`registry.lock`, `usage.dirty`, `usage.json`) validates `symlink_metadata` as a regular file and never opens existing paths with `create(true).truncate(true)`.
- `prune_tombstones_to` scans ground truth on disk under `registry.lock` and unlinks `usage.json` before deleting tombstones, avoiding stale-cache over-pruning or `ENOSPC` deadlocks.
- Read-only diagnostics (such as `2brain doctor`) MUST inspect usage/drift without acquiring mutating locks or rebuilding `usage.json`.

## 6. Consequences

- **Positive:** Idempotent retries return bit-identical committed payloads, post-effect crashes remain explicitly unresolved (`outcome_unknown`) instead of silently re-executing or rejecting, and quota enforcement stays O(1) in the common path while self-healing after crashes.
- **Maintenance:** All mutation paths passing `request_id` must preserve D4 transition order and keep durable response envelopes (such as `tb_batch`) strictly below the `64 KiB` frame payload cap (see [`CODING_STANDARDS.md`](../../CODING_STANDARDS.md) Rules #43 & #58).
