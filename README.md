# Shunt

**Shunt** is a self-hosted issue and workflow orchestrator written in Rust for people, integrations, and agent runners.

Work lives in durable issues that outlive any individual agent run. Workflows define the states an issue moves through and the evidence each action requires. A Rego routing policy decides who can take the next step—a person, an integration, or an agent running a specific model and effort pair—while each owner controls where their runners may spend capacity.

```mermaid
flowchart LR
    CLI["Shunt CLI<br/>(people)"] --> Server["Shunt Server<br/>(SQLite, workflows, routing)"]
    Int["Integrations<br/>(CI, bots)"] --> Server
    Server -->|Work availability| Runner["Runner Daemon<br/>(profiles & slots)"]
    Runner -->|Launch & supervise| Exec["Executor & Harness<br/>(pinned workspace)"]
    Exec -->|Claim, evidence, transition| Server
```

## Why Shunt

- **Small and self-hosted.** One binary (`shunt`) runs the server, CLI, runner daemon, and executor on local SQLite—no broker, external scheduler, or network filesystem required.
- **Issues outlive runs.** Comments, artifacts, claims, logs, and settled outcomes stay readable through the CLI long after a workspace is gone.
- **People, integrations, and agents share one workflow.** Pass work between humans, CI watchers, and automated runners with explicit evidence gates and optimistic concurrency.
- **Routing and runners evolve independently.** Change models, effort levels, or local harness adapters without redesigning your workflows.
- **Owner-controlled execution.** Every runner inherits its owner's instance access and per-issue execution consent.

Read the full principles in the [Shunt manifesto](manifesto.md).

## Start here

1. **[Core concepts](docs/guides/concepts.md)** — Understand deployments, instances, projects, workflows, routing, keys, and consent in five minutes.
2. **[Quickstart: install Shunt and run your first issue](docs/guides/quickstart.md)** — Start a local deployment on Linux, register a runner, and complete an issue with a local command (no model provider required).

Ordinary CLI commands print successful data and receipts as JSON, with any key type, in a terminal or a pipe. For a human-readable view, use `--output table` with `config`, `issue list`, `issue show` (without `--run`), or `artifact list/show`. Other data commands only support JSON. Help, errors, event streams, daemon logs, executor control, and artifact downloads keep their own formats. A successful command with no response body remains silent.

## Documentation

### User guides

| Guide | What you'll learn |
| --- | --- |
| [Core concepts](docs/guides/concepts.md) | Resource hierarchy, key types, workflows, routing, consent, and glossary |
| [Quickstart](docs/guides/quickstart.md) | Install `shunt`, initialize an instance, and run your first issue |
| [Container installation](docs/guides/container.md) | Run the server with rootless Podman and preserve its deployment across restarts |
| [Issues and workflows](docs/guides/issues-and-workflows.md) | Create, search, comment, label, link, transition, attach evidence, and edit workflows |
| [Routing policies](docs/guides/routing.md) | Write Rego destination policies to route ready issues to agents, integrations, or people |
| [Runners](docs/guides/runners.md) | Configure `runner.toml` profiles, slot limits, executor wrappers, and harness commands |
| [Context and journals](docs/guides/context-and-journals.md) | Supply frozen launch context (prompts, Git repos, skills, env) and live state journals |
| [Integrations](docs/guides/integrations.md) | Register integration keys, grant scoped capabilities, stream queues, and act on issues |
| [Private MCP adapter](docs/guides/private-mcp.md) | Connect one integration to ChatGPT through a private tunnel |
| [Issue activity](docs/guides/issue-activity.md) | Stream and resume per-issue activity from a member shell or an active run |
| [Runner activity and controls](docs/guides/runner-activity.md) | Pause/archive projects, pause runners, cancel runs, read private runner logs, and export usage |
| [Deployments and access](docs/guides/deployments.md) | Host multiple instances, enroll members, manage personal keys, and control execution consent |
| [Backup and restore](docs/guides/backup-and-restore.md) | Back up, verify, restore in isolation, fence the source, and release dispatch holds |

### Reference

- **[CLI and environment reference](docs/reference/cli.md)** — Command groups, instance/project scoping rules, environment variables, and contextual `--help`.
- **[Documentation index](docs/README.md)** — Complete map of user guides, reference docs, and contributor documentation.

## Contributing

Read the [contributor guidelines](AGENTS.md) and [design proposal](docs/proposal.md). See [verification](docs/contributing/verification.md) for test prerequisites, offline verification, and release rehearsals.
