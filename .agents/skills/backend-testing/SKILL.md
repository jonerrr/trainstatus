---
name: backend-testing
description: Use when adding, changing, reviewing, or running tests for the Train Status Rust backend.
---

# Backend testing

Read [backend/TESTING.md](../../../backend/TESTING.md) for authoritative placement, assertion and execution policy, and [docs/capture-and-benchmarks.md](../../../docs/capture-and-benchmarks.md) for capture, replay and benchmarks. Inspect `backend/mise.toml` for current commands before running tests.

- Identify the owning module's contract first; keep private tests in `src/**/tests/` without widening visibility.
- Choose the smallest test covering the contract. Use committed fixtures, fixed historical timestamps and explicit service dates—never external services or credentials.
- Isolate stores in temporary directories via `tests/support/`; never share or delete a development or production data directory.
- For source parity, preserve source-specific expectations rather than copying NJT assertions.
- Before deleting a test, name the obsolete requirement or surviving assertion that catches the same failure.
- Report the contract protected and commands actually run, including any environment limitation.
