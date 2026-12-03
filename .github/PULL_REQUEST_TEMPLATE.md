## Summary

<!-- Describe what this PR changes and why. -->

## Verification Checklist

- [ ] `just gate` passes locally (`rustfmt`, layer check, `clippy -D warnings`, `nextest`, `check_capabilities.py`, tooling selftests, `cargo deny`).
- [ ] Pure-domain changes pass `just miri <crate>` (`tb-contracts`, `tb-search`, `tb-cognition`, etc.).
- [ ] Unit / integration tests cover both happy paths and fail-closed edge cases.
- [ ] Docs and schemas are synchronized (`schema_cmd.rs`, `catalog.rs`, `tools/capabilities.json`, `CODING_STANDARDS.md`, `CHANGELOG.md` as applicable).
- [ ] Third-party dependencies (if any) comply with MIT-compatible `deny.toml`.

## AI Assistance Disclosure

<!-- If AI tools assisted with this PR, confirm you reviewed and understand every line, ran `just gate` locally, and include `Assisted-by: <tool/model>` in commits or below. -->
- AI-assisted: No / Yes (`Assisted-by: ...`)
