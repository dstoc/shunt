# CLI and environment reference

The `shunt` binary is both the human CLI and the server, runner daemon, and executor entry point.

## Built-in contextual help

Run `shunt --help` or `shunt <command> --help` for exact flags and JSON schemas:

- **Key-aware help**: When you supply an API key directly or from a file, `--help` adapts to its type (direct-user, integration, runner, or agent run) and shows the commands relevant to that caller.
- **Typed JSON output**: Commands that emit JSON document their exact output shape in `--help` using TypeScript-style type definitions.
- **Offline client check**: Run `shunt config` (JSON) or `shunt config --output table` to inspect the active `SHUNT_SERVER` origin and whether an API key is configured, without making a network request.

## Reference formats

Shunt always uses **IDs**, never display names, as selectors:

| Reference | Format | Example |
| --- | --- | --- |
| Instance | `INSTANCE` | `work` |
| Project | `INSTANCE/PROJECT` | `work/default`, `work/ops` |
| Qualified issue | `INSTANCE/PROJECT/NUMBER` | `work/ops/42` |
| Project-scoped issue | `NUMBER` or `UUID` (with `--project` or `SHUNT_PROJECT`) | `42` |

In an agent run, the temporary run key already identifies the run's instance and project, so bare issue numbers work without setting `SHUNT_PROJECT`. A qualified reference passed inside a run must match its admitted project.

## Instance and project scoping

