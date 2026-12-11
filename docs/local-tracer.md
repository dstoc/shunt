# Run the local tracer

Create an issue, execute a command in a fresh Git checkout, and read its result after a server restart. This tracer runs on loopback with one runner, one slot, and a fixed model and effort. Use a trusted local command. A live executor retries reports across server outages. A surviving runner stops and reaps the children it adopted after its executor exits. It checks ownership through Linux process file descriptors (pidfds) and verifies that it has no children left before it launches another executor. This proof applies to that daemon's own execution tree. After start admission, the server keeps the runner slot reserved until it accepts the supervising daemon’s matching stop acknowledgement.

Run the blocks in order through [Reopen the result](#reopen-the-result) in a fresh Bash shell. Start in the Shunt repository root for a source build, or set `SHUNT_TRACER_BIN` to the absolute path of an installed binary matching this guide. Use a fresh database initialized by that binary; the setup below creates one in a disposable directory. Run the daemon on Linux with procfs mounted at `/proc` and kernel support for `pidfd_open`, `pidfd_send_signal`, and `waitid(P_PIDFD)`. Start it under a separate init process and with no inherited children. The daemon refuses to run as PID 1. The fixture needs Git, OpenSSL, curl, and jq. A source build also needs the pinned Rust toolchain. The fixture uses a temporary directory and an automatically assigned port.

To install a binary and operate it outside the checkout, see [Quickstart](guides/quickstart.md).

The fixture selects `work/default`. Further examples use `work/ops` for the project with ID `ops` in that instance. Use `instance/project` for human project selection. HTTP paths below are relative to `/instances/{instance}` except deployment health, runner registry and availability, and run-key requests, which use the server origin.

## Build and prepare the fixture

```bash
set -euo pipefail
# Give each background job its own process group, including its children.
set -m
runner_pid=
server_pid=
cleanup() {
    local pid
    for pid in "$runner_pid" "$server_pid"; do
        if [[ -n $pid ]]; then
            /bin/kill -TERM -- "-$pid" 2>/dev/null || kill "$pid" 2>/dev/null || true
            wait "$pid" 2>/dev/null || true
        fi
    done
}
trap cleanup EXIT

if [[ -n ${SHUNT_TRACER_BIN:-} ]]; then
    bin=$SHUNT_TRACER_BIN
else
    cargo build --locked --target-dir target
    bin="$PWD/target/debug/shunt"
fi
work=$(mktemp -d)
echo "Fixture directory: $work"
git init -q -b main "$work/repo"
echo shunt-fixture > "$work/repo/fixture.txt"
git -C "$work/repo" add fixture.txt
git -C "$work/repo" -c user.name=Fixture -c user.email=fixture@example.invalid \
    -c commit.gpgsign=false commit -qm fixture
```

Generate a disposable owner key and server seed. Initialize one named instance in a private deployment directory. Save both values for restarts and backups. The runner and integration get separate credentials after startup.

```bash
seed=$(openssl rand -hex 32)
mkdir -m 700 "$work/deployment"
fingerprint=$("$bin" member key --key-file "$work/owner-key" | jq -er .fingerprint)
read -r user_key < "$work/owner-key"
SHUNT_SERVER_SEED="$seed" "$bin" instance init --deployment "$work/deployment" \
    --user fixture --fingerprint "$fingerprint" --initial-instance work
start_server() {
    SHUNT_SERVER_SEED="$seed" \
        "$bin" serve --listen "$1" --deployment "$work/deployment" > "$work/address" &
    server_pid=$!
    for ((i=0; i<100; i++)); do
        if read -r url < "$work/address" && [[ $url == http://* ]]; then
            instance_url="$url/instances/work"
            return 0
        fi
        sleep 0.05
    done
    return 1
}
touch "$work/address"
start_server 127.0.0.1:0
```

## Register the runner

Use the owner key to register a named runner. The CLI generates a runner key in a private 0600 file before sending the request. The server saves keyed authentication tags rather than the key and returns the runner's ID and name.

```bash
SHUNT_API_KEY="$user_key" SHUNT_SERVER="$url" "$bin" runner register local --key-file "$work/runner-key"
read -r runner_key < "$work/runner-key"
```

If registration was interrupted, repeat it with the same name and file. Do not generate a replacement key. Keep the original key file and server seed for restart or restore. For a second runner, use a different name and key file. Registration does not replace an existing key or change slot limits. Each daemon uses its own saved key through `SHUNT_API_KEY`. The owner can find runner IDs with `shunt runner list`.

## Manage the integration credential

Register a named integration with the direct owner key. Use a new output
path in a private directory. The CLI stores the bearer in a mode 0600 file and
prints only public status. Here the actor name is `tracer`; use this same name
in the routing examples below.

```bash
owner_key_command() {
    SHUNT_API_KEY="$user_key" SHUNT_SERVER="$url" "$bin" --instance work integration key "$@"
}
owner_key_command register tracer --key-out "$work/integration-key"
read -r external_key < "$work/integration-key"
owner_grant_command() {
    SHUNT_API_KEY="$user_key" SHUNT_SERVER="$url" "$bin" --instance work integration grant "$@"
}
observed=$(owner_grant_command show tracer)
owner_grant_command set tracer default \
    --base-version "$(jq -er .version <<<"$observed")"
```

To rotate or revoke an active credential, use `integration key show tracer`
and pass its `version` as `--base-version`. Rotation uses
a new private output file and preserves the actor's project grant. The old
key and its cursors stop working. Revoke ends access and retires that actor's
grant. Registering a replacement after revoke does not grant project access.

An interrupted key command may leave an empty private file after the server
commits. Inspect the actor's key status before retrying. If the server
already changed the credential, rotate again using the current version and a
new file. The original bearer cannot be recovered.

## Run one issue

The fresh store starts without a routing program. Install a destination policy that sends ready work to an agent. The example uses the built-in workflow in this checkpoint.

```bash
policy() {
    curl --silent --show-error --fail-with-body \
        --header @<(printf 'Authorization: Bearer %s\n' "$user_key") "$@" "$instance_url/v1/policy"
}
base=$(policy | jq -er .revision)
jq -n --argjson base "$base" --arg source $'package shunt.routing\ndestination := {"kind":"agent","pairs":[{"model":"local-command","effort":"fixed"}]}' \
    '{base_revision: $base, source: $source}' |
    policy --request PUT --header 'Content-Type: application/json' --data-binary @- > /dev/null

issue() { SHUNT_API_KEY="$user_key" SHUNT_SERVER="$url" SHUNT_PROJECT=work/default "$bin" issue "$@"; }
history_for() { SHUNT_API_KEY="$user_key" SHUNT_SERVER="$url" "$bin" --instance work agent history "$1"; }
repo_item=$(cat /proc/sys/kernel/random/uuid)
jq -n --arg source "$work/repo" '{
    base_revision: 0, item: {
        name: "fixture", position: 0,
        scope: {scope: "project", project_id: "default"},
        payload: {kind: "repository", source: $source, reference: "main", checkout_dir: "source"}
    }
}' | curl --silent --show-error --fail-with-body \
    --header @<(printf 'Authorization: Bearer %s\n' "$user_key") \
    --request PUT --header 'Content-Type: application/json' --data-binary @- \
    "$instance_url/v1/projects/default/context/items/$repo_item" > /dev/null
id=$(issue create --title 'Verify the fixture checkout' | jq -er .issue_id)
SHUNT_API_KEY="$runner_key" SHUNT_SERVER="$url" "$bin" runner \
    --enable-agent work/default -- /bin/sh -ec '
    cat >/dev/null
    test "$(cat source/fixture.txt)" = shunt-fixture
    candidate=$("$SHUNT_AGENT_CLI" issue queue | jq -ce --arg id "$1" ".[] | select(.issue == \$id)")
    "$SHUNT_AGENT_CLI" issue claim --candidate "$candidate" >/dev/null
    observation=$("$SHUNT_AGENT_CLI" issue actions "$1")
    test "$(printf "%s" "$observation" | jq -er .task)" = "Verify the fixture checkout"
    version=$(printf "%s" "$observation" | jq -er .version)
    revision=$(printf "%s" "$observation" | jq -er .workflow_revision)
    "$SHUNT_AGENT_CLI" issue transition "$1" complete \
        --base-version "$version" --workflow-revision "$revision" >/dev/null
    printf "{\"scope\":\"fixture\"}\n" > "$SHUNT_USAGE_FILE"
    echo checkout-ok
' sh "$id" &
runner_pid=$!

for ((i=0; i<100; i++)); do
    if run=$(issue show "$id" | jq -er '.recent_claims[0].run_id'); then
        history_for "$run" > "$work/result.json"
        jq -e '.phase == "settled" and .stop_pending == false' "$work/result.json" >/dev/null && break
    fi
    sleep 0.1
done
jq -e --arg id "$id" --arg rev "$(git -C "$work/repo" rev-parse HEAD)" '
    .phase == "settled" and .stop_pending == false and
    .claims[0].issue_id == $id and .claims[0].outcome == "transitioned" and
    .settlement.outcome == "progress" and .settlement.process.code == 0 and
    .settlement.process.checkouts == [{checkout_dir: "source", commit: $rev}] and .logs[0].text == "checkout-ok\n"
' "$work/result.json"
issue usage "$id" --run "$run" | jq -e '.usage_scope == "agent_run" and .usage.raw == {scope: "fixture"}'
```

Expect both checks to print `true`. The runner registers an agent for available work. The command selects the fixture issue from that agent's queue, claims it, and takes the configured `complete` action. The command runs in a fresh checkout and exits with code zero. The history records the claim, the run's `progress` settlement, and verified stop. The usage check reads back the fixture's raw report. The command measures no tokens.

## Reopen the result

Use SIGTERM or Ctrl-C to stop the server and wait for its process to exit before copying the database. Shunt stops registering new agent runs and closes the runner and activity streams. It gives requests already in progress five seconds to finish. If HTTP drain expires, the process reports an error. It waits for any SQLite operation or policy evaluation already running on a blocking thread before exit. A committed claim survives restart. A started run keeps its reservation until the supervising daemon reports verified local stop.

```bash
kill "$runner_pid" "$server_pid"
wait "$runner_pid" "$server_pid" 2>/dev/null || true
runner_pid=
server_pid=
listen=${url#http://}
: > "$work/address"
start_server "$listen"
history_for "$run" > "$work/reopened.json"
cmp "$work/result.json" "$work/reopened.json"
kill "$server_pid"
wait "$server_pid" 2>/dev/null || true
server_pid=
```

A silent, successful `cmp` confirms the new server returned the same record. The temporary directory contains the fixture and deployment for inspection. Use [offline deployment maintenance](guides/backup-and-restore.md) to back up, verify, or restore it. A missing repository source does not prevent startup or settled history reads. If an agent tries to start with that declaration, admission fails and issue detail shows the repository hold. Restore the source or update the declaration before attempting a fresh launch.

## Find issues

Use the direct user key in `SHUNT_API_KEY` and the listener URL in `SHUNT_SERVER` for the following owner examples. The list's optional `--output table` view shows a self-contained instance/project/number reference for every issue, along with the workflow state and a single-line task summary. Copy the full reference to use it with a different shell project default. A dash means the issue has never entered a workflow. The default JSON output includes the issue UUID, number, full task, version, current workflow definition revision, and state.

Use the printed reference with `issue show` or `issue edit` for a selected project's issue. Use the project ID, not its display name, for example `shunt issue show work/ops/42`. A bare number requires `SHUNT_PROJECT` or, for `issue show`, `--project INSTANCE/PROJECT`. A qualified reference supplies the project. For a UUID, select `instance/project` with `--project` or `SHUNT_PROJECT`. A numbered `issue show` makes one request to `GET /v1/projects/{project_id}/issues/{number}`. The scoped detail and edit API also accepts an issue UUID.

```sh
issue list --number 1 --output table
state=$(issue show "$id" | jq -er .workflow_state)
issue list --search 'review checklist' --state "$state" --workflow-revision 2 --limit 10
SHUNT_API_KEY="$user_key" SHUNT_SERVER="$url" "$bin" --project work/default issue list --number 1 --json
```

Search matches a literal substring of the title with ASCII case folding. Supply 1 to 256 bytes of search text. State IDs match exactly. Combine filters to narrow the result. Select the owner project using the top-level `--project` flag or `SHUNT_PROJECT`. The HTTP form is `GET /v1/projects/{project_id}/issues` with `number`, `search`, `state`, `workflow_revision`, `limit` and `cursor` as optional query parameters.

Pages return up to 32 items in ascending issue-number order. For smaller pages, set a limit between 1 and 32. Each request examines at most 128 issue records with one lookahead. Pass the printed cursor, or `next_cursor` in JSON, to `--cursor` with the same filters to continue. An empty page can still have a cursor. If the list prints no cursor or returns a null `next_cursor`, the scan has ended. The first request fixes the largest issue number in the scan. Later pages read the current values of those issues, so edits or transitions can change which records match.

## Read an issue by project

An owner can get the issue detail with `GET /v1/projects/{project_id}/issues/{issue}`. The project must be an ID, not a display name. The issue can be a UUID or its positive number in that project.

A live run can use `GET /v1/projects/auto/issues/{issue}?run_id={run_id}&execution_id={execution_id}` with its run key. Shunt uses the admitted execution's project and returns the same issue fields as the unqualified run read. For a human request, select the actual project ID. The ID `auto` is reserved; a project can still use it as its display name.

## Create an issue

```sh
SHUNT_API_KEY="$user_key" SHUNT_SERVER="$url" "$bin" --project work/default issue create --title 'Review the checklist'
```

Supply a title and, optionally, a Markdown description of at most 8,192 bytes. Pass literal text with `--description` or read exact UTF-8 text from standard input with `--description -`, for example:

```sh
SHUNT_API_KEY="$user_key" SHUNT_SERVER="$url" "$bin" --project work/default issue create --title 'Review the checklist' --description - < checklist.md
```

The same flags apply to issues created by runs. `issue show` exposes both fields; `issue list` shows the title only.

The same project selection applies to `issue create`. The HTTP form is `POST /v1/projects/{project_id}/issues`. A direct member can pass `--workflow-id UUID` (JSON `workflow_id`) to start an issue in another active workflow in the instance. Omit it to use the project default. Creation uses the initial state of the current definition; it does not accept a revision override. An exact retry returns the original issue even if the default or definition changes. An unknown project returns HTTP 404 before the server looks up a receipt or creates an issue.

For `--blocked-by`, `--blocks`, and `--duplicate-of`, a bare number refers to the project where the issue is created. Qualified numbers and issue UUIDs must identify issues in that same project.

## Edit an issue title

Read the current issue version with `issue show`. Use the direct user key to replace the title at that version. The description is unchanged.

```sh
SHUNT_SERVER="$url" SHUNT_PROJECT=work/default "$bin" issue edit "$id" --title 'Review the updated checklist' --base-version "$version"
```

The HTTP equivalent is `PATCH /v1/projects/{project}/issues/{issue}` with a project ID and issue UUID or number. It takes `task` (title), `description`, or both. An omitted field stays unchanged, and an empty description clears it. The optional `base_version` guards the edit against stale observations. Success returns HTTP 204, advances the issue version, and records `issue_edited`. If the version changed, the server returns HTTP 409. After a conflict or lost response, use the same selected `issue show` or the corresponding project-qualified GET to inspect the current title and version before deciding whether to edit again. An edit invalidates a previously observed candidate. Read the queue again before claiming the issue.

## Add, read, and edit issue comments

For owner access, use the direct user key. Set `id` to the `issue_id` returned by `issue create` or `issue list --json`, `version` to the version you observed in `issue show`, and `request_id` to a new UUID you can keep for retries.

```sh
SHUNT_SERVER="$url" SHUNT_PROJECT=work/default "$bin" issue comment "$id" --base-version "$version" --request-id "$request_id" --body 'Reviewed the updated checklist.'
SHUNT_SERVER="$url" SHUNT_PROJECT=work/default "$bin" issue comments "$id"
```

Use `INSTANCE/PROJECT/NUMBER` for either command, or set `SHUNT_PROJECT` and pass the issue number. The HTTP route for a selected project is `/v1/projects/{project}/issues/{issue}/comments`. It takes the project ID and an issue number or UUID. Numbered comment commands send one request. For a UUID, select the project with `--project` or `SHUNT_PROJECT`.

Use `--body -` to read a comment from a file redirection, pipe, or heredoc. For example, replace the text argument above with `--body - < note.txt`. Standard input must be noninteractive UTF-8 and at most 4096 bytes. It must contain nonblank text and no NUL bytes. The command preserves whitespace, including a final newline. Use `--body=-text` for an argument beginning with a dash. An argument such as `--body '@note.txt'` posts the literal text.

Omit `--base-version` for an observation that does not depend on the issue version you saw. Every successful new append advances the issue version and records `comment_added`. The comment body is available through the owner’s comment read. Activity carries the change and its metadata.

The HTTP equivalent is `POST /v1/projects/{project}/issues/{id}/comments` with `body`, `request_id`, and optional `base_version`. The body can contain up to 4096 UTF-8 bytes. After a lost response, retry with the same issue, request ID, body, and version (or omit it again). An exact retry returns the original version and activity sequence. A stale new write or a changed request with the same ID returns HTTP 409.

`GET /v1/projects/{project}/issues/{id}/comments` returns up to 32 comments in ascending issue version order. To continue, pass `next_after` as `--after` or the HTTP query parameter `after`. A null value means the page reached the current end. A restored server retains existing comments and allows owner comments while dispatch is held.

A direct member can edit a comment they wrote, including after rotating their
key. Take the comment's `issue_version` and `revision` from `issue comments`.
Use the original `issue_version` to identify the comment and the current
`revision` as `--base-revision`. Both commands take a `INSTANCE/PROJECT/NUMBER` reference.
For a UUID or bare number, select the project with `--project` or
`SHUNT_PROJECT`. An explicit project must match a qualified reference.

```sh
shunt issue comment-edit work/ops/42 6 --base-revision 1 --body 'Corrected note'
shunt issue comment-history work/ops/42 6
```

The edit sends `PATCH /v1/projects/{project}/issues/{issue}/comments/{comment}`
with `body`, `request_id` and `base_revision`. Each successful edit advances
the issue version and records `comment_edited`, but does not move the comment
in the list. Retry with the same request ID, revision and body to recover the
original edit receipt. An archived project rejects new edits, not exact
retries by the author.

Direct members can request `GET /v1/projects/{project}/issues/{issue}/comments/{comment}/history`.
Revision 1 is the original body. History returns up to 32 immutable revisions
in order; pass `next_after` as `--after` or the HTTP query parameter `after`.
Run keys can still read the displayed comment where they could read it before,
but cannot edit comments or read the revision history.

Inside an admitted executor, use `"$SHUNT_AGENT_CLI" issue show "$id"` and
`"$SHUNT_AGENT_CLI" issue comment "$id" --base-version "$version" --request-id "$request_id" --body 'Reviewed the checklist.'`.
You can also use numbers in the run’s project. The CLI uses `auto` for a bare number; only an admitted run can use that project alias. `issue show --run` remains an owner command and is unavailable in agent mode.
For these commands, a run key in `SHUNT_API_KEY` or either agent ID variable selects agent mode. Supply the run key and both IDs. The executor sets them automatically. For owner mode use the owner key and leave both agent ID variables unset.

An admitted agent can also use its run bearer with `GET /v1/issues/{id}` and
`POST /v1/issues/{id}/comments`. Supply `run_id` and `execution_id` together as
query parameters. The issue UUID must belong to the run's project. The read
returns issue fields and whether this run holds a live claim. An active claim
does not block an otherwise authorized comment. A restore hold blocks agent
comments, including replays. An authorized execution can replay its exact
request without appending another comment.

## Reaffirm artifact evidence

Use the direct owner key to reaffirm the current artifact version for a
name. Read the issue version and use the exact source UUID. Use the latest
publication for that name, regardless of its kind. For a pull-request reference,
reaffirmation stores the same URL without opening it; it does not verify the PR.

```bash
shunt --project work/ops artifact reaffirm "$issue" "$name" "$source_version" \
  --base-version "$issue_version" --request-id "$request_id"
```

The command appends a version with the same content in the current state visit.
Use its returned `version_id` and `issue_version` for subsequent actions. The
workflow state and earlier evidence pins stay intact. If the response is lost,
send the same issue, name, source UUID, base version, and request UUID to get the
original receipt. The HTTP equivalent is
`POST /v1/projects/{project}/issues/{id}/artifacts/reaffirm` with JSON fields `name`,
`source_version`, `base_version`, and `request_id`.

To reaffirm an artifact in a selected project, use `INSTANCE/PROJECT/NUMBER` or set `SHUNT_PROJECT` and pass the issue number. The HTTP route is `POST /v1/projects/{project}/issues/{issue}/artifacts/reaffirm` with the project ID and an issue number or UUID. For a UUID, select the project with `--project` or `SHUNT_PROJECT`. An archived project allows exact retries, but not new reaffirmations.

## Follow qualified project activity

An integration with a current explicit grant can open `GET /v1/projects/{project}/activity` for a selected project. Send its integration bearer on every connection. A fresh connection sends one complete snapshot frame. Apply the whole frame before saving its SSE event ID. Reconnect with that ID in `Last-Event-ID` to receive later scoped pages. The ID is opaque, and this endpoint takes no query parameters.

The server accepts up to four qualified streams at once, including snapshot preparation. Snapshot reads examine up to 8,192 routed candidates and return up to 1,024 issues in a frame capped at 256 KiB. Replay frames contain up to 64 events and are capped at 16 KiB. A snapshot that exceeds a bound is refused before streaming. Idle polls send no progress checkpoint. The separate compatibility stream at `/v1/activity` still serves the instance’s `default` project with numeric checkpoints.

The server checks the grant on each read and again before yielding a prepared frame. Withdrawal or a restore hold closes the stream at the next check. A frame already handed to HTTP delivery can still arrive. Resume IDs have no clock expiry. They depend on the current credential, grant, server seed, and retained position. A fresh grant after withdrawal or restore requires a new snapshot.

## Watch one issue during a run

Use `shunt issue watch ISSUE` to follow changes to an issue the current execution can read, even without a claim. Use `--snapshot` to print the current issue first, `--after 0` to replay visible history, or `--after TOKEN` to resume. The HTTP equivalent is one request to `GET /v1/projects/{project}/issues/{issue}/activity` with the run key and query parameters `run_id`, `execution_id`, and optional `snapshot` and `after`. Use `auto` for the run's project. An explicit project ID must match, and the issue path accepts UUID or project-local number.

The CLI prints one JSON object per line. The stream starts with `opened` or `snapshot`, then emits `replay` and `tail` changes. Save each `checkpoint.through` token after processing the preceding change. For a live-only subscription, the opening `high_water` token is also a starting point. Tokens are opaque and only work for the same issue and execution. Do not use the opening token to skip replay. The stream excludes private runner, peer claim, and consent details. Other issues do not generate checkpoints. Loss of access closes the stream; an interrupted read fails the command, so reconnect from the last saved checkpoint.

## Take a workflow action

Inside the executor, run `"$SHUNT_AGENT_CLI" issue actions "$issue_uuid"` to read the task, issue version, workflow revision, state entry, and available actions for a live claim. The HTTP equivalent is `GET /v1/agents/{id}/issues/{issue}/workflow?execution_id=UUID` with the run key. The claim must belong to that live execution and still hold the current state entry. Run action commands also accept a bare issue number in the run’s project or that project’s `INSTANCE/PROJECT/NUMBER`. Send a number in the issue path and, if supplied, the matching project ID in the `project` query parameter.

Post to `/v1/agents/{id}/issues/{issue}/action` with `execution_id`, the named `action`, and a `body` containing the observed `base_version`, `workflow_revision`, and the ordered `evidence_versions` array for gated actions. `issue transition ISSUE ACTION` requires `--base-version` and `--workflow-revision`. Repeat `--evidence-version UUID` for each satisfied gate shown by `issue actions`, in definition order. An action that changes the state ends that claim. An exact replay with the original revision returns the committed result while the same execution remains authorized.

A gated action requires the latest version of the exact artifact name on the issue, published during the current state visit. The latest publication must match the configured kind and, for file or text evidence, the declared media-type prefix when specified. A newer publication of the wrong kind does not fall back to an older one. After returning to a state, publish the evidence again and read the new issue version before taking the action. Earlier versions remain available through exact downloads.

For external workflow inspection and actions, use an `instance/project/number` reference, or select `instance/project` explicitly for an issue UUID or bare number. The integration must have a grant and the current route.

For a ready issue routed to the external actor, set `SHUNT_API_KEY` to the integration key. Read `issue actions` with the selected project and pass the observed issue version and workflow revision to `issue transition`. Set `action` to a name from `available_actions` in the inspection. If the action requires evidence, read its `artifact_gates` preflight from the same observation. Supply one `--evidence-version UUID` for each satisfied gate, in definition order. The server checks the set against the current named versions and pins it atomically. A gate conflict returns the same typed status details. Owner issue inspection lists the pinned versions under `transition_evidence.artifacts` in definition order.

```bash
observation=$(SHUNT_API_KEY="$external_key" SHUNT_SERVER="$url" "$bin" --project work/default issue actions "$id")
SHUNT_API_KEY="$external_key" SHUNT_SERVER="$url" "$bin" --project work/default issue transition "$id" "$action" \
    --base-version "$(jq -er .version <<< "$observation")" \
    --workflow-revision "$(jq -er .workflow_revision <<< "$observation")"
```

The HTTP form uses the same observations with `POST /v1/integration/projects/{project}/issues/{id}/transition/{action}`. The server checks that the current route and workflow authorize the named integration before applying the action. On HTTP 409, inspect again before deciding whether to retry.

For an active issue routed to a person, set `SHUNT_API_KEY` to that user's key. Use `INSTANCE/PROJECT/NUMBER`, a number with `SHUNT_PROJECT`, or `--project` with a number or UUID. Inspect and transition the issue as follows:

```sh
shunt issue actions work/ops/1
shunt issue transition work/ops/1 accept --base-version "$version" --workflow-revision "$revision"
```

Use the observed versions and exact action name. Pass one `--evidence-version UUID` per required artifact in definition order. Shunt checks the current destination in the same transaction as the action; a prior inspection does not authorize a user after rerouting. Pausing agent pickup does not stop routed users. Blocking, parking, archive, and a restore hold prevent an ordinary action.

The direct-user HTTP endpoints are `GET /v1/projects/{project}/issues/{id}/workflow` and `POST /v1/projects/{project}/issues/{id}/transition/{action}`. Both accept an issue UUID or number. The direct-user response has a null `route_decision`. Each CLI command sends one request.

Backlog and terminal issues stay outside normal route queues. Use `shunt issue actions work/ops/1` to inspect a configured backlog activation or terminal reopening action, then `shunt issue transition work/ops/1 ACTION` with the observed versions and any required evidence. Neither action needs a route. Reopening can block dependent issues again. No actions are offered for archived projects or while dispatch is held after restore.

Workflow states use UUIDs. The fixture above uses the checked-in default workflow.

## Move an issue directly

Direct members and explicitly authorized external actors can move an issue to a different backlog, active, or terminal state. A move may also change the issue's workflow. Read the issue's current version and choose the destination state UUID from the workflow definition.

```bash
shunt issue move work/ops/42 --state "$destination" --base-version "$version"
shunt issue move work/ops/42 --state "$destination" --base-version "$version" --workflow-id "$target_workflow"
```

Use a project-qualified reference, or select the project with `--project` or `SHUNT_PROJECT`. An external actor must name an authorized project. For a UUID or bare number, select `instance/project`.

Use `POST /v1/projects/{project}/issues/{id}/move` with `state`, `base_version`, and optional `workflow_id`. Omitting the workflow ID keeps the current workflow. Shunt validates both endpoints against the current definitions. The move records the graph revisions and authorization at the time of the change. It starts a new state entry without applying a configured action or artifact gate. An earlier evidence pin remains historical. Any live claim on the issue ends without a strike. Other claims, strikes, parking, and the runner's stop obligation are unchanged. Moving a prerequisite into a terminal state clears it as a blocker. Moving it out of a terminal state restores the blocker. The move does not edit any blocker links. Routing is evaluated again for the new entry.

On a stale move, refresh the observed issue version and check the destination definition before retrying. A restore hold, an archived project, or an issue without an approved workflow entry prevents the move. Rejected qualified moves do not commit recovery changes. If the live claim has already passed its deadline, a successful move records its expiry before the move instead of revoking it.

## Create a shared workflow

Use the direct user key. Prepare a JSON definition with a new workflow UUID, a unique name, and stable state and transition UUIDs. Leave out `revision`. Shunt assigns it on creation.

```bash
SHUNT_SERVER="$url" "$bin" --instance work workflow create workflow.json
```

The HTTP equivalent is `POST /v1/workflows` with the definition as its JSON body. The CLI and API use the same size limits as workflow edits. Retry with the same UUID and graph to recover the original definition and revision. A UUID already used for a different graph returns a conflict. A restore hold prevents fresh creation until activation.

The server records one publication per workflow revision, including bootstrap. Creation leaves the project's default unchanged. To use the new workflow for future issues, [change the project default workflow](#change-the-project-default-workflow).

## Edit a workflow definition

Run `shunt --instance work workflow list` to discover the current definitions, including workflows not selected as a project default. Each item lists its UUID, name, and current revision. When `next_after` is non-null, pass it to `--after` to read the next page.

Use the direct user key. Read the current definition, edit the JSON, and submit the file with its original `id` and `revision`.

```bash
SHUNT_SERVER="$url" "$bin" --instance work workflow show "$workflow_id" > workflow.json
SHUNT_SERVER="$url" "$bin" --instance work workflow edit "$workflow_id" workflow.json
SHUNT_SERVER="$url" "$bin" --instance work workflow show "$workflow_id" --revision "$old_revision"
```

The edit publishes a new revision. Preserve the initial state and the IDs of retained states. A state UUID keeps its category, including when the original workflow re-adds it. Use a fresh UUID for a different category. An edit can remove one noninitial state after clearing its live references and removing its incident transitions. A conflict identifies a remaining reference. Earlier revisions stay readable. If the observed revision is stale, read the current definition before editing again. Issues keep their current entry, and the server refreshes routes for the edited workflow. Inspect the issue or claim again before taking an action.

The CLI writes compact JSON. The edit endpoint allows up to 68,881 bytes for a complete definition. The CLI accepts formatted files up to 275,524 bytes and compacts them before sending.

To retire an unused definition, use the owner key and run `shunt --instance work workflow retire "$workflow_id" --base-revision "$revision"` with the observed current revision. The HTTP equivalent is `DELETE /v1/workflows/{id}?base_revision=N`. A stale revision or a live reference returns HTTP 409. References in archived projects still count. When several projects share a workflow, change every project default and move every current issue off the workflow before retiring it. Explicit historical revision reads and exact workflow-create replay remain available, including during a restore hold. Fresh issue creation and project defaults require a current workflow.

The HTTP equivalents are `GET /v1/workflows/{id}` with optional `revision` and `PUT /v1/workflows/{id}` with the edited definition as its JSON body. An owner can read definitions during a restore hold. Workflow edits resume after restore activation.

## Check the server

Send an unauthenticated `GET /healthz` on the loopback listener to check that the HTTP process responds. Send `GET /readyz` to check that the server can read the registry and each named instance store. Both probes return an empty body and disable caching.

Shunt binds the TCP listener before opening the database and prints the loopback URL after initialization. A TCP connection can succeed before Shunt serves HTTP. Use HTTP 200 from `GET /readyz` as the readiness signal. A busy store or failed read returns 503. Retry a transient 503 before declaring the service unavailable. During shutdown a readiness check can receive 503 or a closed connection. Use a short client timeout for each probe.

Readiness covers the local API. A server can still accept issues and show history while a repository is unavailable or all runner slots are occupied. Inspect the issue's hold reason for dispatch status. A successful probe certifies a read at that instant. Each write still needs its own successful commit.

## Recover an agent run

A registered agent has five minutes to start. On expiry, `agent history` shows `recovery: "launch_timeout"`. The runner can register another run when work and capacity permit.

The executor creates one execution ID before its first start request and reuses it across retries. Log appends and finish reports carry that ID with a `report` body. After a lost finish acknowledgement, resend the same report with the admitted ID and run key to retrieve the recorded receipt. A different execution ID cannot retrieve it.

The runner renews ownership every 20 seconds. If it reports that the matching active executor exited or stopped before an accepted finish, Shunt records `interrupted` and adds one strike for each outstanding claim whose state entry is still current. A repeat report adds no strikes. If ownership lapses without a report while the execution is still active, Shunt also records `interrupted`, but expires the claims without strikes. Use the saved claim outcomes and issue strike counts to distinguish these cases.

On server restart, the same admitted execution has a persisted five-minute window to renew or deliver a retained report. Another restart preserves that deadline.

Check `stop_pending` with `shunt --instance work agent history RUN`. An ordinary finish or owner cancellation can settle the run while the slot remains reserved. The supervising daemon stops and reaps its managed descendants before sending the matching acknowledgement. A replacement daemon cannot certify stop for the former process tree. Leave the slot held while investigating. There is no administrative release command.

For older databases and backups, keep their matching binaries. See [Offline deployment maintenance](guides/backup-and-restore.md).

## Pause runner pickup

With the direct user key, list runners and use the selected runner ID. Inspect its revision before changing pickup.

```sh
shunt runner list
shunt runner show "$runner_id"
shunt runner pause "$runner_id" --base-revision 1
shunt runner resume "$runner_id" --base-revision 2
```

The pause holds new offers, launch reservations, admissions, and claims for that runner across projects. Other runners continue. If pause wins the race with admission, the executor can exit without starting work. The reservation still occupies the slot until a valid start, cancellation, or the existing assignment timeout. Use `shunt --instance work agent cancel RUN` to release an abandoned reservation immediately. An already admitted agent can finish work it has claimed and report completion and stop. Exact retries of committed operations keep their original results. Issue detail reports `runner_pickup_paused` when the matching runners are all paused.

`GET /v1/runners` lists registered runners without credential material. `GET /v1/runners/{id}/pickup` returns `paused`, `revision`, and the active `backoff_until` as Unix seconds (or `null`). `PUT /v1/runners/{id}/pickup` accepts `paused` and `base_revision` and returns only the saved `paused` and `revision` fields. A stale change returns HTTP 409. Resuming does not unpause projects or release a restore hold. The runner's saved setting survives restart and backup/restore.

## Park and resume an issue

Use the direct user key and the version from `shunt issue show work/ops/42`.

```sh
shunt issue park work/ops/42 --base-version N
shunt issue resume work/ops/42 --base-version N
```

Repeated stalls park an issue automatically. Both kinds of parking keep the issue out of the agent and external actor queues. Manual parking adds no strike. A manual park revokes only the issue's current claim; the run and its other claims continue. Resume clears the park and lets the router choose again. An agent needs a fresh claim, and an external actor needs a current route. If the issue parked for both reasons, resume clears both. A manual park remains recorded if the issue closes and later reopens.

An otherwise-ready issue reports `status: parked`, with `hold_reason: manual_park` for a manual park or `retry_parked` for repeated stalls. The separate `manually_parked` field records the owner's choice even when another hold applies. The owner-only `POST /v1/issues/{id}/park` (or its project-qualified path) takes `{"base_version":N}`, like `resume`. Repeating a manual park at the current version returns HTTP 204 without a write; stale versions return HTTP 409. Archived, terminal, and stateless issues cannot be manually parked.

Restore keeps the backup's recorded parks, not later changes on the source. The owner can reapply a newer manual park to an unarchived issue while the restored copy is held. Park does not release that hold, and resume remains blocked until activation.

## Cancel an agent or revoke a claim

Use the direct user key. List runs in the selected instance that still hold a runner slot, then inspect a run before canceling it.

```sh
SHUNT_API_KEY="$user_key" SHUNT_SERVER="$url" "$bin" --instance work agent list
```

`agent list` calls `GET /v1/agents`. Its JSON array shows the run ID, project, workflow, state, runner, model, effort, and status: `assigned`, `running`, or `stop_pending`. A settled run awaiting stop stays in the list until its supervisor acknowledges stop or a fresh daemon starts with the same runner key. Startup releases those settled holds and records an assumed stop; an ordinary stream reconnect does not. Startup does not release active runs or satisfy a restore hold. Completed runs without a stop hold are omitted. A cooling profile appears as a separate `backing_off` entry with its runner, profile, reason, and `retry_at` in UTC Unix seconds. Use `shunt --instance work agent history RUN` to inspect a run after it leaves the list.

```sh
SHUNT_API_KEY="$user_key" SHUNT_SERVER="$url" "$bin" --instance work agent cancel "$run"
```

Cancellation ends the run's authority and revokes its outstanding claims without strikes. Each released issue keeps its current workflow entry and returns to ordinary eligibility checks. An admitted run retains the runner slot until the matching executor and its managed descendants have stopped and the supervising daemon has reported exact stop proof. A replacement daemon cannot verify stop for the prior daemon's process tree.

Use the claim ID from `issue show` to release only one claim on a running agent.

```sh
issue revoke "$id" --claim "$claim"
```

The issue keeps its workflow entry, and the agent keeps its other claims. Cancel uses `POST /v1/agents/{id}/cancel`. With a selected project, revoke uses `POST /v1/projects/{project}/issues/{id}/claims/{claim}/revoke`; the issue and owning run must belong to that project. For a UUID, select its project. A successful request and an exact replay return HTTP 204. Replays of an old run or claim do not change its replacement.

## Resume a parked issue

An issue parks after three consecutive stalls and stays out of both the agent and external actor queues. An accepted finish adds a strike to each outstanding claim still on its current entry. A verified exit or crash of the matching active executor before an accepted finish also adds a strike. Lease expiry, owner cancellation, and claim revocation leave existing strikes unchanged. An agent transition or confirmed blocker handoff clears the issue's strikes.

Use the direct owner key and the version you observed in `issue show`. Set `id` to a project-qualified issue reference such as `work/ops/42`, or select the project for a UUID or bare number.

```bash
version=$(SHUNT_API_KEY="$user_key" SHUNT_SERVER="$url" SHUNT_PROJECT=work/default "$bin" issue show "$id" | jq -er .version)
SHUNT_API_KEY="$user_key" SHUNT_SERVER="$url" SHUNT_PROJECT=work/default "$bin" issue resume "$id" --base-version "$version"
```

Resume clears that issue's strikes, advances its version once, and records `issue_retry_resumed`. The issue keeps its workflow entry and returns to ordinary routing and pickup checks. Resolve open prerequisites before resuming. Resume uses `POST /v1/projects/{project}/issues/{id}/resume` for selected projects. A stale version or a restore hold returns HTTP 409. A stale version on the project-qualified path tells you where to fetch that exact issue. After a lost response, read the current issue and its activity before attempting another resume.

## Declare capacity and launch an agent

For multiple commands, start one daemon with `shunt runner --config runner.toml`. Each profile declares the harness and the model and effort pairs its command can run. The daemon uses one registered runner key and one connection. Example:

```toml
[server]
url = "http://127.0.0.1:3000"

[runner]
key_file = "runner.key"
slots = 2

[profiles.a]
slots = 1
harness = "local-command"
enabled_agents = ["work/default"]
models = [{ model = "fixture-a", effort = "high" }]
command = ["/absolute/path/to/harness-a"]

[profiles.b]
slots = 1
harness = "local-command"
enabled_agents = ["work/ops"]
models = [{ model = "fixture-b", effort = "low" }]
command = ["/absolute/path/to/harness-b"]
```

Set the server URL and register the key before starting the daemon. Relative key paths resolve from the TOML file, and command executables must have absolute paths. Configure matching pairs for each eligible project state. Shunt passes the selected pair to the command in the launch JSON; it does not install or discover models for the command. Restart the daemon to reload the file. Each profile's encoded command configuration must fit in 32 KiB.

To wrap the executor, add the complete command prefix, such as `executor = ["/absolute/path/to/wrapper", "/absolute/path/to/shunt", "execute", "--"]`, to a profile. Shunt appends only the profile's command arguments. Omit `executor` to use the running Shunt binary followed by `execute --`. The wrapper runs before workspace preparation. It receives the run-scoped `SHUNT_API_KEY`, the assigned `SHUNT_PROJECT` (for example, `work/ops`), and the exact names in `SHUNT_WORKFLOW` and `SHUNT_STATE`. It does not receive the registered runner key. Preserve stdin and stdout and finish with `exec "$@"` in a shell wrapper. Use stderr for diagnostics. The executor must consume the input and announce its execution ID within 10 seconds. The profile's `command` runs afterward in the prepared workspace.

Without a TOML file, `shunt runner --enable-agent work/default -- COMMAND` uses one slot and the `local-command/fixed` pair. Repeat `--enable-agent` to include other projects or instances. A selector such as `work` includes every eligible project in that instance, including projects added later. A selector such as `work/ops` includes only that project. Shunt still checks access, consent, routing, and state settings.

The daemon opens `POST /v1/work-availability` with its declaration. The response header `Shunt-Runner-Generation` identifies the active connection. A new connection with the same runner key supersedes it without affecting other runners. Shunt counts both pending and admitted reservations against the selected profile and the daemon, and frees a stopped execution's slot only after the runner verifies the stop.

The internal runner protocol supports declaration replacement with `PUT /v1/runner/declarations/{generation}` and a higher sequence. Both declaration routes accept up to 4 KiB of JSON. A stale generation returns HTTP 409. Changing a declaration does not transfer live capacity to a renamed profile. The JSON declaration and exact workflow/state tuple fixtures are protocol-level test paths, not runner CLI configuration formats.

1. Each availability frame identifies a generation and an instance, project, workflow, and state. An offer reserves no issue.
2. The runner posts the observation as `available` with a request UUID in `request` to `POST /v1/agent-launches`. Registration uses a permitted model and effort pair with room in both the profile and the daemon, reserves one slot, and returns the run key, selected profile, and assignment metadata. An authorized retry on the active connection with the same request ID, project, workflow, and state returns the same live run.
3. The executor admits the run at `POST /v1/runs/{id}/start` with its execution ID. It reads the frozen launch with `GET /v1/runs/{id}/launch?execution_id=UUID`. Start can return HTTP 503 if there is no longer eligible work for that state or capacity cannot support the registered pair. A run that has started retains its reservation until verified stop.
4. The admitted command reads `issue queue`, chooses a candidate, and sends the complete candidate to `issue claim --candidate`. A candidate contains the issue UUID, issue number, version, and display title. The title does not affect claim validation. The server checks the observed version and current route and eligibility when committing the claim. It records the state entry itself. A route change alone leaves the candidate usable if the issue becomes eligible for that agent again at the same version. Re-entry advances the issue version, so an earlier candidate is stale. Use the same request ID and candidate to retry a claim after a lost response. An agent can hold multiple claims on its slot.

Use `issue list --claimed` with a run key to list your outstanding claims in acquisition order. The CLI sends one request to `GET /v1/issues` at the deployment origin, with `run_id`, `execution_id`, `claimed=true`, and any list filters. The usual filters and JSON output still apply. Continue with `--claimed --cursor` and the same filters. Later pages stay within the first page's claim horizon: new claims do not appear, released claims disappear, and visible issue details reflect their current values. The server rejects a cursor for another execution, another filter, or an ordinary issue list.

When the local daemon runs several agents, each has a separate supervisor. One does not acknowledge a stop for another. If a supervisor disappears, the daemon stops accepting work and reaps its adopted children without stopping healthy siblings. The missing supervisor’s reservation stays held. If the daemon disappears but a supervisor survives, that supervisor stops and reaps its own executor before reporting the exact stop. A replacement daemon cannot certify the former process tree.

The trusted command receives the launch JSON on stdin and a run-scoped credential in its environment. Keep that credential out of logs and any untrusted subprocess.

## Instance routing policy

Use the direct user key to read or replace the current policy at `/v1/policy`. The tracer installs a Rego destination with `package shunt.routing`. Ready issues show `hold_reason: "missing_policy"` until a program is installed. Invalid or undefined destinations also leave issues held. Inspect the issue with `issue show`. An owner can still read and edit issues while routing is held.

Return a nonempty ordered `pairs` list with each agent destination. Shunt uses the first routed pair available on the requesting runner. Match `input.project.id` and `input.state.id` to control a particular queue. To disable agent pickup for those issues, withhold the agent destination. A route edit affects fresh launches and claims, not committed claims or exact replays. A pending reservation still holds the slot until cancellation or expiry; an admitted execution also retains its verified-stop obligation.


A successful replacement returns its revision and source. HTTP 409 means the base revision is stale. Read the current policy and reconsider the edit. Rejected source returns HTTP 422 and preserves the installed policy. After an interrupted response, read the installed revision and source before retrying. The [destination language reference](../crates/policy/README.md#destination-routing) describes the evaluator.

## Direct blockers

Use the direct user key to create and edit blocking relations. Pass the blocker first and the blocked issue second. In the existing shell, set `p` to the prerequisite and `d` to the issue it blocks. Each can be a project-local issue number, a qualified reference such as `"work/ops/42"`, or a UUID.

```bash
issue block "$p" "$d"
issue show "$p"
issue show "$d"
issue unblock "$p" "$d"
```

At creation, repeat `--blocked-by ID` for prerequisites and `--blocks ID` for existing dependents. Shunt commits the new issue and the complete set of links together. Reuse the request ID and the same task and sets after a lost response. A retry returns the original issue ID even if someone later edits its links. Repeated additions and absent removals succeed silently. A cycle or self-link fails the whole write.

The direct owner can add or remove a blocker between existing issues in two projects in this instance. Both projects must be open for an actual edit. Initial links stay in the new issue’s project. Duplicate edits stay within one project. With the run key and admitted execution's environment, use the same commands. Both endpoints must be in the run's project, and the run must have a live claim on at least one of them. The server finds that claim; the CLI does not need its ID.

For HTTP, use `PUT` or `DELETE` on `/v1/issues/{dependent}/blockers/{prerequisite}`. For a numbered owner operand, also send its project ID as `dependent_project` or `prerequisite_project` in the query. Shunt resolves both operands in the write request. A run can also use bare numbers in its own project. If it sends a project ID for either operand, that ID must match the run’s project or be `auto`. It sends `run_id` and `execution_id` in the query and its run key in the authorization header. The server checks authority even for repeated additions or absent removals. A restore hold prevents the write.

With an admitted run key, use `shunt issue show 42` before claiming an issue. The `blocked_by` list pairs each direct prerequisite’s `issue_id` with its `canonical_issue_id`. The `blocks` list contains direct dependent UUIDs. Each list shows up to 32 links in the run’s project, ordered by direct issue UUID. Check `blocked_by_truncated` and `blocks_truncated` for more visible links. A prerequisite in another project can make `effective_status` report `blocked` even when `blocked_by` is empty.

Owner issue detail lists each declared prerequisite in `blockers`, with its current canonical issue and effective completion, in prerequisite-ID order. The `blocks` field lists UUIDs of issues that directly name this issue as a prerequisite. These are declared links, so a link to a duplicate alias appears on that alias. The list contains at most 32 UUIDs in ascending order. If more direct dependents exist, `blocks_truncated` is true.

A prerequisite clears its hold when the canonical issue reaches its terminal state. The dependent stays out of the agent queue while a prerequisite is open. A registered agent cannot start for a state with no remaining eligible candidates. An existing claim retains its execution ownership. The issue can still show the active claim and the blocker. A blocker edit earns no workflow progress. An archived dependent displays its prerequisite’s current completion without advancing the dependent version or activity. Unarchive refreshes the observations of dependents with cross-project prerequisites and leaves pickup paused.

## Duplicate issues

Only an issue without a duplicate target can enter an agent queue. If A points to B and B points to C, C is the canonical issue for both aliases. Each alias keeps its own workflow, prerequisites and run history. A prerequisite declared only on A does not hold C.

Use the direct user key for issues in a selected project. Operands accept UUIDs or `INSTANCE/PROJECT/NUMBER`; bare numbers use `SHUNT_PROJECT`. Each numbered operand selects its project independently, and all operands must belong to the same project. The owner CLI sends the operands in one write request; the server looks up the numbers. With references in `alias`, `first` and `second`, run these commands in the guide's shell.

```bash
issue duplicate add "$alias" "$first"
issue duplicate move "$alias" "$first" "$second"
issue show "$alias"
issue duplicate remove "$alias" "$second"
```

With a run key, use UUIDs, bare numbers, or `INSTANCE/PROJECT/NUMBER` from the run’s project. The CLI makes one request and uses `auto` when the alias does not name the project. Add and remove require a live claim on either endpoint in its current state entry. Move requires a live claim on the alias or live claims on both the old and new direct targets.

To create an alias, include `--duplicate-of ID` with the task and any initial blocker links. A create retry must use the original declared target. The server commits the issue and all its links together.

A move requires the observed direct target. Repeating a move that has already reached its destination succeeds silently. A different current target returns HTTP 409. Removing a pair that is already absent succeeds silently and preserves any replacement. Each write checks for cycles through both kinds of relation and rejects a blocking edge whose endpoints would resolve to the same canonical issue.

Inspect `duplicate_of` for the declared pointer. Each entry in `blockers` has a declared `issue_id`, a `canonical_issue_id` and a `complete` flag. An edit records the relation change under one activity sequence. The alias, the old and new direct targets, and any issue whose displayed blocker rows changed advance once each. Their workflow entry versions stay fixed. Offline verification checks the editor’s claim and any required claims on the recorded direct endpoints at that sequence. It does not replay the graph edit or detect an omitted endpoint projection.

Changing a duplicate can remove an issue or a dependent from an agent queue. An admitted execution can still report its result and must provide verified stop before the runner slot is free. Editing a relation earns no run progress.

## Propose work, review it and confirm a handoff

The trusted executor-side client uses the run key in `SHUNT_API_KEY` and the injected `SHUNT_AGENT_RUN` and `SHUNT_AGENT_EXECUTION`. Keep the credential within the trusted command and its Shunt client. Set `issue_uuid` to an issue you want the new issue to block. Set `request_id` to a fresh UUID.

```bash
SHUNT_SERVER="$url" "$bin" issue create --request-id "$request_id" \
    --title 'Review this proposed prerequisite' --blocks "$issue_uuid"
```

Save the returned issue ID. Use `--blocked-by` for an existing prerequisite, or omit both flags for a standalone issue. Both flags accept an issue UUID, a bare number in the run’s project, or `INSTANCE/PROJECT/NUMBER` in that same project. Neither requires a claim. Retry with the same request ID and fields to recover the original issue while the run remains authorized.

Each child starts in quarantine. A member or an explicitly authorized integration reviews the child at the version they inspected. Set `decision` to `approve` or `reject` and use that child’s ID and version.

```bash
issue "$decision" "$child" --base-version "$child_version"
```

Use `INSTANCE/PROJECT/NUMBER` or select a project for a UUID. Use `POST /v1/projects/{project}/issues/{id}/review` with `decision` and `base_version`. This endpoint also accepts an integration with `review-proposals` in that project.

Approval starts the proposal’s first workflow entry in the current initial state. Rejection retains the issue and withdraws its blocking effect, including through aliases. A withdrawn blocker row has `withdrawn: true`. Its `complete` field still describes the canonical issue’s workflow. Review records the direct user or named integration and does not change execution consent. A second decision returns HTTP 409.

To hand work off, inspect the current parent version through `issue actions "$issue_uuid"`. The `has_effective_blocker` field includes blockers in other projects. The `effective_blockers` list shows only blockers whose declared and canonical issues are both in the run’s project. Confirm before finish. A bare issue number uses the run’s project; a qualified number must name that same project. Numbered handoff sends one request.

```bash
SHUNT_SERVER="$url" "$bin" issue handoff "$issue_uuid" --base-version "$parent_version"
```

Use the issue reference and version you observed. The command reads `SHUNT_AGENT_RUN`, `SHUNT_AGENT_EXECUTION`, and a run key in `SHUNT_API_KEY` from the agent environment. The HTTP equivalent is `POST /v1/agents/{run}/issues/{issue}/handoff` with `execution_id` and `base_version`. The path takes a UUID or bare number, with an optional `project` query parameter naming the run’s project.

A handoff records the effective blockers and releases that claim in one transaction, including when every blocker is in another project. The agent receipt lists only the blocker pairs visible in its project. If any pairs were omitted, the receipt includes `has_hidden_blocker: true`. An identical retry while the run remains active returns the same projected receipt after blockers clear. Owner history retains the full recorded proof. An ordinary finish credits the handoff as progress even if the process exits with an error. Inspect the claim’s `handoff` in `agent history` or `issue show --run`.

Use `shunt --instance work agent history "$run_id"` to inspect the run’s stable `project_id`, requested model and effort, claim outcomes, logs, and settlement. `runner_name` and `harness` are launch-time values. The runner declares a bounded harness ID on each model/effort pair; the built-in local command declares `local-command`. This records the runner's configuration, not a verified provider identity or an executable path. The `issue show --run` response includes the same project ID in `run.project_id`. `issue show` lists up to 32 entries in `recent_claims`. Its `--run` option and `issue usage "$issue_id" --run "$run_id"` require that the run claimed that issue. Both accept the same project-qualified references and shell default as plain owner `issue show`. For a numbered issue reference, the CLI reads history in one request via `GET /v1/projects/{project}/issues/{number}/runs/{run_id}` and usage via the same path with `/usage` appended. Both reads require the issue and run to belong to that project and the run to have claimed that issue. Select the project for a UUID. The usage response returns `usage_scope: "agent_run"`, which identifies the run as the unit of reporting. The report's own `usage.scope` carries provider or harness measurement scope. A run with several claims can be inspected through each claimed issue. These reads return the same run-level report with no per-issue allocation. Usage is null unless a finish includes accepted usage. Unknown counters are null, and a reported zero remains zero. The original JSON is preserved in `usage.raw` and is limited to 16 KiB at ingestion.

The executor passes a fresh `SHUNT_USAGE_FILE` path to the trusted command for each attempt. Write the complete JSON report there before the command exits, including on a nonzero exit. The executor reads the report and removes its temporary capture directory on normal exit. The daemon removes the attempt directory after it verifies that the execution tree has stopped. This also covers an executor killed while the daemon remains in control. A missing, invalid or oversized report leaves usage unknown. Keep credentials out of the report.

Loss of the daemon or host before cleanup, failure to verify local stop, or a filesystem error can leave a private `shunt-usage-<run-id>-<suffix>` directory in the daemon's temporary directory (`$TMPDIR`, or `/tmp` when unset). After you confirm that the original executor and all its descendants have stopped, remove only the directory owned by the runner account that matches the affected run ID. At daemon startup, Shunt releases settled capacity holds for the same runner and key; this does not clean up the old directory or confirm that a process stopped.

### Export settled agent runs by time

Use the direct user key with `usage export` to extract usage and settlements. Set `SHUNT_PROJECT` or put `--project` with `instance/project` before `usage`.

```sh
SHUNT_SERVER="$url" SHUNT_PROJECT=work/default "$bin" usage export --since 1767225600 --until 1767312000
SHUNT_SERVER="$url" "$bin" --project work/ops usage export --since 1767225600 --until 1767312000
```

The time window uses Unix seconds in UTC and includes the start but excludes the end. The settlement event supplies the timestamp. Rows follow settlement time, then activity sequence, then run ID. Each row includes a run ID, settlement timestamp, outcome or recovery reason, and recorded usage with `usage_scope: "agent_run"`. There is one row per settled run. Runs without accepted usage have a null usage value. Keep the raw report and its scope when processing cumulative counters.

The API is `GET /v1/projects/{project}/runs/usage` with a stable project ID. It uses the query parameters `since` and `until` and return an `items` array and `next_cursor`. Pass that cursor with the same project and time bounds to continue. Each page returns up to 32 settled runs. The query uses an index to seek directly into the time window. A null cursor ends the export. The first page fixes the last activity sequence, so subsequent pages exclude settlements committed after the scan began.

## Attach issue evidence

```sh
SHUNT_SERVER="$url" SHUNT_PROJECT=work/default "$bin" artifact attach "$id" test-output --file ./result.txt \
    --base-version "$issue_version" --request-id "$request_id"
SHUNT_SERVER="$url" SHUNT_PROJECT=work/default "$bin" artifact list "$id"
SHUNT_SERVER="$url" SHUNT_PROJECT=work/default "$bin" artifact current "$id" test-output
SHUNT_SERVER="$url" SHUNT_PROJECT=work/default "$bin" artifact show "$id" test-output --json
SHUNT_SERVER="$url" SHUNT_PROJECT=work/default "$bin" artifact get "$id" test-output --out ./saved-result.txt
SHUNT_SERVER="$url" SHUNT_PROJECT=work/default "$bin" artifact get "$id" test-output --version 1 --out ./earlier-result.txt
```

Each exact name on an issue has one history, numbered from 1. Attaching or reaffirming appends a version, even when the new value has a different kind. The receipt includes `version` (the number for this name), `version_id` (the immutable UUID for workflow evidence), and `issue_version` at publication. Use the current issue version from `issue show` when attaching. Keep the request UUID to recover the same receipt after a lost response. An exact retry keeps its number. A changed request, including reuse of the request ID for a different source kind, or a stale issue version returns HTTP 409.

Pass one source to `artifact attach`: `--file PATH` (up to 64 KiB), `--folder DIR` (owner only), `--text` (UTF-8 from stdin), `--link URL`, or `--pull-request URL`. Links require absolute HTTP(S) URLs without user information. Pull request references require HTTPS. Shunt stores URLs as supplied and does not open them. Use `--content-type` for file or text evidence. Text defaults to `text/plain`.

An admitted run can read current and historical artifacts, including folder contents, on any issue in its project without a claim. Use `artifact list`, `show`, `current`, or `get` with the same issue references as `issue show`. The CLI sends the run key and both `run_id` and `execution_id` on each GET. It resolves the version once, then downloads that exact file or the folder manifest and each member. Each request must still be authorized.

An admitted agent can attach a non-folder artifact using its live claim, an issue reference in its project, and the current issue version. An exact retry requires that same claim to remain live. Use a fresh request ID for evidence under a later claim.

### Inspect and download a version

Owner commands accept `INSTANCE/PROJECT/NUMBER`. A bare number uses `SHUNT_PROJECT`. Select the project for a UUID. Numbered metadata commands send one request. File and folder transfers use the issue reference in their existing requests: upload still sends the content, and download still fetches the chosen version and its bytes or manifest and members.

`artifact list` returns up to 32 names in ascending order. Pass `next_after` to `--after` for the next page. `artifact show` returns the current version and up to 32 older versions in descending numeric order. Pass `next_before` to `--before` for the next page. Only `show` prints folder manifests. List and show return JSON by default; pass `--output table` for a human-readable view.

`artifact get` downloads the current version by default. Use `--version` with a positive number to select an older version. Pass a fresh path to `--out`: Shunt creates a file for file, text, and URL artifacts, or a directory for folder snapshots. An existing path stays intact.

The owner API resolves metadata at `GET /v1/projects/{project}/issues/{id}/artifacts?name=...` with optional numeric `version`. List names at `/artifacts/names` with optional `after`, or read history at `/artifacts/versions` with `name` and optional `before`. To read immutable contents, use the returned `version_id` at `/artifacts/{version_id}`, or use `/folders/{version_id}` and `/folders/{version_id}/member?path=...` for a folder’s manifest and members.

### Attach and retrieve a folder snapshot

```sh
SHUNT_SERVER="$url" SHUNT_PROJECT=work/default "$bin" artifact attach "$id" proof --folder ./results \
    --base-version "$issue_version" --request-id "$request_id"
SHUNT_SERVER="$url" SHUNT_PROJECT=work/default "$bin" artifact show "$id" proof
SHUNT_SERVER="$url" SHUNT_PROJECT=work/default "$bin" artifact get "$id" proof --version 1 --out ./saved-proof
```

On Linux with procfs at `/proc`, choose a source directory you control and keep it stable during the upload. Shunt snapshots regular files, including dotfiles and empty files. It rejects symlinks, special files, empty directories, and invalid paths. Download requires an existing parent directory you control, on a case-sensitive filesystem with no-replace rename. Shunt validates the manifest, checks every member's length and SHA-256, and publishes the complete directory without replacing anything.

For an HTTP upload, POST to the selected issue’s `/folders` path using the owner key and the `name`, `base_version`, and `request_id` query parameters. Send a JSON object with a `files` array. Each file has an `entry` with `path`, `bytes`, and lowercase `sha256`, and a `content_base64` string with standard padded Base64. Paths are case-sensitive and relative, with ASCII letters, digits, periods, underscores, and hyphens in each slash-separated component. The limits are 16 files, 64 KiB per file, 256 KiB total decoded content, and 512 KiB on the wire.

Offline backup includes all versions and validates their numbering, content hashes, folder manifests, and member lengths. Equal file bytes share one blob.

## Create and list projects

Use the direct owner key. Run `shunt --instance work project list` to see project IDs, names, and default workflows. Names may contain 1 to 512 UTF-8 bytes. Shunt preserves case and spaces. Continue with `--after` using the returned `next_after` when present. To create a project, first inspect the shared workflow definition to get its current revision.

```sh
shunt project create work/ops --name 'Ops / Night Shift' --workflow-id "$workflow_id" --workflow-revision "$revision"
shunt --project work/ops issue list
```

## Select an owner project

Set `SHUNT_PROJECT=work/ops` for a local CLI default. Project IDs are references; names are labels. An explicit `--project work/ops` overrides the environment on commands that accept it. An `instance/project/number` issue operand supplies the project directly. Use `shunt --instance work project list` to find project IDs. There is no server-selected default for a human request: even the bootstrap project is selected as `work/default`.

With a run key, use an issue UUID, a bare number, or a qualified number that matches the admitted instance and project. `SHUNT_PROJECT` does not change that scope. A numbered `issue show` without a selector uses the run-only `auto` path. An explicit `--project work/ops` for `issue show` must also match the admitted scope. Integration actions and transitions can use the explicit qualified paths; the compatibility workflow activity stream still takes issue UUIDs in the explicitly selected instance.

Use `--instance work` for instance-wide workflow, integration, membership grant, and agent commands. Runner registry commands, member account key management, and offline deployment maintenance do not use that selector.

## Change the project default workflow

Use the direct owner key. Run `shunt --project INSTANCE/PROJECT project show` to read `default_workflow_id` and `default_workflow_revision`. Run `shunt --project INSTANCE/PROJECT project set-default-workflow WORKFLOW_ID --base-revision N` with that revision and an installed workflow ID. The selector takes `instance/project`. Omitting it uses `SHUNT_PROJECT`. If the revision is stale, inspect the project again. A restore hold prevents changing the default until activation.

New owner-created issues use the current revision of the project default. Existing issues keep their workflow, current state, and claim. To retry a create, reuse its request ID, project, task, and links.

The HTTP update uses `PUT /v1/projects/{project_id}/default-workflow` with `base_revision` and `workflow_id`.

## Manage integration project access

Use the owner key to manage one named actor's explicit project grant:

```sh
shunt --instance work integration grant show tracer
shunt --instance work integration grant set tracer ops --capability direct-move --base-version VERSION
shunt --instance work integration grant set tracer --all --base-version VERSION
shunt --instance work integration grant revoke tracer --base-version VERSION
```

Copy the current `version` from `show` before each change. Pass it unchanged as
`--base-version`, including for the first grant. A version is specific to the
actor and restore epoch; it is not a credential. Replacing a grant fences
existing streams. Reconnect with a fresh snapshot.

An explicit list grants only the selected project IDs, including `default`
only when listed. `--all` includes projects created later, within this
instance. Repeat `--capability` for each optional permission. The available
values are `create-issue`, `direct-move`, `manage-context`, `manage-journals`,
and `review-proposals`. Only grant `direct-move` if the actor should bypass
configured workflow actions. A set replaces both project scope and the
capabilities; the set is empty if omitted. Revocation ends project access
without changing the credential. Restore withdraws every grant.

`GET /v1/integrations/{actor}/grant` returns the current scope, sorted project
IDs, capabilities, and opaque version. Use the version string as `expected`
in the matching `PUT`. Supply scope `selected` with project IDs, or scope
`all` or `revoked` without project IDs. Use a `capabilities` array for
`selected` and `all`; omit it for an empty set and with `revoked`.

### Review proposals with an integration

Add `--capability review-proposals` to `integration grant set ACTOR PROJECT` with the observed grant version to permit approvals and rejections in the selected scope. The grant and the actor’s name alone do not enable review. This grants decision authority, not a supervisor inbox. The caller must obtain the issue reference and version through an authorized source. Replacing the grant without the capability removes review authority. The capability does not allow issue creation, direct moves, ordinary workflow transitions, or changes to runner consent.

### Maintain project context and journals with an integration

Add `--capability manage-context` or `--capability manage-journals` to `integration grant set` with the observed grant version. Each capability grants read and write access to that resource only, in the granted projects. Both are off by default. Replacing the grant without a capability removes it.

Use the ordinary `context` and `journal` commands with an explicit `instance/project` selector. With `--capability manage-context`, listing and revision reads include only items in that project. Writes cannot take over an item in another scope or move it into or out of the project. Neither capability grants access to instance-wide context, including historical revisions.

With `--capability manage-journals`, append and rewrite retain the named integration as author. An exact retry can recover the receipt after key rotation if the original grant is still current. Replacing or revoking the grant ends that retry authority. Archived projects reject new writes, and restore disables integration credentials and withdraws their grants.

### Create issues with an integration

Add `--capability create-issue` when setting a grant to allow that actor to create ordinary issues in the granted scope. The capability does not allow direct moves, changes to personal runner consent, or quarantine approval. Replacing the grant without `--capability create-issue` removes creation authority.

```sh
shunt --project work/ops issue create --title "Check the scheduled build" --blocked-by work/ops/42
```

The HTTP equivalent is `POST /v1/projects/{project}/issues`. Select a project explicitly and use references from that project. New issues start in the current initial state of its default workflow or the workflow selected by `workflow_id`. They do not enter quarantine. The request does not accept a requested state. A workflow cannot start in a terminal state, so this endpoint does not create done issues.

In a never-shared instance, the owner's runners are opted in by default. In an instance that has been shared, the issue starts without runner consent. Each runner owner can opt in their own runners with a direct-user key. Use the same request ID and intent to retry. A replacement key for the same actor can recover the receipt only while it has current creation authority. The issue history retains the actor, credential, and grant used for the original creation.

## Pause project pickup

Use the direct owner key. Run `shunt --project INSTANCE/PROJECT project show` to read the saved `paused` setting and its `revision`. Pass that revision to `shunt --project INSTANCE/PROJECT project pause --base-revision N` or `shunt --project INSTANCE/PROJECT project resume --base-revision N`. The selector takes `instance/project`. Omitting it uses `SHUNT_PROJECT`.

Read or update pickup at `/v1/projects/{project_id}/pickup`. PUT accepts `base_revision` and `paused`.

The `agent_pickup_supported` field is true for the bootstrap project and for projects declared by a connected runner. It does not mean a compatible slot is available. The saved `paused` setting is separate.

All projects use repository declarations resolved from launch context. With no declaration, work can run in an empty workspace. Invalid declarations keep the tuple out of offers and fresh registration; issue detail shows `repository_declaration_invalid`. If a Git lookup fails during admission, issue detail shows `repository_unavailable` while that reservation and declaration remain current. Correct the declaration and cancel an abandoned pending run as the owner, or let it expire. A failed lookup does not release the slot by itself.

A pause holds new agent work. Existing claims can finish, and authorized actor actions remain available while the project is unarchived. Resume rechecks the current route and capacity. A restore hold still requires separate fenced activation.

## Archive or unarchive a project

Pause pickup first. Use `shunt --project INSTANCE/PROJECT project show` to read `archived` and `archive_revision`. Run `shunt --project INSTANCE/PROJECT project archive --base-revision N` with that archive revision. Archive refuses while the project has a pending reservation, live claim, running agent, or unresolved verified-stop hold. Let the existing run finish or cancel it explicitly with `shunt --instance work agent cancel RUN`. For an admitted run, wait for its supervising runner to verify stop. Omitting `--project` uses `SHUNT_PROJECT`.

Archived projects remain readable. They accept no fresh work or project writes. Run `shunt --project INSTANCE/PROJECT project unarchive --base-revision N` with the current archive revision to restore writes. Pickup stays paused. To resume pickup, run `shunt --project INSTANCE/PROJECT project resume --base-revision N` with the pickup `revision` from `project show`.

The HTTP update uses `PUT /v1/projects/{project_id}/archive` with `base_revision` and `archived`. An exact retry of a committed change returns the current project status without repeating the update.
