# Install Shunt and run your first issue

This guide starts a local server, registers a runner, and completes an issue with
a short shell command. You don't need a model provider, a Git repository for
the issue, or any external service. Run the example in Bash on Linux with
`curl`, `jq`, and `openssl` installed.

## Select a binary

[Build from source](#build-from-source), or download the x86-64 Linux (glibc)
archive from [GitHub Releases](https://github.com/dstoc/shunt/releases). Check
the archive's SHA-256 against the asset digest on GitHub before extracting it.
Set `archive` to the downloaded file:

```bash
sha256sum "$archive"
tar -tzf "$archive"
```

Expect one entry named `shunt`. Extract it and confirm the version matches the
release. If you use a published release, follow the guide at that release's tag.

```bash
prefix="$(mktemp -d)/install"
mkdir -p "$prefix/bin"
tar -xzf "$archive" -C "$prefix/bin" shunt
export PATH="$prefix/bin:$PATH"
shunt --version
```

### Build from source

From the repository checkout, with Rust installed through rustup:

```bash
prefix="$(mktemp -d)/install"
cargo install --locked --path . --root "$prefix"
export PATH="$prefix/bin:$PATH"
shunt --version
```

## Start a deployment

An **instance** contains projects, workflows, and routing. Create an instance
with ID `work`. It starts with a project whose ID is `default` and a Starter
workflow. Keep the owner key and server seed private. The server needs the same
seed each time it starts.

```bash
umask 077
work=$(mktemp -d)
mkdir "$work/deployment"
openssl rand -hex 32 > "$work/server.seed"
fingerprint=$(shunt member key --key-file "$work/owner.key" | jq -er .fingerprint)

SHUNT_SERVER_SEED="$(cat "$work/server.seed")" shunt instance init \
  --deployment "$work/deployment" --user owner --fingerprint "$fingerprint" \
  --initial-instance work

SHUNT_SERVER_SEED="$(cat "$work/server.seed")" shunt serve \
  --listen 127.0.0.1:0 --deployment "$work/deployment" > "$work/address" &
server_pid=$!

for ((i=0; i<100; i++)); do
  [[ -s "$work/address" ]] && break
  sleep 0.1
done
export SHUNT_SERVER="$(cat "$work/address")"
export SHUNT_API_KEY="$(cat "$work/owner.key")"
export SHUNT_PROJECT=work/default
curl -fsS "$SHUNT_SERVER/readyz"
```

The server prints its loopback HTTP URL; port `0` asks the OS to pick an
available port. This deployment only accepts loopback HTTP connections. Use
`shunt instance list` to see the instance IDs your user can access. Use
`instance/project` in `SHUNT_PROJECT` and `instance/project/number` to refer to
an issue without relying on that setting. Names shown as labels are not IDs.

`shunt project list` lists projects in one instance. It selects the instance
from `--instance`, then `SHUNT_INSTANCE`, then the instance part of
`SHUNT_PROJECT`. The same order applies to `workflow definition show`,
`agent list`, `agent history`, `member list`, `integration key show`, and
`integration grant show`. If none selects an instance, the command fails
without making a request. Access changes, agent cancellation, workflow
definition changes, and restore activation require `--instance` or
`SHUNT_INSTANCE`.

## Run one issue

A fresh instance has no routing policy, so ready issues won't dispatch until
you install one. This Rego policy sends eligible issues to agents. The Starter
workflow's **Implement** state in `work/default` already allows
`local-command/fixed`, which is what the runner advertises in this example.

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

issue_id=$(shunt issue create --title 'Try a local runner' | jq -er .issue_id)
shunt runner register local --key-file "$work/runner.key"
```

Start the runner with its own key. The command consumes the launch data,
claims the issue from its queue, reads the current action versions, and takes
the Starter workflow's `complete` action. In the example project the workspace
starts empty.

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

Read the issue and its run history. If the issue hasn't been claimed yet,
repeat the commands after a moment. The run is finished once the history shows
`phase: "settled"` and `stop_pending: false`. An issue transition alone does not
prove that the runner's process has stopped.

```bash
shunt issue show "$issue_id"
run_id=$(shunt issue show "$issue_id" | jq -er '.recent_claims[0].run_id')
shunt --instance work agent history "$run_id"
```

When you're done, stop the runner first and let it exit while the server is
still available for stop reports. Then stop the server. The example files
remain in `$work`.

```bash
kill -TERM "$runner_pid"
wait "$runner_pid" || [[ $? -eq 143 ]]
kill -TERM "$server_pid"
wait "$server_pid" || [[ $? -eq 143 ]]
```

## Next steps

- [Configure runner profiles and wrappers](runners.md).
- [Manage a local deployment](local-deployment.md).
- [Write a routing policy](../policy/README.md#destination-routing).
