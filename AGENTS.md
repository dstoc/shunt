# Shunt contributor guidelines

Read [the manifesto](manifesto.md) and [the proposal](docs/proposal.md) before substantial changes. The proposal defines the product boundary and first end-to-end milestone. Shunt is a greenfield project. Use the pinned Tines sources as optional engineering references. Resolve unspecified behavior from Shunt’s goals and invariants. During development, improve early contracts and CLI behavior even when the change breaks compatibility. Update callers, tests, and documentation in the same change and remove superseded paths.

## Database schema migrations

- Maintain forward upgrade paths between supported releases, including pre-1.0 releases. The first migration implementation must name the earliest supported source release. Unreleased development snapshots are not supported upgrade sources.
- For every schema change, check whether the migration for the next release has shipped. If a pending migration has never shipped, update it in place when it still upgrades from the same released baseline. If no pending migration exists or the relevant migration has already shipped, add a new migration for the next release. Do not edit, renumber, or reuse a shipped migration.
- In the PR, state whether it updates a pending migration or adds one, and name the supported source release. Test the upgrade with representative data from the latest supported release, and test a fresh database against the same resulting schema. Test any other supported upgrade paths the change affects.

## Design

- Write Shunt in Rust. Keep workflow and authorization rules independent of transport, and keep harness adapters and execution supervision out of the server.
- Keep one authoritative implementation of each domain operation. Prefer small, testable changes over speculative abstractions, configuration, and dependencies.
- Start with the first end-to-end milestone: issue creation, streamed assignment, executor fetch, real execution, and persisted result read back through the CLI. Do not add out-of-scope Tines features.
- Treat instance isolation, execution consent, run-key scope, version checks, and replay safety as invariants. Never log credentials or use live credentials in tests.

## Engineering and workflow

- Use the `engineering-discipline`, `design-gates`, and `precise-writing` skills when available. Test behavior and failure cases at the appropriate boundary. Keep the default tests deterministic and independent of external services.
- Pin the toolchain and commit `Cargo.lock`. Install rustfmt and Clippy with the pinned toolchain. Run `scripts/smoke-checks.sh` for fast local/worker verification (CI runs the full `scripts/all-checks.sh` suite). Use the real entry points for end-to-end tests as they are implemented.
- Ordinary online CLI commands must make one logical API request; offline commands make zero. Send project IDs and issue references with the operation instead of doing lookup requests first. For new or changed request paths, add a CLI test that asserts the request count and rejects unexpected calls. Transport retries are not separate operations. For transfers, streams, or other multi-step protocols that require more requests, explain the exception in the PR and test the expected sequence.
- Update affected docs and tests in the same change. Distinguish what is implemented and verified from what the proposal describes. Do not commit build outputs, live data, or secrets.
- Use a branch and PR rather than pushing directly to `main`. Use Conventional Commits for commit subjects and PR titles.
