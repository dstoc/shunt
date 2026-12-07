# Shunt

Shunt is a self-hosted issue and workflow system for people, integrations, and agent runners. A workflow defines which actions can move an issue to another state and what evidence each action requires. Routing decides who can take the next step.

[Install Shunt and run your first issue](docs/installed-server.md). The guide starts one named instance on Linux, registers a runner, and runs a trusted local command without a model provider.

## User guides

- [Issues and workflows](docs/issues-and-workflows.md): create issues, find available actions, manage prerequisites, and attach evidence.
- [Deployments](docs/local-deployment.md): provision named instances, manage access, and select projects.
- [Runners](docs/runners.md): configure harness profiles, slot limits, and executor wrappers.
- [Context and journals](docs/guidance-and-journals.md): give agents instructions, workspace inputs, and shared notes.
- [Issue activity](docs/issue-activity.md) and [runner activity](docs/runner-activity.md): follow changes and review operational events.
- [Backup and restore](docs/offline-backup.md): protect deployment data and safely resume work after a restore.

## Contributing

Read the [contributor guidelines](AGENTS.md) and [design proposal](docs/proposal.md). Run `rustup toolchain install` and `scripts/all-checks.sh` from the repository root. See [verification](docs/verification.md) for test prerequisites and offline checks.
