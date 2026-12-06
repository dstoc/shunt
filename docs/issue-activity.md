# Follow one issue's activity

## Watch a selected project's issue

A direct owner or member can follow a single issue with the same visibility as
`issue show`. In a selected project, pass the project-local number or an issue
UUID. The CLI opens one request to `GET /v1/projects/{project}/issues/{id}/activity`.

```bash
shunt issue watch ops/42 --snapshot
shunt --project ops issue watch 42 --after 120
```

Use `--state`, `--kind`, `--since`, `--until`, and `--history-through` as
described below. A snapshot and its opening high-water mark describe the same
transaction. A UUID from a different project is not found, and the stream
closes when the member's access or credential is withdrawn. Private runner
logs and other users' run and claim identifiers are not part of this feed.
The existing run-only watch and integration streams keep their own scopes and
resume formats.

## Follow an issue as an external actor

An external actor can follow one issue in the server's configured project. Supply its UUID in `GET /v1/issues/{id}/activity` and use the same external credential as for `shunt issue actions`. An issue outside the configured project returns the same HTTP 404 as an unknown issue. [Local tracer setup](local-tracer.md)

Use the issue UUID from `shunt issue list --json` or `shunt issue create`. With the server running, use the external actor key to read the current workflow state UUID and follow that state. Omit `--state` to follow the issue across states, including an issue with a null `workflow_state`. Stop the command with Ctrl-C.

```bash
state_id=$(
    SHUNT_API_KEY="$external_key" SHUNT_SERVER="$url" "$bin" issue actions "$id" |
        jq -er .workflow_state
)
SHUNT_API_KEY="$external_key" SHUNT_SERVER="$url" "$bin" workflow watch "$id" \
    --snapshot --state "$state_id"
```

The CLI prints one JSON object per line as it arrives. Use the saved checkpoint with `--after` when starting a new connection. Use `--state`, `--kind`, `--since`, `--until`, and `--history-through` for the corresponding query options below. Timestamps are Unix seconds.

Quiet stdout is normal when the server has no frames to send. The TCP connection timeout applies while opening the connection. A stalled HTTP response or an open stream can wait indefinitely. Press Ctrl-C to stop the command, then run it again with the same filters and the saved cursor. The command exits when the server closes the stream.

Use curl to read the same stream as SSE.

```bash
printf 'Authorization: Bearer %s\n' "$external_key" |
    curl --no-buffer --fail --header @- \
    "$url/v1/issues/$id/activity?snapshot=true&state=$state_id"
```

Each CLI line or SSE data frame contains a JSON object with a `type` field.

| Type | Meaning |
| --- | --- |
| `snapshot` | Current workflow inspection and the instance log's high-water sequence, read in one transaction. `issue` is null when the issue exists and its state does not match. |
| `opened` | Opening high-water sequence when the caller omits the snapshot. |
| `replay` | An earlier matching event, through the opening high water inclusive. Treat replay as history even if a current snapshot arrived first. |
| `tail` | A matching event committed after the opening high water. |
| `checkpoint` | All matching events through this sequence have been sent for this page. The checkpoint carries the page's phase. A page can have zero matches. |

## Select and resume

