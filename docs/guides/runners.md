# Configure a runner

A runner daemon watches for eligible work and starts local commands to act on
it. Register the daemon once; its profiles share the same key. Use separate
profiles when commands, harness labels, model and effort pairs, eligible
projects, or slot limits differ. A slot holds one agent run, which may claim
more than one issue.

## Register and configure

Use your member credential and set `SHUNT_SERVER` to the deployment's HTTP or HTTPS
origin. Run this in a private directory:

```sh
umask 077
shunt runner register workstation --key-file runner.key
```

Save this example as `runner.toml` alongside the key and replace the URL and
command paths. The first and second profiles can run different harnesses.

```toml
[server]
url = "http://127.0.0.1:3000"

[runner]
key_file = "runner.key"
slots = 2

[profiles.implement]
slots = 2
harness = "implementation"
enabled_agents = ["work/default"]
models = [{ model = "local-command", effort = "fixed" }]
command = ["/opt/shunt/bin/implement"]

[profiles.check]
slots = 1
harness = "checking"
enabled_agents = ["work/ops"]
models = [{ model = "local-command", effort = "fixed" }]
command = ["/opt/shunt/bin/check", "--brief"]
```

```sh
shunt runner --config runner.toml
```

- A relative `key_file` is relative to the TOML file. The first argument in
  `command` and `executor` must be an absolute executable path.
- To keep run workspaces out of the system temporary directory, add
  `workspace_parent = "~/workspaces"` under `[runner]`. The directory must
  exist and be writable where `shunt execute` runs. For a container wrapper,
  use an absolute path inside the container; the path need not exist on the
  runner host. `~/` still expands using the runner's `HOME`, and other relative
  paths are relative to the TOML file. Each run gets a separate temporary
  workspace, removed on normal executor exit. Omit the setting to use the
  system temporary directory.
- `runner.slots` caps concurrent runs across all profiles. `profiles.check`
  can use at most one slot, and neither profile can run when both shared slots
  are occupied.
- `work/default` selects one project by ID. `work` selects every eligible
  project in that instance, including projects added later. List more selectors
  for other projects or instances. Selectors don't grant access or bypass
  issue consent, routing, or a paused project.
- A profile can serve an issue when a pair in `models` also appears in the
  issue's routed `pairs` list.
  `harness` names what executed the run in history; it does not select or
  install a harness. The command is responsible for applying the chosen model
  and effort.

