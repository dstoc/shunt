# Quickstart: install Shunt and run your first issue

This guide walks you through starting a local Shunt deployment on Linux, installing a minimal routing policy, registering a runner, and completing an issue with a short shell command.

You do not need a model provider, a Git repository, or any external service. If you haven't read [Core concepts](concepts.md) yet, skim it first to see how instances, projects, routing, and runners fit together.

## Prerequisites

Run the examples in Bash on Linux with:

- `curl`, `jq`, and `openssl`
- Rust via `rustup` (only if building from source)

## 1. Install the `shunt` binary

Either download a release archive or [build from source](#option-b-build-from-source).

### Option A: Download a release binary

Download the x86-64 Linux (glibc) archive from [GitHub Releases](https://github.com/dstoc/shunt/releases), set `archive` to the downloaded file, and verify its SHA-256 digest against the release asset before extracting:

```bash
sha256sum "$archive"
tar -tzf "$archive"
```

Expect a single entry named `shunt`. Extract it into a temporary bin directory and confirm the version:

```bash
prefix="$(mktemp -d)/install"
mkdir -p "$prefix/bin"
tar -xzf "$archive" -C "$prefix/bin" shunt
export PATH="$prefix/bin:$PATH"
shunt --version
```

> If you use a published release, follow the guide at that release's Git tag.

### Option B: Build from source

From a checkout of this repository with Rust installed through `rustup`:

```bash
prefix="$(mktemp -d)/install"
cargo install --locked --path . --root "$prefix"
export PATH="$prefix/bin:$PATH"
shunt --version
```

## 2. Initialize and start a deployment

A deployment stores a shared registry and one or more named **instances**. Here we create an instance with ID `work`, which comes pre-provisioned with a `default` project and a **Starter** workflow.

Two secrets are generated locally:

- `server.seed`: authenticates stored key digests and cursors. Keep it private and pass the same seed every time you start the server.
- `owner.key`: your direct-user key. Only its public fingerprint is sent during `instance init`.

```bash
umask 077
work=$(mktemp -d)
mkdir "$work/deployment"
openssl rand -hex 32 > "$work/server.seed"
fingerprint=$(shunt member key --key-file "$work/owner.key" | jq -er .fingerprint)

SHUNT_SERVER_SEED="$(cat "$work/server.seed")" shunt instance init \
  --deployment "$work/deployment" \
  --user owner \
  --fingerprint "$fingerprint" \
  --initial-instance work
```

Start the server on a loopback address (`127.0.0.1:0` asks the OS for a free port) and wait until `/readyz` returns HTTP 200:

```bash
SHUNT_SERVER_SEED="$(cat "$work/server.seed")" shunt serve \
  --listen 127.0.0.1:0 \
  --deployment "$work/deployment" > "$work/address" &
server_pid=$!

for ((i=0; i<100; i++)); do
  [[ -s "$work/address" ]] && break
  sleep 0.1
done

export SHUNT_SERVER="$(cat "$work/address")"
export SHUNT_API_KEY="$(cat "$work/owner.key")"
export SHUNT_PROJECT=work/default

curl -fsS "$SHUNT_SERVER/readyz"
shunt instance list
shunt workflow list
```

`shunt instance list` should print `["work"]`, and `shunt workflow list` should include the Starter workflow. See the [CLI reference](../reference/cli.md#instance-and-project-scoping) for how `--instance`, `--project`, `SHUNT_INSTANCE`, and `SHUNT_PROJECT` resolve scope.

## 3. Install a starter routing policy

A fresh instance has no routing policy, so ready issues stay held until you install one. This Rego policy routes ready issues to an agent using the `local-command/fixed` model and effort pair—the default pair advertised by the local runner below:

```bash
policy() {
  curl -fsS --header @<(printf 'Authorization: Bearer %s\n' "$SHUNT_API_KEY") \
    "$@" "$SHUNT_SERVER/instances/work/v1/policy"
}

base=$(policy | jq -er .revision)
jq -n --argjson base "$base" \
  --arg source $'package shunt.routing\ndestination := {"kind":"agent","pairs":[{"model":"local-command","effort":"fixed"}]}' \
  '{base_revision: $base, source: $source}' |
  policy --request PUT --header 'Content-Type: application/json' --data-binary @- >/dev/null
```

See [Routing policies](routing.md) to route by state, label, or project across agents, integrations, and people.

## 4. Create an issue and register a runner

Create an issue in `work/default` and register a runner named `local` (its key is written to `$work/runner.key` with mode `0600`):

```bash
issue_id=$(shunt issue create --title 'Try a local runner' | jq -er .issue_id)
shunt runner register local --key-file "$work/runner.key"
```

## 5. Run the issue and inspect the result

Start the runner with its own key (`$work/runner.key`). When Shunt launches the command, it passes launch JSON on stdin and sets `SHUNT_AGENT_CLI` plus a temporary run key in `SHUNT_API_KEY`. The command below claims the issue from its queue, reads the current action versions, and takes the Starter workflow's `complete` action:

```bash
SHUNT_API_KEY="$(cat "$work/runner.key")" shunt runner \
  --enable-agent work/default -- /bin/sh -ec '
    cat >/dev/null
    candidate=$("$SHUNT_AGENT_CLI" issue queue |
      jq -ce --arg id "$1" ".[] | select(.issue == \$id)")
    "$SHUNT_AGENT_CLI" issue claim --candidate "$candidate" >/dev/null
    actions=$("$SHUNT_AGENT_CLI" issue actions "$1")
    "$SHUNT_AGENT_CLI" issue transition "$1" complete \
      --base-version "$(printf "%s" "$actions" | jq -er .version)" \
      --workflow-revision "$(printf "%s" "$actions" | jq -er .workflow_revision)"
  ' sh "$issue_id" &
runner_pid=$!
```

Now inspect the issue and its run history. If the issue hasn't been claimed yet, wait a moment and repeat the commands:

```bash
shunt issue show "$issue_id"
run_id=$(shunt issue show "$issue_id" | jq -er '.recent_claims[0].run_id')
shunt --instance work agent history "$run_id"
```

You know the run has completely finished when `agent history` shows:
- `"phase": "settled"`
- `"stop_pending": false`

> An issue transition alone does not prove that the runner's child process tree has exited. Shunt holds the runner slot until the runner verifies stop.

## 6. Clean shutdown

Always stop the runner first so it can deliver its final stop report while the server is still reachable, then stop the server. The temporary files remain in `$work` for inspection.

```bash
kill -TERM "$runner_pid"
wait "$runner_pid" || [[ $? -eq 143 ]]
kill -TERM "$server_pid"
wait "$server_pid" || [[ $? -eq 143 ]]
```

## Troubleshooting

- **`recent_claims` is empty**: Check `shunt issue show "$issue_id"`. Look at `effective_status`, `route`, and `pickup_hold_reason`—they tell you whether the routing policy is missing or no free runner slot matches a routed pair (`agent_pair_unavailable`).
- **`stop_pending` stays `true`**: The runner daemon is still supervising or waiting to confirm exit of the executor process tree. Keep the server running until the runner reports stop.
- **Command fails with an instance error**: Make sure `SHUNT_PROJECT=work/default` is exported, or pass `--instance work` explicitly.

## Next steps

- [Core concepts](concepts.md) — Understand workflows, keys, consent, and state visits.
- [Issues and workflows](issues-and-workflows.md) — Manage issues, comments, blockers, evidence, and custom workflows.
- [Routing policies](routing.md) — Route work to different models, integrations, or people.
- [Runners](runners.md) — Configure multi-profile `runner.toml` daemons and executor wrappers.
- [Deployments and access](deployments.md) — Add instances, projects, and team members.