- **Project-scoped commands** (`issue`, `artifact`, `context`, `journal`, `project show/pause/resume/archive/unarchive/set-default-workflow`, `usage export`): pass `--project INSTANCE/PROJECT`, set `SHUNT_PROJECT=INSTANCE/PROJECT`, or supply a qualified `INSTANCE/PROJECT/NUMBER` issue reference.
- **Run journal reads**: with a run key, use `shunt journal show` without a project, state, or version selector.
- **Issue watch**: use the project-scoped form for an issue number. For an issue in the default project, a direct user can select an instance and pass the issue UUID. In another project, pass the UUID with `--project INSTANCE/PROJECT` or use `INSTANCE/PROJECT/NUMBER`. Do not pass a separate instance selector with either form. An integration can follow one granted project with `--queue` or one currently routed issue. Use the project-scoped form; resume with the opaque checkpoint from the same watch.
- **Shared integration run and usage reads** (`agent list/history`, `usage show/export`): select the project with `--project INSTANCE/PROJECT` or `SHUNT_PROJECT`. Do not specify a separate instance. See [Integrations](../guides/integrations.md#read-shared-run-metadata-or-usage).
- **Read-oriented instance commands** (`project list`, `workflow list`, `workflow show`, owner and member `agent list/history`, `member list`, `integration key show`, `integration grant show`): resolve the instance in order from `--instance`, then `SHUNT_INSTANCE`, then the instance prefix of `SHUNT_PROJECT`. If none is set, the command fails locally without making a request.
- **Mutating / administrative instance commands** (member grants/revocations, `agent cancel`, `workflow create/edit/retire`, `routing show/set`, `integration key/grant` writes, `restore status/activate`): require an explicit `--instance` flag or `SHUNT_INSTANCE`. They do not infer the instance from `SHUNT_PROJECT`.
- **Deployment-level commands** (`instance list`, `member keys`, `runner list/show/register/pause/resume/rotate-key/revoke-key/activity`): talk to the deployment origin directly without an instance selector.

`shunt workflow list` lists current definitions by UUID, with each workflow's name and revision. This includes workflows not used as project defaults. Pass a non-null `next_after` to `--after` to continue. Use `workflow show` to read a full definition.

## Environment variables

### Client and server

| Variable | Used by | Purpose |
| --- | --- | --- |
| `SHUNT_SERVER` | CLI, runner, MCP | HTTP or HTTPS origin of the Shunt server. Defaults to `http://127.0.0.1:3000`. Omit paths, queries, fragments, and credentials. For MCP, plain HTTP requires a numeric loopback address. |
| `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY` | CLI, runner, executor | Standard HTTP proxy and bypass settings for Shunt API requests. Lower-case forms also work. Set `NO_PROXY` for Shunt origins the client should reach directly. This does not change MCP networking. |
| `SHUNT_API_KEY` | CLI, runner, executor | Typed bearer credential (direct-user, integration, runner, or agent run key). |
| `SHUNT_API_KEY_FILE` | CLI, runner, executor | Read the bearer credential from this file instead of `SHUNT_API_KEY`. |
| `SHUNT_INSTANCE` | CLI | Default instance ID (overridden by `--instance`). |
| `SHUNT_PROJECT` | CLI | Default project as `INSTANCE/PROJECT` (overridden by `--project` or a qualified issue reference). |
| `SHUNT_SERVER_SEED` | `serve`, `instance init/create/backup/verify/restore` | Private hex seed authenticating deployment digests and cursors. Keep identical across restarts and restores. |
| `SHUNT_SERVER_SEED_FILE` | Same server and instance commands | Read the deployment seed from this file instead of `SHUNT_SERVER_SEED`. |

Use either the literal variable or its `_FILE` variant, never both. The path
must resolve to a readable regular file on the host or inside the container
that runs `shunt`. Put only the credential on one line. The file may end in
LF or CRLF and must be at most 4 KiB, including that line ending. Limit who
can read the file. If both forms are set, or the file is missing, empty, or
invalid, Shunt reports an error instead of falling back.

See [Run the server with rootless Podman](../guides/container.md) for a
mounted-secret example.

### Runner wrapper and harness environment

Set automatically by Shunt when launching an executor wrapper or harness command:

| Variable | Available in | Purpose |
| --- | --- | --- |
| `SHUNT_API_KEY` | Wrapper, harness | Temporary agent run key (not the long-lived runner key). |
| `SHUNT_SERVER` | Wrapper, harness | Server origin for run API calls. |
| `SHUNT_PROJECT` | Wrapper | Qualified `INSTANCE/PROJECT` ID of the run. |
| `SHUNT_WORKFLOW` | Wrapper | Exact workflow name. |
| `SHUNT_STATE` | Wrapper | Exact workflow state name. |
| `SHUNT_AGENT_CLI` | Harness | Absolute path to the `shunt` executable for in-run issue commands. |
| `SHUNT_AGENT_RUN` | Harness | Current agent run UUID. |
| `SHUNT_AGENT_EXECUTION` | Harness | Current execution attempt UUID. |
| `SHUNT_USAGE_FILE` | Harness | Optional output path where the harness can write a JSON usage report. |

The harness inherits the environment of `shunt execute`, including variables
set by its container or wrapper. The runner still controls which host variables
reach the executor. Launch context can override inherited settings, except that
proxy variables set in the executor take precedence. If the executor read its run
key from `SHUNT_API_KEY_FILE`, the harness gets the resolved `SHUNT_API_KEY`
instead, so its Shunt CLI sees only one credential setting.

> `SHUNT_*` variable names are reserved and cannot be set through `env` context items.

## Command groups

| Command | Summary | Guide |
| --- | --- | --- |
| `shunt serve` | Start the local HTTP server for a deployment directory. | [Quickstart](../guides/quickstart.md), [Deployments](../guides/deployments.md) |
| `shunt instance` | List accessible instances (`list`) or run local operator commands (`init`, `create`, `backup`, `verify`, `restore`). | [Deployments](../guides/deployments.md), [Backup and restore](../guides/backup-and-restore.md) |
| `shunt project` | List, create, inspect, pause/resume, archive/unarchive projects, and set default workflows. | [Deployments](../guides/deployments.md), [Runner activity](../guides/runner-activity.md) |
| `shunt issue` | Create, list, show, edit, comment, label, block/unblock, duplicate, park/resume, consent, watch, actions, transition, move, approve/reject, revoke, handoff, usage. | [Issues and workflows](../guides/issues-and-workflows.md), [Issue activity](../guides/issue-activity.md) |
| `shunt artifact` | Attach, list, show, download (`get`), inspect current version, and reaffirm issue evidence. | [Issues and workflows](../guides/issues-and-workflows.md#attach-and-use-evidence) |
| `shunt workflow` | List, show, create, edit, or retire shared workflow definitions. | [Issues and workflows](../guides/issues-and-workflows.md#manage-workflow-definitions), [Integrations](../guides/integrations.md) |
| `shunt context` | Put, list, show, and delete scoped launch context items. | [Context and journals](../guides/context-and-journals.md) |
| `shunt journal` | Manage live project state journals. An admitted run can use `journal show` to read its own journal. | [Context and journals](../guides/context-and-journals.md) |
| `shunt runner` | Run a local runner daemon, or register, list, show, pause/resume, rotate/revoke keys, and read private runner activity. | [Runners](../guides/runners.md), [Runner activity](../guides/runner-activity.md) |
| `shunt agent` | List active runs, inspect settled/active run history, and cancel runs in an instance. | [Runner activity](../guides/runner-activity.md) |
| `shunt member` | Generate member keys (`key`), manage your own keys (`keys`), and list/grant/revoke instance membership. | [Deployments](../guides/deployments.md) |
| `shunt routing` | Show or replace the instance routing policy. | [Routing policies](../guides/routing.md) |
| `shunt integration` | Register/show/rotate/revoke integration keys and show/set/revoke grants. | [Integrations](../guides/integrations.md) |
| `shunt usage export` | Export settled run usage records for a project and Unix time window (`--since`, `--until`, `--cursor`). | [Runner activity](../guides/runner-activity.md#export-run-usage) |
| `shunt restore` | Inspect a restored instance's dispatch hold (`status`) and release it after fencing (`activate`). | [Backup and restore](../guides/backup-and-restore.md) |
| `shunt config` | Print local client configuration (server origin and credential status) offline. | This page |
