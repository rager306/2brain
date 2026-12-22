# Security Policy

## Supported Versions

Security fixes are backported to the active `0.10.x` release line:

| Version | Supported |
|---|---|
| `0.10.x` | Yes |
| `< 0.10.0` | No |

## Reporting a Vulnerability

**Do not open a public GitHub issue for security vulnerabilities.**

Report suspected vulnerabilities privately using **GitHub Private Vulnerability Reporting**:

- <https://github.com/rager306/2brain/security/advisories/new>

Please include:

1. Affected version (`2brain --version`) and OS/architecture.
2. Minimal reproduction steps or fixture vault layout.
3. Security impact (e.g., path/symlink escape, policy bypass, write-gate bypass, denial of service).
4. Any suggested remediation if known.

We aim to acknowledge new private reports within **72 hours** and coordinate disclosure once a fix is verified.

## Core Security Invariants

`2brain` enforces the following fail-closed boundaries (detailed in [`CODING_STANDARDS.md`](CODING_STANDARDS.md)):

- **Fail-closed write gate (`SEM-02`):** Read-only MCP mode omits mutating tools from `tools/list`. Mutations require `--allow-mutations`, a complete non-truncated `tb_content` read (stateful `ReadLedger` or stateless HMAC `read_receipt`), CAS SHA-256 verification, and optional `--require-risk-ack` HMAC tokens for high blast-radius operations.
- **Zero-TOCTOU directory-descriptor confinement:** Filesystem reads, writes, backups, onboarding (`2brain init`), and receipt journals resolve paths relative to open directory FDs using `rustix::fs::openat(..., O_NOFOLLOW)` + `fstat`, refusing symlinks and non-regular files fail-closed.
- **Local-only historical Git hydration:** `tb_content(at_commit=...)` pins a validated directory descriptor via `fchdir` and runs with `GIT_NO_LAZY_FETCH=1`, `GIT_ALLOW_PROTOCOL=""`, `GIT_TERMINAL_PROMPT=0`, `-c gc.auto=0`, and an `8 MiB` pre-allocation cap (`MAX_NOTE_BYTES`), never arming write state or touching remote transports.
- **Zero LLM or external network calls on the serving path:** Serving is 100% deterministic Rust. Optional Streamable HTTP binds loopback-only by default and enforces Bearer auth, `Host` allowlists, `Origin` checks, and bounded request timeouts.
- **Daemon isolation & tamper-evident auditing:** Unix-socket daemons acquire an exclusive `O_NOFOLLOW` lock before binding (`0700` run directory, `0600` socket) and support hash-chained JSONL audit logs (`--audit-log`).

## Verifying Release Artifacts

Official release tarballs, CycloneDX 1.5 SBOMs, and SHA-256 manifests published via GitHub Releases include Sigstore / SLSA build provenance attestations (`actions/attest-build-provenance`). Verify downloads before installing:

```bash
# Verify SLSA build provenance attestation with GitHub CLI
gh attestation verify 2brain-x86_64-unknown-linux-gnu.tar.gz --repo rager306/2brain

# Verify SHA-256 checksums
sha256sum -c SHA256SUMS.txt
```
