# Run the local tracer

Create an issue, execute a command in a fresh Git checkout, and read its result after a server restart. This tracer runs on loopback with one runner, one slot, and a fixed model and effort. Use a trusted local command. A live executor retries reports across server outages. A surviving runner stops and reaps the children it adopted after its executor exits. It checks ownership through Linux process file descriptors (pidfds) and verifies that it has no children left before it launches another executor. This proof applies to that daemon's own execution tree. After start admission, the server keeps the runner slot reserved until it accepts the supervising daemon’s matching stop acknowledgement.

Run the blocks in order in one fresh Bash shell from the Shunt repository root. Run the daemon on Linux with procfs mounted at `/proc` and kernel support for `pidfd_open`, `pidfd_send_signal`, and `waitid(P_PIDFD)`. Start it under a separate init process and with no inherited children. The daemon refuses to run as PID 1. You also need the pinned Rust toolchain, Git, OpenSSL and jq. The fixture uses a temporary directory and an automatically assigned port.

To install the release binary and operate it outside the checkout, see [Run an installed server](installed-server.md).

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

cargo build --locked --target-dir target
bin="$PWD/target/debug/shunt"
work=$(mktemp -d)
echo "Fixture directory: $work"
git init -q -b main "$work/repo"
echo shunt-fixture > "$work/repo/fixture.txt"
git -C "$work/repo" add fixture.txt
git -C "$work/repo" -c user.name=Fixture -c user.email=fixture@example.invalid \
    -c commit.gpgsign=false commit -qm fixture
