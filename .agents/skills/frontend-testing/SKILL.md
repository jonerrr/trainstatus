---
name: frontend-testing
description: Use when adding, changing, reviewing, or running Train Status frontend tests.
---

# Frontend testing

Read [frontend/TESTING.md](../../../frontend/TESTING.md) for authoritative placement, command, fixture, and assertion policy. Inspect `frontend/mise.toml` for current commands before running tests.

- Pick the smallest layer whose owner holds the contract (unit, component, integration, or E2E).
- Do not add HTTP intercepts, do not start the API from a test task, and do not extract page logic only to unit-test it.
- Name the contract protected and the commands actually run.
