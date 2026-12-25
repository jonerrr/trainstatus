---
name: backend-testing
description: Use when adding, changing, reviewing, or running tests for the Train Status Rust backend.
---

# Backend testing

Read [backend/TESTING.md](../../../backend/TESTING.md) for the authoritative placement, assertion and execution policy. Inspect `backend/mise.toml` for current commands before running tests.

Identify the production contract and inspect coverage under its owner. Keep private algorithms in the owner's `src/**/tests/` module; never expose private functions merely to test them externally. Public correctness tests belong in `tests/suite.rs` (`tests/suite/<domain>/`); the opt-in crash/HTTP smoke lives in `tests/smoke.rs`; release-mode measurements live in `benches/bench.rs` (`benches/workloads/`). Register nested modules explicitly. All backend targets share one compilation graph with no Cargo feature gates.

Choose the smallest sufficient test. For timestamp or linkage bugs, exercise the affected persistence boundary with fixed inputs and assert stored and published values, not just successful ingestion. Keep historical selection, live membership and HTTP dispatch under their respective owners.

Use committed captures, fixed historical timestamps and explicit service dates. Tests must work without external services, provider credentials or a runtime tile extract. Construct fresh local stores in isolated temporary directories via `tests/support/`; never share or delete a development or production data directory.

When asked for source parity, compare applicable contracts rather than copying NJT tests. Preserve source-specific OBA enrichment, exact-pattern/remap rules, and subway segment/consist behavior. Output contracts can share matched normalized input setup; adapter tests still need captured parsing assertions.

Before removing coverage, name the obsolete behavior or a surviving assertion that detects its failure. Avoid tests that merely mirror helpers or check nonempty bytes. Decode public outputs and assert relevant values. Report the contract protected and checks actually run, including any environment limitation.
