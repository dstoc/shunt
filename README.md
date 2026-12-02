# Shunt

Shunt is a self-hosted work orchestrator in Rust. It moves issues through workflows shared by people, external programs, and agent runners.

The local tracer runs an issue through one Linux runner and a command executor, then stores the result in SQLite. [Run the local tracer](docs/local-tracer.md).

- [Proposal and implementation milestones](docs/proposal.md)
- [Manifesto](manifesto.md)
- [Contributor guidelines](AGENTS.md)

Run the same checks as GitHub Actions:

```sh
scripts/all-checks.sh
```

The repository pins its Rust toolchain with `rust-toolchain.toml`. Install Rust through rustup to use it.
