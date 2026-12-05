# Shunt

Shunt is a self-hosted work orchestrator in Rust. It moves issues through workflows shared by people, external programs, and agent runners.

[Run an issue locally](docs/local-tracer.md). Start the loopback server and runner, execute a trusted command in a fresh Git checkout, then restart the server and read the result from SQLite with `shunt issue show`.

The built-in Linux runner has one slot and uses the `local-command` model with `fixed` effort. [Explicit project, workflow, and state settings](docs/local-tracer.md#declare-capacity-and-launch-an-agent) let eligible projects share that slot. The [two-project local trial](tests/tracer/two_project_pickup.rs#L94) exercised one shared workflow with separate repository context, project pause and archive, and held restore.

Live Codex execution and provider behavior remain unverified. The [Codex transport test](tests/fixtures/codex_transport/README.md) uses a synthetic peer.

## Operator guide

- [Install and run Shunt](docs/installed-server.md).
- [Find issues](docs/local-tracer.md#find-issues) by number, task text or workflow state.
- [Start with a configured workflow](docs/first-release-acceptance.md#verified-installed-shunt-flow) and follow an agent claim through external acceptance.
- [Publish a file as workflow evidence](docs/local-tracer.md#store-one-file-as-issue-evidence) from an admitted agent or with the owner key.
- [Configure Rego routing](docs/local-tracer.md#instance-routing-policy). Read or replace the instance policy and inspect why an issue is waiting.
- [Follow issue activity](docs/issue-activity.md). Stream changes for one issue and resume from a saved checkpoint after a disconnect.
- Manage prerequisites with [direct blockers](docs/local-tracer.md#direct-blockers) and resolve [duplicate issues](docs/local-tracer.md#duplicate-issues). A blocker clears when its canonical issue enters its terminal state.
- [Review quarantined work and inspect a handoff](docs/local-tracer.md#propose-work-review-it-and-confirm-a-handoff). After reassignment, use the direct user key with `shunt issue show ISSUE_ID --run RUN_ID` to read the earlier attempt’s logs and result.
- [Stop the server cleanly](docs/local-tracer.md#reopen-the-result) and wait for it to exit before you [create, verify or restore an offline backup](docs/offline-backup.md).

[Build from main](docs/installed-server.md#build-from-source) to see the unreleased generated JSON types in long help. The current release, [v0.2.2](https://github.com/dstoc/shunt/releases/tag/v0.2.2), predates these sections. After following the build recipe, run this command in the same shell to see the `ConfigReport` type used by `shunt config --json`.

```sh
"$prefix/bin/shunt" config --help
```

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
