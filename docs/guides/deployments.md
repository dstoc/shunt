# Manage a local deployment

One Shunt server hosts one or more named instances. Each instance has its own
projects, workflow definitions, routing policy, context, activity, and artifacts.
The deployment registry manages user accounts, memberships, registrations, and
runner slots. Keep the registry and instance stores together in a private
directory on a reliable local filesystem.

Follow [Quickstart](quickstart.md) to start a deployment. Reuse its server seed and deployment directory when you restart
it. The server listens on `127.0.0.1:3000` by default. `/healthz` checks liveness;
`/readyz` checks that the registry and all instance stores are readable. A
dispatch hold doesn't make the server unready.

For HTTP over a private Tailnet, pass `--listen <tailscale-ip>:3000` to
`shunt serve` on the host or VM that owns that IP. On the client, set
`SHUNT_SERVER=http://<tailscale-ip>:3000` or use its MagicDNS name.
Only use remote HTTP when the whole path is protected. HTTP carries the bearer
key without TLS, including on any separate forwarding hop outside the Tailnet.

For HTTPS, keep Shunt on loopback and run a TLS reverse proxy in front of it.
Set `SHUNT_SERVER` to the proxy's HTTPS origin. The CLI verifies its
certificate. If you use a private CA, install it in the system trust store
where the CLI, runner, executor, and MCP adapter run. The MCP adapter accepts
HTTPS or numeric loopback HTTP for its upstream Shunt API. Its tunnel-facing
listener stays on loopback. Shunt itself still serves HTTP.

Run the local maintenance commands from the directory containing
`server.seed` and `deployment`. If you followed the quickstart in this
shell, change to that directory with `cd "$work"`.

## Provision and select an instance

Provisioning is a local operator task. The operator provisions the first instance
with `shunt instance init`. To give a different user ownership of an instance,
enroll them through an existing owner's membership grant first. Owning one
instance grants no access to another. Stop the server, then create another
instance with the same deployment directory and seed:

```sh
SHUNT_SERVER_SEED="$(cat server.seed)" shunt instance create \
  --deployment deployment --owner alice lab
```

Restart the server to make the new instance available.

```sh
shunt instance list
shunt --project work/ops project show
shunt issue show work/ops/42
```

`shunt instance list` shows the IDs your user can access. Select the instance ID
for instance-wide commands. Select both IDs (`work/ops`) for project commands,
or set `SHUNT_PROJECT=work/ops` for the shell session. Issue numbers are local
to a project. A qualified issue reference supplies the instance and project;
project display names are never selectors. Shunt doesn't guess an instance
for user or integration requests. A run key already identifies its instance
and project. See the [CLI reference](../reference/cli.md#instance-and-project-scoping) for exact scoping rules.

## Manage projects

Each instance starts with a `default` project. Members can list projects and create additional projects backed by any shared workflow in the instance:

```sh
shunt --instance work project list
shunt project create work/ops --name "Operations" \
  --workflow-id "$workflow_id" --workflow-revision "$workflow_revision"
shunt --project work/ops project show
```

Use the workflow’s `id` and current `revision` from `shunt --instance work workflow list`. Each project maintains its own issue numbers, pickup pause/archive state, and journals.

## Share an instance

Have the new member create a key in a private directory and send you only the
printed fingerprint. The example enrolls the user ID `alice` in `work`.
Membership grants require the instance owner's key.

```sh
# New member
shunt member key --key-file member.key

# Owner
shunt --instance work member grant alice --fingerprint FINGERPRINT
```

The new member sets `SHUNT_API_KEY` to the contents of their private key file.
They can manage their own keys with `shunt member keys`. These keys belong to
their deployment account, not to a selected instance.

```sh
shunt member keys list
shunt member keys add laptop --key-file laptop.key
shunt member keys rotate laptop --generation 1 --key-file replacement.key
shunt member keys revoke laptop --generation 2
```

Use the current generation from the list. Write each replacement to a new
file, and keep at least one active member key.

Sharing the instance does not make existing issues eligible for the
new member's runners. Use `shunt issue consent work/ops/42` to see whether
your runners may pick up an issue. Pass `--allow` or `--deny` and the observed
`--base-version` to change your consent. Issue approval and runner consent are
separate. Removing a member prevents new work for that member in the instance;
any execution already admitted still owes a verified stop.

## Runners and activity

[Configure a runner](runners.md) with one key and one or more named profiles.
Runner management uses the deployment URL without an instance selector. See
[`shunt runner activity`](runner-activity.md) for the private history of
runners you own. To check a particular run from its instance, use
`shunt --instance work agent history RUN_ID`.

## Back up and restore

A deployment backup contains the registry and every instance store, including
artifact data. It cannot import individual instances. Stop the server and
confirm it has exited before backing up.

```sh
export SHUNT_SERVER_SEED="$(cat server.seed)"
shunt instance backup --deployment deployment deployment.backup
shunt instance verify deployment.backup
shunt instance restore deployment.backup deployment.restored
```

A restored deployment starts with dispatch held separately in each instance.
Before resuming work, make sure the original deployment cannot still dispatch
and settle outstanding stops. One instance's activation doesn't release
another's hold. See [Backup and restore](backup-and-restore.md) for how
to start, verify, and activate the restored deployment.