- With no history bounds, start at the opening high water. Add `snapshot=true` to receive the current projection before following changes. Once you have processed that opening frame, save its high water as the initial checkpoint. When you request history, keep your earlier cursor until replay checkpoints arrive.
- Use `after=N` to replay sequence numbers greater than N, up to the opening high water. Zero starts at the beginning. Supply `since` (inclusive) or `until` (exclusive) to select historical Unix timestamps in seconds. Time bounds alone start the sequence scan at zero. Delivery follows sequence order, including when timestamps tie or move backward.
- Filter by a canonical workflow state UUID in `state` or event `kind`, or by both. State queries report `entered`, `updated`, and `exited`. A kind filter narrows updates and preserves the state query's entry and exit. A kind-only query returns exactly that kind. Its requested snapshot still shows the current issue.
- Save `through` **after processing the entire page**. Reconnect with that value in `after` and the same issue and filters. A disconnect before the checkpoint can redeliver events. Deduplicate by instance and event sequence. An issue version can appear on several events. Use a fresh workflow inspection for the issue version, workflow revision, and route decision before [taking a routed action](local-tracer.md#take-a-workflow-action).
- For a time-filtered replay, also save the original opening high water. On reconnect, pass that value as `history_through` with the original time bounds. This keeps their upper sequence boundary fixed while the instance accumulates newer activity. After that boundary, the time filter expires. A new connection labels any catch-up through its own opening high water as replay. If the first page was interrupted, reuse the original `after`, or zero for a timestamp-only request.
- The tracer retains the full activity log. Negative sequence bounds and empty or reversed time ranges return HTTP 422. A sequence ahead of this instance's log returns HTTP 409. Check the instance and request a fresh snapshot if resynchronization is appropriate. An unknown issue returns HTTP 404 with an authorized credential. Supply the resume position explicitly in the query string.

The stream reports issue-scoped change metadata, including sequence, timestamp, kind, workflow state and issue version when recorded. Named transition metadata includes both states and the action. A direct move appears as `issue_directly_moved` with both states, source entry, destination workflow revision, and acting identity. Direct members and explicitly authorized integrations use `shunt issue move PROJECT/NUMBER` and `POST /v1/projects/{project}/issues/{id}/move`. State-filtered subscribers receive the corresponding entry or exit. The global sequence and checkpoints can reveal gaps from other activity. The stream omits unrelated issue IDs, task descriptions, log text, launch material, receipts and bearer credentials.

The issue stream's `actor` field records who caused the change. The tracer records `user` for the direct user, `runner` for the runner, `external:tracer` for the external actor, and the run UUID for actions taken with a run key. Recovery events use `server`. If the server restarts with a different external key, events from both keys carry the same `external:tracer` label. The label identifies the actor role or run rather than a specific bearer key.

For a direct blocker edit, both endpoint streams report `blocking_relations_added` or `blocking_relations_removed` at the same sequence. Each projection carries that issue’s resulting version and workflow state. Atomic creation with initial links reports `issue_created` on the new issue and `blocking_relations_added` on each existing endpoint. Completing an alias reports `issue_transitioned` on the alias and leaves its dependents unchanged. Completing the canonical issue reports `issue_transitioned` on that issue and `blocker_completed` at the same sequence on each issue with a direct prerequisite that resolves to it, even when other prerequisites remain open. Set no-ops have no activity.

A related projection omits the other issue’s transition details and run ID. If a run completed the prerequisite, the dependent receives the actor label `run`. For a run-authored blocker edit, each endpoint outside the assigned issue receives the actor label `run` and a null run ID. Use the direct user's `issue show` to inspect its current blocker list.

An agent-created issue has no workflow state until approval. Its stream records `issue_proposed` with actor `run` and omits the run ID. Explicit blocker links appear in the linked issues’ streams at the same sequence. Approval emits `proposal_approved` and enters the current initial state. Rejection emits `proposal_rejected` and leaves the issue outside the workflow. A dependent whose blocker projection changes receives `blocker_resolution_changed` at the review sequence.

## Follow the external actor's queue

Use the configured external actor key with `shunt workflow watch --queue --snapshot`, or call `GET /v1/activity?snapshot=true`. The snapshot uses current routes for ready issues in active states. In this tracer, the destination must be `external_actor` with actor `tracer`, or `any_actor`. An action still requires the current workflow to allow it and its evidence requirements to be met.

The queue includes only projections for issues in the configured project. It uses the destination actor recorded when each primary or related activity row was committed, along with that row's recorded workflow revision. An exit retains the withdrawn route's actor. Later routing or workflow changes do not reassign historical queue activity. This recorded destination actor is separate from the issue stream's acting `actor` field. The queue uses it to select events and leaves it out of the frames.

The snapshot contains an `issues` array and the opening `high_water`. It holds at most 128 issues. If it exceeds that limit, Shunt returns HTTP 409. Use `--state STATE_UUID` if you need a subset small enough for a snapshot.

To build the full queue after a snapshot-limit error, the server must retain the full activity history. Drop `--snapshot` and run this command against the same server with the same actor key.

```sh
shunt workflow watch --queue --after 0
```

Start with an empty queue. Apply each replayed frame in order. Add or update an issue on `entered` or `updated`, and remove it on `exited`. The replay reaches the opening queue state when a checkpoint reaches the opening `high_water`. Save each `through` with the resulting queue only after processing the entire page. Use the saved sequence in `--after` when reconnecting. The command `shunt workflow watch --queue` starts at the current high water and follows future changes only.

An exit carries only the issue UUID, sequence and membership. Later changes appear when the issue returns to an eligible state. A blocker change can produce several issue projections at one sequence. Save the checkpoint only after processing those frames, and deduplicate replays by sequence and issue UUID within the instance. The queue follows the same historical bounds and resume rules as the exact-issue stream.