Restart the daemon to load a changed TOML file. For a single command with one
slot and the `local-command/fixed` pair, see the
[quickstart](quickstart.md#5-run-the-issue-and-inspect-the-result).

## Read daemon activity

The runner emits JSON lines on stdout for daemon startup, connections,
assignments, executor activity and run endings. Each line has a
`timestamp_ms` (Unix milliseconds) and an `event` name. Run events include a
`run_id` you can use with `shunt agent history`. Logs don't include keys,
configuration paths, command arguments, prompts or harness output.

`execution_announced` means the executor supplied its control ID, not that
the server admitted the run. A `run_ended` outcome of
`executor_acknowledged` says the executor reported completion; the harness
may still have exited nonzero. Use agent history for the harness outcome and
output. A wrapper must still reserve its own stdout for the executor
control protocol; wrapper diagnostics belong on stderr.

## Choose model and effort pairs

The [instance routing policy](routing.md) lists
acceptable pairs for each issue routed to an agent. Use project and state IDs
in the rule if different queues should use different pairs. To stop new agent
pickup for a queue, stop routing those issues to agents. Existing claims can
finish.

## How Shunt uses a free slot

Shunt first considers work that no reserved or active run can claim. It picks
the oldest eligible issue in that group, breaking ties by issue ID. If every
eligible issue is covered, it picks the oldest covered issue instead. The issue's
route lists acceptable model and effort pairs in order. Shunt uses the first
pair that a free profile on this runner can serve. It does
not wait for a different runner.

A new reservation gets five minutes to make its first claim before Shunt
starts another run for the same work. Each successful claim starts a fresh
five-minute wait. These waits affect only issues that run could claim; they
do not delay an existing run's next claim or a launch for incompatible work.
Starting a run does not assign it the issue that prompted the launch.

## Wrap the executor

By default the runner uses its own Shunt binary followed by `execute --` to
prepare the workspace and start the profile's `command`. To wrap that step,
set the complete executor command prefix in the profile:

```toml
executor = ["/opt/shunt/bin/wrap-executor", "/opt/shunt/bin/shunt", "execute", "--"]
```

The runner appends only the profile's `command` arguments, without shell
expansion. In a container launcher, name the Shunt binary as you would inside
the container. If you previously relied on the runner to append its own binary
and `execute --`, add those arguments to the configured prefix or have the
wrapper supply them.

The wrapper runs before the workspace exists. It receives:

| Variable | Value |
| --- | --- |
| `SHUNT_API_KEY` | Temporary run key, not the registered runner key |
| `SHUNT_PROJECT` | Qualified instance/project ID, such as `work/ops` |
| `SHUNT_WORKFLOW` | Exact workflow name |
| `SHUNT_STATE` | Exact state name |

Treat the wrapper as trusted code. Preserve stdin and stdout for the executor,
send diagnostics to stderr, and end a shell wrapper with `exec "$@"` so the
runner supervises the executor itself. Avoid slow wrapper setup: the executor
must announce its execution ID within 10 seconds. A wrapper that only logs
the assignment could look like this:

```sh
#!/bin/sh
printf 'Starting %s / %s (%s)\n' "$SHUNT_WORKFLOW" "$SHUNT_STATE" "$SHUNT_PROJECT" >&2
exec "$@"
```

## Write a harness command

The profile command starts at the workspace root. If the run has repository
context, its pinned repositories are checked out into their configured
subdirectories. A run without repositories still gets a workspace. Read the
launch JSON from stdin to get the run's selected model and effort and its
context. Read the prompt text from `context.instructions` and skill files from
`context.skills`. The command also gets the run key and `SHUNT_AGENT_CLI`, which
identifies the Shunt executable it can use for issue operations. The harness
inherits the environment of `shunt execute` itself, including `HOME` and any
other variables set by the container or executor wrapper. Only put variables in
that environment if the harness should see them. The runner still filters its
own shell environment before starting the executor, but forwards standard HTTP
proxy and bypass variables. Set `NO_PROXY` for Shunt origins that should use a direct
connection; if the proxy inspects TLS, install its CA in the executor and harness
environment's trusted roots.

Shunt uploads harness stdout and stderr as the run executes, flushing short
bursts on a timer instead of waiting for a full batch. If the connection
stalls or the run exceeds its log budget, log output can be truncated without
blocking the harness. See [Run logs](runner-activity.md#read-and-follow-run-logs)
to read or follow output. Printing a status or exiting
successfully doesn't transition an issue: use the run credential to claim
work and take an action through Shunt. A command can optionally write a usage
report to the path in `SHUNT_USAGE_FILE`. A model CLI belongs behind your
command adapter if it needs a prompt rendered from the launch JSON. Don't
print the run key or pass it to untrusted subprocesses.

## Pause or stop a runner

Use `shunt runner list` and `shunt runner show RUNNER_ID` with your member
credential. Pause with `shunt runner pause RUNNER_ID --base-revision N` and
resume with the current revision. Pausing prevents new pickup without killing
admitted work. If `backoff_until` is set, it reports a separate cooldown
deadline in UTC Unix seconds.

To shut down the daemon, pause pickup first. Let admitted runs finish, or
cancel them and wait for their run history to show `phase: "settled"` and
`stop_pending: false`. Stop the idle daemon before stopping the server. A
restart with the same key does not prove that a previous process stopped.

For credential rotation or revocation, use the generation from
`shunt runner list`:

```sh
shunt runner rotate-key RUNNER_ID --generation N --key-file replacement.key
shunt runner revoke-key RUNNER_ID --generation N
```

Rotation and revocation stop the old key from taking work and cancel its
admitted work. Keep its daemon supervising those executions until it can
report their stops. A replacement key cannot report them on its behalf.
