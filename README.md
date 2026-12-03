# Shunt

Shunt is a self-hosted work orchestrator in Rust. It moves issues through workflows shared by people, external programs, and agent runners.

[Run an issue locally](docs/local-tracer.md). Start the loopback server and runner, execute a trusted command in a fresh Git checkout, then restart the server and read the result from SQLite with `shunt issue show`.

Shunt currently supports one Linux runner with one slot, model `local-command`, and `fixed` effort. Live Codex execution remains unverified. The [Codex transport test](tests/fixtures/codex_transport/README.md) uses a synthetic peer.

## Operator guide

- [Install and run Shunt](docs/installed-server.md).
- [Find issues](docs/local-tracer.md#find-issues) by number, task text or workflow state.
- [Import an activation workflow](docs/local-tracer.md#import-an-activation-workflow) to hold selected issues until the configured external actor activates them.
- [Configure Rego routing](docs/local-tracer.md#instance-routing-policy). Read or replace the instance policy and inspect why an issue is waiting.
- [Follow issue activity](docs/issue-activity.md). Stream changes for one issue and resume from a saved checkpoint after a disconnect.
- Manage prerequisites with [direct blockers](docs/local-tracer.md#direct-blockers) and resolve [duplicate issues](docs/local-tracer.md#duplicate-issues). A blocker clears when its canonical issue enters its terminal state.
- [Review quarantined work and inspect a handoff](docs/local-tracer.md#propose-work-review-it-and-confirm-a-handoff). After reassignment, use the direct user key with `shunt issue show ISSUE_ID --run RUN_ID` to read the earlier attempt’s logs and result.
- [Stop the server cleanly](docs/local-tracer.md#reopen-the-result) and wait for it to exit before you [create, verify or restore an offline backup](docs/offline-backup.md).

## Development

- [Proposal and implementation milestones](docs/proposal.md)
- [Manifesto](manifesto.md)
- [Contributor guidelines](AGENTS.md)

From the repository root, use rustup to install the pinned toolchain, including rustfmt and Clippy. Then run the same checks as GitHub Actions.

```sh
rustup toolchain install
scripts/all-checks.sh
```

For builds with cached dependencies, see [offline verification](docs/verification.md#offline-verification).
