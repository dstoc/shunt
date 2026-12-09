# Shunt documentation

## Getting started

- [Core concepts](guides/concepts.md) — Mental model of deployments, instances, projects, workflows, routing, keys, and consent.
- [Container installation](guides/container.md) — Run the Shunt server with rootless Podman.
- [Quickstart](guides/quickstart.md) — Install Shunt on Linux, initialize one named instance, and complete your first issue.

## User guides

- [Issues and workflows](guides/issues-and-workflows.md) — Create and search issues, manage comments/labels/relations, take workflow actions, attach evidence, and edit shared workflows.
- [Routing policies](guides/routing.md) — Write Rego `destination` rules to route ready issues to agents, integrations, or people.
- [Runners](guides/runners.md) — Register runners, configure `runner.toml` profiles and slot caps, wrap the executor, and write harness commands.
- [Context and journals](guides/context-and-journals.md) — Manage frozen launch context (prompts, pinned Git repositories, skills, env) and live per-state journals.
- [Integrations](guides/integrations.md) — Manage integration credentials, scoped project grants and capabilities, queue streams, and workflow actions.
- [Private MCP adapter](guides/private-mcp.md) — Use a single integration connection for ChatGPT tools and signed synthetic events.
- [Issue activity](guides/issue-activity.md) — Stream per-issue changes with checkpoints from member or agent run shells.
- [Runner activity and controls](guides/runner-activity.md) — Pause or archive projects, pause runners, cancel runs, revoke claims, read private runner logs, and export usage.
- [Deployments and access](guides/deployments.md) — Provision named instances, manage projects, enroll members, rotate personal keys, and manage execution consent.
- [Backup and restore](guides/backup-and-restore.md) — Create and verify offline deployment backups, restore in isolation, fence the original server, and activate dispatch.

## Reference

- [CLI and environment reference](reference/cli.md) — Top-level command map, instance/project selection rules, environment variables, and contextual `--help`.
- [Shunt manifesto](../manifesto.md) — Project principles.

## Contributing and internal docs

- [Contributor guidelines](../AGENTS.md) — Engineering workflow, invariants, and PR conventions.
- [Design proposal](proposal.md) — Product boundary, architecture, and delivery gates.
- [Verification](contributing/verification.md) — Automated checks, offline verification, and milestone evidence.
- [Local tracer](local-tracer.md) — End-to-end developer fixture and low-level HTTP/CLI walkthrough.
- [Routing evaluator crate notes](../crates/policy/README.md) — Internal notes for the `shunt-policy` crate.
- [Lessons from Tines](contributing/tines-lessons.md) — Engineering references from Tines.
- Acceptance runbooks:
  - [First-release acceptance](contributing/first-release-acceptance.md)
  - [Integration and recovery acceptance](contributing/integration-recovery-acceptance.md)
  - [Parallel and delegated work acceptance](contributing/parallel-delegated-acceptance.md)
  - [Self-development acceptance](contributing/self-development-acceptance.md)
  - [Model and effort routing acceptance](contributing/model-and-effort-routing-acceptance.md)
