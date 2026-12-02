# Shunt

Shunt is a self-hosted work orchestrator in Rust. It moves issues through workflows shared by people, external programs, and agent runners.

The local tracer runs an issue through one Linux runner and a command executor, then stores the result in SQLite. [Run the local tracer](docs/local-tracer.md).

- [Proposal and implementation milestones](docs/proposal.md)
- [Manifesto](manifesto.md)
- [Contributor guidelines](AGENTS.md)

From the repository root, use rustup to install the pinned toolchain, including rustfmt, Clippy, and the `wasm32-unknown-unknown` policy guest target. Then run the same checks as GitHub Actions.

```sh
rustup toolchain install
scripts/all-checks.sh
```

For builds with cached dependencies, see [offline verification](docs/verification.md#offline-verification).