```

Generate disposable values for this session. The CLI uses the user key to create and read issues. The runner uses its own key to connect. The server uses the seed to derive each executor's run key. The optional external actor key permits workflow inspection and the action advertised to that actor in this tracer instance. Keep the same values across the restart.

```bash
user_key=$(openssl rand -hex 32)
runner_key=$(openssl rand -hex 32)
seed=$(openssl rand -hex 32)
external_key=ext_$(openssl rand -hex 32)
start_server() {
    SHUNT_USER_KEY="$user_key" SHUNT_RUNNER_KEY="$runner_key" SHUNT_SERVER_SEED="$seed" \
        SHUNT_EXTERNAL_KEY="$external_key" \
        "$bin" serve --listen "$1" --database "$work/shunt.db" \
        --repository "$work/repo" --revision main > "$work/address" &
    server_pid=$!
    for ((i=0; i<100; i++)); do
        if read -r url < "$work/address" && [[ $url == http://* ]]; then return 0; fi
        sleep 0.05
    done
    return 1
}
touch "$work/address"
start_server 127.0.0.1:0
```

## Run one issue

The runner starts a separate executor. The command checks the committed file and prints a marker. Each call to the shell function below starts a new CLI process.

```bash
SHUNT_RUNNER_KEY="$runner_key" "$bin" --server "$url" runner -- /bin/sh -ec \
    'test "$(cat fixture.txt)" = shunt-fixture; echo checkout-ok' &
runner_pid=$!
issue() { SHUNT_USER_KEY="$user_key" "$bin" --server "$url" issue "$@"; }
id=$(issue create --task 'Verify the fixture checkout' | jq -er .issue_id)
for ((i=0; i<100; i++)); do
    issue show "$id" > "$work/result.json"
    jq -e '.run.phase == "settled" and .run.stop_pending == false' "$work/result.json" >/dev/null && break
    sleep 0.1
done
jq -e --arg rev "$(git -C "$work/repo" rev-parse HEAD)" '
    .workflow_state == "implement" and .status == "idle" and .run.phase == "settled" and
    .run.result.outcome == "stalled" and .run.result.process.code == 0 and
    .run.result.process.revision == $rev and .run.logs[0].text == "checkout-ok\n"
' "$work/result.json"
```

Expect `true`. The issue stays in `implement`. Its status is `idle` because its one attempt has settled. The command exits with code zero. The run records `stalled` because it made no workflow progress.

## Reopen the result

Use SIGTERM or Ctrl-C to stop the server and wait for its process to exit before copying the database. Shunt stops scheduling assignments and ends both the runner and activity streams. It gives requests already in progress five seconds to finish. If HTTP drain expires, the process reports an error. It waits for any SQLite operation or policy evaluation already running on a blocking thread before exit. A committed claim survives restart. A started run keeps its reservation until the supervising daemon reports verified local stop.

```bash
kill "$runner_pid" "$server_pid"
wait "$runner_pid" "$server_pid" 2>/dev/null || true
runner_pid=
server_pid=
listen=${url#http://}
: > "$work/address"
start_server "$listen"
issue show "$id" > "$work/reopened.json"
cmp "$work/result.json" "$work/reopened.json"
kill "$server_pid"
wait "$server_pid" 2>/dev/null || true
server_pid=
```

A silent, successful `cmp` confirms the new server returned the same record. The temporary directory contains the fixture and database for inspection. If the named-ref source is missing at startup, the server still serves settled history. A new issue shows `repository_unavailable` with a hold reason. Restore the source and restart the server to resolve the branch again.

## Find issues

With the server running, use the direct user key to list issues in the server's single project. The default view shows the project-local number, current workflow state, and a single-line task summary. A dash means the issue has never entered a workflow. Use `--json` in scripts to get the issue UUID, number, full task, version, pinned workflow revision, and current workflow state. In JSON, an issue that has never entered a workflow has a null state.

Use `issue show 1` to read issue number 1 in the configured project. The owner CLI also accepts numbers for edits, comments, review, cancel and resume, usage, artifact commands, and issue links. For link commands, the CLI prints each number's resolved UUID and argument name on stderr before sending the write. Issue UUIDs continue to work in these commands. Run-scoped blocker edits use UUIDs for both issue references. Run IDs, artifact version IDs, and references sent directly to the API still use UUIDs.

```sh
issue list --number 1
issue list --search 'review checklist' --state implement --workflow-revision 2 --limit 10
issue list --number 1 --json
```

Search matches a literal substring of the task with ASCII case folding. Supply 1 to 256 bytes of search text. State IDs match exactly. Combine filters to narrow the result. The HTTP equivalent is `GET /v1/issues` with `number`, `search`, `state`, `workflow_revision`, `limit` and `cursor` as optional query parameters.

Pages return up to 32 items in ascending issue-number order. For smaller pages, set a limit between 1 and 32. Each request examines at most 128 issue records with one lookahead. Pass the printed cursor, or `next_cursor` in JSON, to `--cursor` with the same filters to continue. An empty page can still have a cursor. If the list prints no cursor or returns a null `next_cursor`, the scan has ended. The first request fixes the largest issue number in the scan. Later pages read the current values of those issues, so edits or transitions can change which records match.

## Edit an issue's task

Read the current issue version with `issue show`. Use the direct user key to replace the task at that version.

```sh
"$bin" --server "$url" issue edit "$id" --task 'Review the updated checklist' --base-version "$version"
```

The HTTP equivalent is `PATCH /v1/issues/{id}` with JSON fields `task` and `base_version`. Success returns HTTP 204, advances the issue version, and records `issue_edited`. If the version changed, the server returns HTTP 409. After a conflict or lost response, use `issue show` or `GET /v1/issues/{id}` to inspect the current task and version before deciding whether to edit again. An existing assignment keeps its frozen task.

## Add and read issue comments

Use the direct user key. Set `id` to the `issue_id` returned by `issue create` or `issue list --json`, `version` to the version you observed in `issue show`, and `request_id` to a new UUID you can keep for retries.

```sh
"$bin" --server "$url" issue comment "$id" --base-version "$version" --request-id "$request_id" --body 'Reviewed the updated checklist.'
"$bin" --server "$url" issue comments "$id"
```

Use `--body -` to read a comment from a file redirection, pipe, or heredoc. For example, replace the text argument above with `--body - < note.txt`. Standard input must be noninteractive UTF-8 and at most 4096 bytes. It must contain nonblank text and no NUL bytes. The command preserves whitespace, including a final newline. Use `--body=-text` for an argument beginning with a dash. An argument such as `--body '@note.txt'` posts the literal text.

Use `--blind` for an observation that does not depend on the issue version you saw. Every successful new append advances the issue version and records `comment_added`. The comment body is available through the owner’s comment read. Activity carries the change and its metadata.

The HTTP equivalent is `POST /v1/issues/{id}/comments` with `body`, `request_id`, and either `base_version` or `blind: true`. The body can contain up to 4096 UTF-8 bytes. After a lost response, retry with the same issue, request ID, body, and version or blind mode. An exact retry returns the original version and activity sequence. A stale new write or a changed request with the same ID returns HTTP 409.

`GET /v1/issues/{id}/comments` returns up to 32 comments in ascending issue version order. To continue, pass `next_after` as `--after` or the HTTP query parameter `after`. A null value means the page reached the current end. A restored server retains existing comments and allows owner comments while dispatch is held.

## Complete an issue

Start the server again with the same database and external key. The actor can inspect an issue's workflow and take `complete` from `implement` to `done`. Use the version from the inspection that informed the decision.

```bash
: > "$work/address"
start_server 127.0.0.1:0
workflow() { SHUNT_EXTERNAL_KEY="$external_key" "$bin" --server "$url" workflow "$@"; }
version=$(workflow inspect "$id" | jq -er .version)
workflow take "$id" complete --base-version "$version" |
    jq -e '.workflow_state == "done" and .state_entry_version == .version and .available_actions == []'
issue show "$id" | jq -e '.status == "idle" and .run.result.outcome == "stalled"'
kill "$server_pid"
wait "$server_pid" 2>/dev/null || true
server_pid=
```

The completed issue keeps its earlier attempt and receipt. A repeated write with the old version returns HTTP 409. Read the workflow again and decide whether the action still applies. The state entry version identifies the visit to the state. Issue updates such as starting a run can advance the issue version during the same visit.

An admitted executor can inspect `GET /v1/runs/{id}/workflow` and submit `POST /v1/runs/{id}/workflow/complete` with its run key and a JSON body such as `{"execution_id":"<admitted UUID>","report":{"base_version":3}}`. Use the issue version from the current workflow read. The launch snapshot keeps the workflow revision and state entry from assignment. The external CLI uses the corresponding `/v1/issues/{id}/workflow` routes. These routes expose the issue ID, current workflow revision, state, entry version, issue version and available actions. The external credential is optional. Use the `ext_` prefix and a separately generated secret for this single actor.

If completion wins before start admission, the same commit records `cancelled_before_start` and releases the slot. The old assignment cannot start the command. If start wins, the admitted attempt keeps its slot and can report its actual process result. Its ordinary finish records `progress` when its admitted execution committed the transition. An external actor's transition earns the run no progress. The local command receives the frozen launch JSON on stdin and has no run credential.

## Check the server

Send an unauthenticated `GET /healthz` on the loopback listener to check that the HTTP process responds. Send `GET /readyz` to check that the server can immediately read its required policy row through the application's SQLite connection. Both probes return an empty body and disable caching.

Shunt binds the TCP listener before opening the database and prints the loopback URL after initialization. A TCP connection can succeed before Shunt serves HTTP. Use HTTP 200 from `GET /readyz` as the readiness signal. A busy store or failed read returns 503. Retry a transient 503 before declaring the service unavailable. During shutdown a readiness check can receive 503 or a closed connection. Use a short client timeout for each probe.

Readiness covers the local API. A server can still accept issues and show history while a repository is unavailable or all runner slots are occupied. Inspect the issue's hold reason for dispatch status. A successful probe certifies a read at that instant. Each write still needs its own successful commit.

## Recover a local attempt

An assignment must start within five minutes of its committed claim. On expiry the server closes that attempt with `run.recovery` set to `launch_timeout`. It holds the runner for five minutes before assigning a fresh attempt. `previous_attempts` preserves the earlier ID and frozen launch inputs.

The executor generates one execution ID before its first start request and reuses it across retries. Each log append, finish report, and run-authored workflow completion carries that ID in an envelope with fields `execution_id` and `report`. After a lost finish acknowledgement, resend the same report with the admitted ID and run key to retrieve the recorded receipt. The server rejects a different execution ID even when the report matches. Proposals and handoffs retain their existing `execution_id` field. The external actor’s workflow completion uses only `base_version`.

After admission, the daemon checks its supervised executor and renews ownership every 20 seconds using its runner credential and the execution ID received on a private pipe. A renewal has no activity event. A settled execution can retry its accepted finish while the daemon verifies local stop. After that proof, a delayed liveness report receives the stop directive. If the daemon reports that executor's exit without an accepted finish, or an admitted owner goes five minutes without renewing, Shunt records `interrupted` once. The interrupted run has a null result and keeps the prior strike count. Its key loses authority. Only an executor finish accepted before interruption creates a receipt or contributes usage.

On server restart, an admitted owner gets one persisted five-minute window to renew or deliver a retained report. Another restart keeps the same deadline until the matching live owner renews. A settled run stays closed. The one-shot tracer leaves an interrupted issue idle so an ambiguous command does not run again.

Check `run.stop_pending` and `hold_reason` with `issue show`. A surviving daemon stops and reaps its managed descendants before sending the matching stop acknowledgement. If stop arrives ahead of an in-flight start, the daemon retains and resends its proof until admission, assignment expiry or cancellation resolves the race. Even an ordinary finish leaves the slot reserved while that proof is outstanding. A replacement daemon prints the held run ID. It has no process handle for the prior daemon's execution tree and cannot certify that tree's stop. This slice leaves such capacity held for operator investigation. It has no administrative release command.

Shunt upgrades tracer database versions 1 through 10 when it opens them. Schema version 4 added the current routing policy. Schema version 5 adds direct blockers and retains existing launches and create request IDs. Schema version 6 adds declared duplicate targets. Schema version 7 adds run-created proposals, unentered workflow states and per-run handoff receipts. Schema version 8 records the capacity group charged to each run. Earlier runs keep their frozen launch and use the original `local` group. Issues created before schema version 6 start with an empty duplicate target. The version 7 upgrade preserves existing duplicate targets and create receipts. Creates before version 5 have empty initial blocker sets. Older issues and launches started in the first `implement` entry. Migrated launch snapshots retain their original workflow revision. Schema version 9 pins existing issues to built-in workflow revision 2 and stores imported workflow revisions. Each new assignment freezes the workflow revision pinned to its issue. Finish live work and stop the old runner before upgrading. Historical receipts and logs remain available. An admitted attempt whose frozen revision differs from the pinned issue revision can still report logs and settle. Fresh launches and work mutations require the exact pinned entry. A migrated admitted attempt requires local stop evidence.

Schema version 10 adds immutable file versions and their content hashes. Schema version 11 adds [guidance and state journals](guidance-and-journals.md). Existing attempts keep their original launch and stop status. Schema version 12 adds a persistent dispatch hold for restored copies. Schema version 13 adds folder snapshots. Schema version 14 pins exact evidence on configured actions. Schema version 15 stores the initial state and action edges of each pinned definition. See [offline database maintenance](offline-backup.md).

## Cancel or resume an unadmitted assignment

Use the direct owner key. Read the issue ID, run ID and current version with `issue show`.
Cancel the exact assignment before start admission.

```bash
issue cancel "$id" --run "$run" --base-version "$version"
```

The attempt settles as `cancelled_before_start`. Its run key cannot start the
executor. The issue keeps its workflow entry and strikes, and routing holds
that entry until the owner resumes it. A configured transition into a fresh
work entry follows its own eligibility.

This first release supports owner cancellation only before admission. A
cancel request for an admitted attempt returns HTTP 409. Even after settlement,
the runner slot stays reserved until the supervising daemon verifies that its
executor and managed descendants stopped. A replacement daemon cannot verify
stop for the prior daemon's process tree.

Fetch the current issue version again before resuming the canceled attempt.

```bash
issue resume "$id" --run "$run" --base-version "$version"
```

Resume allows normal routing to consider the entry. Open blockers, runner
capacity and outstanding stop proof still apply. A restored copy must be
activated before a fresh resume. A subsequent assignment has a new run ID.
Read the original result with `issue show "$id" --run "$run"`.

The HTTP operations are `POST /v1/issues/{id}/runs/{run}/cancel` and
`POST /v1/issues/{id}/runs/{run}/resume` with a JSON `base_version`. An exact
retry returns HTTP 204, including after restart. A stale change returns
HTTP 409 with the issue detail path.

## Declare the runner’s slot

The daemon opens its assignment stream with an authenticated `POST /v1/assignments`. Its declaration uses this JSON shape.

```json
{"version":1,"sequence":1,"total_slots":1,"groups":[{"id":"local","slots":1,"pairs":[{"model":"local-command","effort":"fixed"}]}]}
```

The server accepts one runner with at most one total slot. The daemon advertises the pair its local executor supports. The response header `Shunt-Runner-Generation` identifies the connection. A new connection supersedes the old one. Each assignment still contains only the run ID, run key, model, and effort.

Use the runner key and `PUT /v1/runner/declarations/{generation}` to replace the full declaration with a higher sequence. Both declaration routes accept up to 4 KiB of JSON. A successful replacement returns 204. After an ambiguous response, send the current full declaration with a higher sequence. A stale generation returns 409. Closing the active stream takes the runner offline. A charged group must retain its ID, even when all its pairs are withdrawn.

Before first start, a missing pair, an offline runner, or a zero ceiling holds the original reservation until the declaration permits it or the assignment deadline expires. A held start returns 503. The stream repeats the original four fields every two seconds while the reservation is eligible and awaiting first start. If the daemon cannot spawn an executor, it can retry on the next offer. Once it spawns a child, the daemon suppresses further offers for that run, including after an ambiguous handoff. An exact retry after admission succeeds through declaration changes. Stop evidence still belongs to the admitted execution.

## Instance routing policy

The tracer starts at policy revision 1. Its source selects `local-command` with `fixed` effort. Use the direct user key to read the current revision and source or replace the source. The runner, external actor, and run credentials have no policy-management permissions.

With the server running, this Bash example installs a policy that can send a task named `deep review` to an unavailable model. Other tasks remain eligible for the local command.

```bash
policy() {
    curl --silent --show-error --fail-with-body \
        --header @<(printf 'Authorization: Bearer %s\n' "$user_key") "$@" "$url/v1/policy"
}
policy > "$work/current-policy.json"
cat > "$work/route.rego" <<'REGO'
package route

choices contains {"model": "reviewer", "effort": "high"} if {
    input.issue.task == "deep review"
}

choices contains {"model": "local-command", "effort": "fixed"} if {
    input.issue.task != "deep review"
}
REGO
jq -n --slurpfile current "$work/current-policy.json" --rawfile source "$work/route.rego" \
    '{base_revision: $current[0].revision, source: $source}' |
    policy --request PUT --header 'Content-Type: application/json' --data-binary @-
```

A successful replacement returns the new revision and source. HTTP 409 means the base revision is stale. Read the current policy and reconsider the edit. Rejected source returns HTTP 422 and preserves the installed policy. HTTP 503 indicates temporary evaluator contention. After an interrupted response, read the installed revision and source before retrying. The [language reference](../policy/README.md) lists the supported Rego subset and limits.

Supply policy source that you wrote or reviewed and authorized. Shunt evaluates it in the server process outside the Store lock. A costly policy can delay routing or shutdown.

Dispatch evaluates the oldest ready issue whose inputs have changed. The input object has two fields.

| Field | Value |
| --- | --- |
| `issue` | `id`, `number`, `task`, `version`, `workflow_state`, `state_entry_version`, and `workflow_revision` from this issue |
| `runners` | An empty array while the runner is offline. A connected runner contributes one object with `id`, `capabilities` (declared pairs), `available_capabilities` (pairs with free total and group capacity), `total_slots`, and `free_slots`. A reservation, backoff, or outstanding stop sets free slots to zero. |

Inspect the issue with `shunt issue show`. An empty, malformed, or failed evaluation produces `routing_error`. A valid set of choices with no eligible capacity produces `waiting`. The hold reason describes the observed condition. Issues can also be waiting for their first evaluation. Ready issues are reconsidered on policy, issue or runner changes. Evaluation produces no activity. SQLite keeps the current policy source and revision. The server rebuilds routing holds from current inputs after restart.

Each new launch records its policy revision and selected pair at claim. A replacement leaves that run's assignment and launch available for replay. Runs created before programmable routing have no policy revision. This tracer has one instance, one direct user, and one runner with one fixed capability and one slot. Labels, metadata and shared-user consent will need their own input and eligibility checks when implemented.

## Import an activation workflow

With the external tracer key configured, pass `--workflow-definition path.json` to
`shunt serve`. This example declares a wait, a work state, and a terminal state.

```json
{
  "revision": 13,
  "initial": "intake",
  "states": {"intake": "external_wait", "build": "work", "shipped": "terminal"},
  "actions": [
    {"id": "activate", "from": "intake", "to": "build", "actors": ["external:tracer"]},
    {"id": "complete", "from": "build", "to": "shipped", "actors": ["run"]}
  ]
}
```

Choose a revision from 3 through 4294967295. State IDs must be distinct and
contain 1 through 64 lowercase ASCII letters, digits, hyphens or underscores.
Before restarting after a schema-15 upgrade, translate any old `--workflow-definition` JSON to the format above or remove the option. Installed definitions and their history are retained in SQLite across restart and restore. Run-created proposals use the built-in revision, including proposals created by a run in an imported workflow. A rejected proposal retains its requested destination without entering a state. Reimporting the
same revision requires the same initial state, state kinds, actions, actors and evidence requirements. Each definition supports one work state. Only an external actor can take a configured action from an external wait or terminal state back to work. The remaining actions must be acyclic. A run can take an action only from its admitted work entry. An external actor can take an action explicitly assigned to it. Use a fresh revision
for a different definition.

The direct user selects the revision when creating the issue. Omission selects
the built-in revision 2. Retrying a create requires the original revision.

```sh
id=$(SHUNT_USER_KEY="$user_key" "$bin" --server "$url" issue create \
  --task "Assess the fixture" --workflow-revision 13 | jq -er .issue_id)
version=$(workflow inspect "$id" | jq -er .version)
workflow take "$id" activate --base-version "$version"
```

The issue begins in `intake` with effective status `external_wait` when it has
no other hold. The external actor can activate that entry. A stale write
returns HTTP 409. Activation makes the issue eligible for normal routing
subject to its other holds and available runner capacity. It records no runner
consent and earns no run progress. In `build`, an admitted run can take
`complete`. That transition enters `shipped` and completes the canonical
prerequisite for dependent issues. A command that simply exits can still
settle as stalled in the work state.

An imported workflow revision can require one immutable file or folder on a named action. Add `"evidence":{"kind":"file","name":"assessment"}` to that entry in `actions`. This example adds the requirement to `activate`. The direct owner supplies the version ID to the external actor. Run `workflow take "$id" activate --base-version "$version" --evidence-version "$artifact_version"`. Each request explicitly submits that version for this visit. Uploading a replacement advances the issue version, so inspect again before submitting an earlier version. Owner `issue show` displays the latest evidence pin in `transition_evidence`, including the action, actor, source entry, and exact artifact. Earlier pins remain recorded with their transitions. The external key retains its existing inspection scope.

A configured return to work starts a new state entry. From a terminal state it also reblocks affected dependents, including those that name a duplicate alias. An admitted run can still report its result after the issue moves. New work waits for verified stop and existing dispatch holds. Use the current issue version and supply exact evidence again when the named action requires it.

An external actor can also observe workflow changes and resume from a saved activity sequence. [Follow one issue's activity](issue-activity.md)

## Direct blockers

Use the direct user key to create and edit blocking relations. Pass the blocker first and the blocked issue second. In the existing shell, set `p` to the prerequisite and `d` to the issue it blocks. Each can be a project-local issue number or a UUID.

```bash
issue block "$p" "$d"
issue show "$p"
issue show "$d"
issue unblock "$p" "$d"
```

At creation, repeat `--blocked-by ID` for prerequisites and `--blocks ID` for existing dependents. Shunt commits the new issue and the complete set of links together. Reuse the request ID and the same task and sets after a lost response. A retry returns the original issue ID even if someone later edits its links. Repeated additions and absent removals succeed silently. A cycle or self-link fails the whole write.

An admitted execution can add or remove a relation if either declared endpoint is its assigned issue or an issue created by that exact run. Use `SHUNT_RUN_KEY` with `issue block` or `issue unblock`. Pass issue UUIDs and both `--run-id` and `--execution-id`. For HTTP, use `PUT` or `DELETE` on `/v1/issues/{dependent}/blockers/{prerequisite}`. Supply `run_id` and `execution_id` in the query and the run key in the authorization header. The server checks authority even for repeated additions or absent removals. The execution must still be in its assigned workflow entry, and the instance must be free of a restore hold.

Owner issue detail lists each declared prerequisite in `blockers`, with its current canonical issue and effective completion, in prerequisite-ID order. The `blocks` field lists UUIDs of issues that directly name this issue as a prerequisite. These are declared links, so a link to a duplicate alias appears on that alias. The list contains at most 32 UUIDs in ascending order. If more direct dependents exist, `blocks_truncated` is true.

A prerequisite clears its hold when the canonical issue reaches its terminal state. As long as one prerequisite remains open, the scheduler passes over the dependent. If a blocker arrives after assignment but before start, the run records `blocked_before_start` with zero new strikes. The old run key loses authority. Clearing the final blocker permits a fresh attempt when capacity is available. An admitted run continues and retains its process result and verified-stop requirement. Its issue shows `running` with the blocker visible. Adding a blocker earns no workflow progress.

## Duplicate issues

Only an issue without a duplicate target can receive a new assignment. If A points to B and B points to C, C is the canonical issue for both aliases. Each alias keeps its own workflow, prerequisites and run history. A prerequisite declared only on A does not hold C.

Use the direct user key. With existing issue IDs in `alias`, `first` and `second`, run these commands in the guide's shell.

```bash
issue duplicate add "$alias" "$first"
issue duplicate move "$alias" "$first" "$second"
issue show "$alias"
issue duplicate remove "$alias" "$second"
```

To create an alias, include `--duplicate-of ID` with the task and any initial blocker links. A create retry must use the original declared target. The server commits the issue and all its links together.

A move requires the observed direct target. Repeating a move that has already reached its destination succeeds silently. A different current target returns HTTP 409. Removing a pair that is already absent succeeds silently and preserves any replacement. Each write checks for cycles through both kinds of relation and rejects a blocking edge whose endpoints would resolve to the same canonical issue.

Inspect `duplicate_of` for the declared pointer. Each entry in `blockers` has a declared `issue_id`, a `canonical_issue_id` and a `complete` flag. A real duplicate edit emits one activity sequence. The alias, the old and new direct targets, and any issue whose displayed blocker rows changed advance once each. Their workflow entry versions stay fixed.

If a reserved issue becomes an alias before admission, its attempt records `duplicate_before_start`. If resolving a prerequisite through a different root reopens it, an unstarted dependent records `blocked_before_start`. Neither cancellation adds a strike. An admitted executor keeps its original issue, report and exact local stop requirement through moves and removals. Editing a relation earns no run progress.

## Propose work, review it and confirm a handoff

The trusted executor-side client uses `SHUNT_RUN_KEY`. It needs the assigned run ID and the execution ID that the server accepted at start. Keep this credential out of the command harness. In the guide's shell, with `run_id`, `execution_id`, and a fresh UUID in `request_id`, an admitted client can propose a prerequisite and inspect the parent.

```bash
"$bin" --server "$url" run propose "$run_id" --execution-id "$execution_id" \
    --request-id "$request_id" --task 'Review this proposed prerequisite' --blocks-parent
"$bin" --server "$url" run inspect "$run_id"
```

Save the returned child ID. Omit `--blocks-parent` to propose an independent issue. The optional `--requested-state` accepts `implement` or `done`. The default is `implement`. A retry with the same request ID and inputs returns the original child while this execution owns the active run.

Each child starts in quarantine. Its requested state is visible in `issue show`, and its first workflow entry starts on approval. Even a proposal requesting `done` can hold its parent while pending. The direct owner reviews the child at the version they inspected. Set `decision` to `approve` or `reject` and use that child’s ID and version.

```bash
issue "$decision" "$child" --base-version "$child_version"
```

Approval enters the requested state. Rejection retains the issue and withdraws its blocking effect, including through aliases. A withdrawn blocker row has `withdrawn: true`. Its `complete` field continues to describe the canonical workflow. Review records the local direct owner as `user`. The tracer operates in one never-shared instance. Review does not change execution consent.

To hand work off, inspect the current parent version and its effective blockers through `run inspect`. Confirm before finish.

```bash
"$bin" --server "$url" run handoff "$run_id" --execution-id "$execution_id" \
    --base-version "$parent_version"
```

The stored receipt identifies the blockers at confirmation. An identical retry while the run remains active returns that receipt, including after the child is rejected. An ordinary finish credits the handoff as progress independently of the process exit code. The parent can receive a fresh assignment when its blockers clear, its workflow permits execution, and the runner proves local stop for the exact owner. An unstarted timeout uses the existing backoff and retry. A later admitted stall closes the earlier handoff. Inspect `run.handoff` or the corresponding entry in `previous_attempts` for the recorded version and blockers.

To read a prior attempt after reassignment, run `issue show "$issue_id" --run "$run_id"` with the direct user key. Use the ID from `previous_attempts`. The response contains the issue ID and one run with its launch, ordered log chunks, result, handoff and stop status. The corresponding API is `GET /v1/issues/{issue_id}/runs/{run_id}`. A run belonging to another issue returns HTTP 404.

Use `issue usage "$issue_id" --run "$run_id"` with the direct user key to inspect usage for one attempt. The API is `GET /v1/issues/{issue_id}/runs/{run_id}/usage`. It returns the issue ID, run ID, phase, and usage from the accepted receipt. Usage is null until a finish records evidence. Unknown counters are null. A reported zero remains zero. Read the reported scope before interpreting cumulative counts. The raw report is JSON and is limited to 16 KiB at ingestion.

Remove `--usage-file` from the runner command line when upgrading. The executor passes a fresh `SHUNT_USAGE_FILE` path to the trusted command for each attempt. Write the complete JSON report there before the command exits, including on a nonzero exit. The executor reads the report and removes its temporary capture directory on normal exit. The daemon removes the attempt directory after it verifies that the execution tree has stopped. This also covers an executor killed while the daemon remains in control. A missing, invalid or oversized report leaves usage unknown. Shunt passes only `PATH` and the capture path in the command environment. Keep credentials out of the report.

Loss of the daemon or host before cleanup, failure to verify local stop, or a filesystem error can leave a private `shunt-usage-<run-id>-<suffix>` directory in the daemon's temporary directory (`$TMPDIR`, or `/tmp` when unset). After you confirm that the original executor and all its descendants have stopped, remove only the directory owned by the runner account that matches the affected run ID. Any server stop hold still requires its ordinary reconciliation.

### Export settled attempts by time

Use the direct user key with `issue usage` to inspect one attempt or `usage export` to extract usage and settlement outcomes for this server's project.

```sh
"$bin" --server "$url" usage export --since 1767225600 --until 1767312000
```

The time window uses Unix seconds in UTC and includes the start but excludes the end. The settlement event supplies the timestamp. Rows follow settlement time, then activity sequence, then run ID. Each row includes the issue ID, run ID, settlement timestamp, outcome or recovery reason, and recorded usage. Attempts without accepted usage have a null usage value. Keep the raw report and its scope when processing cumulative counters.

The API is `GET /v1/runs/usage` with query parameters `since` and `until`. Both interfaces return an `items` array and `next_cursor`. Pass that cursor with the same time bounds to continue. Each page returns up to 32 settled attempts. The query uses an index to seek directly into the time window. A null cursor ends the export. The first page fixes the last activity sequence, so subsequent pages exclude settlements committed after the scan began.

### Updating executors that send run reports

Drain active executions before the upgrade. Use `issue show` to confirm each run has settled and its daemon has reported `stop_pending: false`. Stop the old daemon, upgrade the server, daemon, and executors together, then resume assignments. The new server requires the admitted execution ID and a `report` body for log appends, finish reports, and run-authored workflow completion. Old executors send a flat body and receive HTTP 422.

A matching finish retry can retrieve its recorded receipt after restart. A workflow completion returns the workflow view at commit. Repeating that completion with its original base version returns HTTP 409. Inspect the current workflow before deciding on another action.

## Store one file as issue evidence

A direct user can publish a named file of up to 64 KiB. Use the issue version from `issue show` and a fresh request UUID. Keep that UUID if you retry after a lost response. An exact retry returns the original receipt even after a later upload. A changed upload with the same request ID or a new upload against a stale issue version returns HTTP 409.

```bash
"$bin" --server "$url" artifact upload "$id" test-output ./result.txt \
    --base-version "$issue_version" --request-id "$request_id"
"$bin" --server "$url" artifact current "$id" test-output
"$bin" --server "$url" artifact download "$id" "$version_id" ./saved-result.txt
```

Upload and current return the immutable `version_id` and the issue version at publication. Download requires the owning issue ID and a fresh destination path. The HTTP response serves opaque bytes as an attachment. The server treats a name as a label and keeps all versions. Equal content shares one SHA-256 blob across this instance. Each publication records its workflow entry if one exists, advances the issue version and emits one `artifact_published` event. Replacing a name preserves downloads of earlier versions.

Offline backup includes the bytes in the database image. Create, verify and restore validate the foreign keys and hash each distinct blob before publication. Storage and offline backup size grow with retained unique content.

### Find file artifacts and versions

```bash
"$bin" --server "$url" artifact list "$id"
"$bin" --server "$url" artifact show "$id" test-output --json
```

Both commands accept the issue UUID or its number in the configured project. Use `--json` for machine-readable metadata. Pass an exact, case-sensitive name to `artifact show`. Use a returned version UUID with `artifact download`.

`artifact list` returns up to 32 names in ascending order, with the current version UUID and issue version at publication for each name. Pass `next_after` to `--after` for the next page. `artifact show` returns the current version and up to 32 older versions in descending issue version order. Pass `next_before` to `--before` for the next history page. The current version reflects the latest publication when each page is read. A null continuation value means the page reached the end.

The owner-only HTTP endpoints are `GET /v1/issues/{id}/artifacts/names` with optional `after` and `GET /v1/issues/{id}/artifacts/versions` with `name` and optional `before`. They return file metadata.

### Download a file by name

```bash
"$bin" --server "$url" artifact get "$id" test-output --out ./saved-result.txt
"$bin" --server "$url" artifact get "$id" test-output --version "$version_id" --out ./earlier-result.txt
```

`artifact get` accepts an issue UUID or its number in the configured project. It resolves the current version of the exact name before downloading. With `--version`, the version UUID must belong to that issue and name. Use a fresh destination path. The command creates the file after receiving all the bytes and leaves an existing destination intact.

The owner-only `GET /v1/issues/{id}/artifacts?name=...` returns the current version receipt. Add `version` to look up an exact version UUID for that name. Download the returned version from `GET /v1/issues/{id}/artifacts/{version_id}`.

## Publish a folder snapshot

Use the direct-user key to send a single JSON body to `POST /v1/issues/{issue_id}/folders`. Supply `name`, `base_version` and `request_id` as query parameters. The body contains a `files` array. Each file has an `entry` object with `path`, `bytes` and lowercase `sha256`, and a `content_base64` string with standard padded Base64. The server sorts paths and validates the entire payload before publishing it. Paths are case-sensitive relative names with ASCII letters, digits, underscores, hyphens and periods in each slash-separated component. The limits are 16 files, 64 KiB per file, 256 KiB decoded content and 512 KiB on the wire.

Use `GET /v1/issues/{issue_id}/folders?name=...` to get the current version receipt. Use `GET /v1/issues/{issue_id}/folders/{version_id}` to read the exact sorted manifest. Add `/member?path=...` to download one member as an opaque attachment. File and folder names and request IDs have separate namespaces. Both publication operations use the issue's current version.

A failed upload leaves the prior folder version current. Replaying a matching request returns its original version receipt even after replacement. Offline backup verifies the manifest hash and member lengths in addition to the referenced file digests.

Use the direct user key to inspect folder metadata. Both commands accept an issue UUID or its number in the configured project.

```bash
"$bin" --server "$url" artifact folder current "$id" proof
"$bin" --server "$url" artifact folder show "$id" "$version_id" --json
```

`current` returns the version UUID and issue version at publication as JSON. Pass that UUID to `show` to inspect its exact manifest. Omit `--json` to display a table of member paths, byte counts, and SHA-256 digests.
