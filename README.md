# Shunt

Shunt is a self-hosted work orchestrator in Rust. It moves issues through workflows shared by people, external programs, and agent runners.

This repository is at the bootstrap stage. The server, runner, and workflow engine are not implemented yet.

- [Proposal and implementation milestones](docs/proposal.md)
- [Manifesto](manifesto.md)
- [Contributor guidelines](AGENTS.md)

Run the same checks as GitHub Actions:

```sh
scripts/all-checks.sh
```

The repository pins its Rust toolchain with `rust-toolchain.toml`. Install Rust through rustup to use it.
