# Run an installed server

## Select a binary

[Build from source](#build-from-source) to run the local tracer with this checkout’s CLI and schema. To install a published release on x86-64 Linux with glibc, download the corresponding archive from the [release you need](https://github.com/dstoc/shunt/releases) and use the documentation from that release’s source tag. Set `archive` to the path of the downloaded file. Check its SHA-256 against the digest for that named asset in that release’s GitHub metadata. Check that the archive contains only `shunt`.

```bash
sha256sum "$archive"
tar -tzf "$archive"
```

After those checks pass, extract the binary into a disposable directory. Confirm that its version matches the release you downloaded.

```bash
example=$(mktemp -d)
prefix="$example/install"
mkdir -p "$prefix/bin"
tar -xzf "$archive" -C "$prefix/bin" shunt
"$prefix/bin/shunt" --version
```

## Run one issue

Run the [local tracer](local-tracer.md) in the same Bash session. Point it at the installed checkpoint binary first.

```bash
export SHUNT_TRACER_BIN="$prefix/bin/shunt"
```

The tracer creates a disposable repository and a fresh named deployment, installs a destination policy, and starts the runner. The command claims one issue, verifies its Git checkout, and takes the configured action. The tracer checks the run’s settlement and verified stop, then reads the same agent history after a server restart. The stopped deployment remains at `$work/deployment`. For release sign-off, use the [acceptance runbook](first-release-acceptance.md) instead of this introductory tracer alone.

For a server you start in the foreground, set `SHUNT_SERVER` to its printed URL for client commands, including `runner` and `execute`. HTTP 200 from `/readyz` confirms the deployment registry and instance stores are readable at that instant. Press Ctrl-C and wait for the server to exit before backing up the deployment. Keep the repository available to the runner and retain the owner key, runner key, and server seed privately across restarts.

If your database uses an older schema, start the new binary with a fresh database. Keep the matching earlier binary for older databases and backups. Before 1.0, Shunt does not provide schema migrations.

## Label an issue

As a direct member, list the current labels and issue version with `shunt issue label list work/ops/42`. Add or remove a label with the version you observed:

```sh
shunt issue label add work/ops/42 manual-check --base-version 1
shunt issue label remove work/ops/42 manual-check --base-version 2
```

Label names are case-sensitive, up to 64 UTF-8 bytes, with no control characters or surrounding whitespace. An issue can have up to 32 labels. Repeating a change with the current version keeps the issue unchanged if the label already has the requested state. A real edit advances the issue version and refreshes routing without ending a live claim. Routing rules read the label set as `input.issue.labels`.

## Inspect client settings

Set `SHUNT_SERVER` to override the default API origin, `http://127.0.0.1:3000`. The server bind address is set separately with `shunt serve --listen`.

Run `shunt config` to report the effective origin and whether `SHUNT_API_KEY` is set. Use `shunt config --json` to include the recognized key kind. Both forms read local settings without connecting and omit the bearer value. An invalid origin produces an error without printing the supplied value.

## Read issue status and routing

For members, `shunt issue show work/ops/42` reports `workflow_state` and
`effective_status` separately. An issue in Implement can be `blocked`,
`parked`, or `ready`. A ready issue can still wait for routing or pickup.

`route` shows the current published destination, such as
`{"kind":"external_actor","actor":"ci"}`. It reports `held` with a reason when there
is no usable destination, and `ineligible` when the issue
is not routable. `pickup_hold_reason` is separate: it can explain a paused
project, a restore hold, or an unavailable repository. It does not report
one viewer’s runner stop as blocking the whole issue. The read does not
evaluate policy or change pickup. The existing `status` and `hold_reason`
fields retain their behavior.

## Back up the stopped server

After a successful exit, create and verify an offline backup at a fresh path. Verify a backup before upgrading.

```bash
bundle="$work/backup"
SHUNT_SERVER_SEED="$seed" "$prefix/bin/shunt" instance backup --deployment "$work/deployment" "$bundle"
SHUNT_SERVER_SEED="$seed" "$prefix/bin/shunt" instance verify "$bundle"
```

To restore, use a fresh directory. The bundle contains the registry and every instance. Each instance stays held until its owner confirms that the original deployment is fenced and all required stops are verified.

```bash
SHUNT_SERVER_SEED="$seed" "$prefix/bin/shunt" instance restore "$bundle" "$work/restored"
SHUNT_SERVER_SEED="$seed" "$prefix/bin/shunt" serve --deployment "$work/restored"
```

Keep the repository and credentials separately. See [local deployment maintenance](local-deployment.md#back-up-and-restore) for reactivation.

## Build from source

Use a source build to install from a specific commit or on a host without a compatible release archive. Run these commands from the Shunt checkout.

```bash
example=$(mktemp -d)
prefix="$example/install"
cargo install --locked --path . --root "$prefix"
```

Cargo uses the release profile and the pinned native Rust toolchain. Then [run one issue](#run-one-issue) with the installed binary.

## Share an instance

Each member creates their key locally. Share only the printed fingerprint with
the instance owner, not the key file.

```sh
shunt member key --key-file "$HOME/.config/shunt/member.key"
```

The owner grants access using that fingerprint:

```sh
shunt --instance work member grant alice --fingerprint FINGERPRINT
```

Use the private file's contents as the member's `SHUNT_API_KEY`. Member
accounts register and control their own runners. Existing issues do not become
eligible for new members' runners simply because the instance is shared.
Issues created by a person in a shared instance opt that person's runners in
by default. Issue approval and runner consent are separate.

```sh
shunt issue consent work/ops/42
shunt issue consent work/ops/42 --allow --base-version 3
shunt issue consent work/ops/42 --deny --base-version 4
```

Use the version returned by the preceding command or a fresh issue read.
Withdrawing consent releases that person's active claim, if any, without a
strike. Membership revocation stops all new work for that member and releases
their claims. Any already admitted process still owes its runner's verified
stop report.

### Read private runner activity

Use [`shunt runner activity`](runner-activity.md) to read connection, pickup, and capability changes for runners you own.

### Report a runner cooldown

A runner can include `"backoff_seconds": N` on a replacement declaration
(`PUT /v1/runner/declarations/{generation}`). Use a newer declaration sequence
on the active stream, with a whole number from 1 to 3600. The server starts the
timer when it accepts the update. Omit the field in ordinary updates and when
opening or reopening a stream. Repeating a declaration sequence cannot extend
the timer; a new report can extend it but cannot shorten it.

The cooldown affects new reservations and starts for that runner only. It
does not stop admitted agents, release their claims, or change exact replay.
A deployment runner's cooldown applies across its instances. It expires
automatically, survives normal server restart, and is cleared by key
replacement, revocation, or backup restore. It is separate from owner pause.

Use `shunt runner show RUNNER_ID` to inspect a runner you own. Its
`backoff_until` is the active cooldown deadline in UTC Unix seconds, or `null`
if no cooldown is active. Reading it does not change the cooldown or the pickup
revision.

### Replace or revoke a runner key

Use `shunt runner list` to find the runner ID and current credential
generation. Rotation saves a replacement key in a private file before
contacting the server. Use a different file from the old key, and reuse the
replacement file to retry the same request.

```sh
shunt runner rotate-key RUNNER_ID --generation 1 --key-file new-runner.key
shunt runner revoke-key RUNNER_ID --generation 2
```

Both commands cancel active work authenticated by the old key and release
its claims without a strike. They preserve runner identity and history.
Keep the old daemon supervising its existing processes until it reports
their stops. Its old key cannot get new work; it can only confirm stops
for the exact executions that key admitted. A replacement key cannot
confirm those stops, and the occupied slots remain held until confirmation.
If you lose the old key or the execution record, the slot stays held.

### Manage member keys

Members can add, rotate, and revoke their own named keys. These commands do
not change membership, runners, or issue consent. The owner still manages
membership grants and configures the bootstrap key separately.

```sh
shunt member keys list
shunt member keys add laptop --key-file laptop.key
shunt member keys rotate laptop --generation 1 --key-file replacement.key
shunt member keys revoke laptop --generation 2
```

The list shows active keys and their current generations. The enrollment key
is named `default`. The CLI saves a new key in a private file and sends only
its fingerprint. Use a different file from the key you intend to replace.
The replaced key stops working immediately. If a rotation response is lost,
use the replacement key or another active key to retry with the same file
and generation. Shunt will not revoke the account's last active key.
Revoked keys no longer appear in the list, but their names remain reserved.
Use a new name when you add another key.

## Configure an external actor

Use the same actor name in the routing policy and these commands. Names
contain 1 to 64 lowercase ASCII letters, digits, underscores, or hyphens.
Use an owner credential for key and grant management. Try the commands
against a local staging instance with a fresh database before changing a
deployed integration.

```sh
shunt --instance work integration key register ci --key-out ci.key
shunt --instance work integration key show ci
shunt --instance work integration grant show ci
shunt --instance work integration grant set ci ops --base-version VERSION
```

Registration creates the actor's key, not its project grant. The CLI writes
the bearer to a new private file and omits it from JSON output. Configure the
external service with that actor's credential. Pass the current `version` from
`grant show` as `--base-version` when setting or revoking access. Pass `--all`
instead of project IDs to also grant access to projects created later.

Pass the current `version` from `key show ACTOR` as `--base-version` to
`key rotate` or `key revoke`. Rotation writes a new `--key-out` file and
keeps the actor's grant. Revocation withdraws the grant. To register a
replacement after revocation, pass the inactive actor's current version
to `key register` and set a new project grant afterward. Only a first
registration omits `--base-version`. The key status reports a
`credential_id` for audit correlation, or null when inactive.

If a key-writing command fails after contacting the server, inspect that
actor's credential version before retrying. Do not assume the previous key
is still active.

### Read pull request evidence for a routed issue

With an integration credential, run `shunt issue actions work/ops/42`, or pass
the issue UUID with `shunt --project work/ops issue actions ISSUE_UUID`. The response
includes `pull_requests` for the PR pinned by the transition into this visit,
if that version remains current, or by a satisfied gate on an available
action. Each item pairs an exact version ID with its stored URL. Use the
version IDs in the action's `artifact_gates` order to submit that transition.

The issue must be currently routed to that integration in a granted project.
Previous artifact versions, ungated links, and other artifact contents are
not part of this response. Shunt returns the stored URL without fetching it.

To submit an action in the same project, use the issue version, workflow
revision, and ordered evidence from `issue actions`:

```sh
shunt issue transition work/ops/42 accept --base-version 7 --workflow-revision 3 \
  --evidence-version EVIDENCE_UUID
```

You can also use `shunt --project work/ops issue transition 42 ...` or pass an issue
UUID with the same project flag. The project-qualified endpoint checks the
grant and current route before versions or evidence.
