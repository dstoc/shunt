# Guidance and state journals

The local tracer has one project. The server freezes guidance and the journal revision when it reserves a run. The executor receives both in its launch JSON. The assignment stream continues to carry the run ID, run key, model, and effort.

## Set a prompt

Use the direct user key with `PUT /v1/prompts/{item}`. Choose a UUID for the item. Send a JSON object with these fields.

| Field | Value |
| --- | --- |
| `base_revision` | Zero for a new item, or the current revision for an edit. |
| `workflow_revision` | The current definition revision of the workflow for a state prompt. Omit or send `null` for project scope. |
| `state` | Required. Send `null` for project scope, or the workflow state ID. |
| `name` | Nonblank text up to 128 bytes. Items may share a name. |
| `body` | Nonblank text up to 8,192 bytes. Send an explicit `null` to retire an existing item. |

Read the current version with `GET /v1/prompts/{item}`. Add `?revision=N` to inspect a retained version. A stale edit returns HTTP 409.

Use `GET /v1/prompts` with the direct user key to find item IDs. Each row gives the name, latest revision at the start of the listing, workflow revision and state, and retirement status. Project scope has null workflow revision and state. The list omits prompt bodies.

The response contains up to 32 `items` in item creation order. Pass `next_cursor` back as `cursor` to read the next page of the same snapshot. Continue until `next_cursor` is null. Begin a new listing to see edits and new items.

Required guidance starts with the server's `--guidance`, then project prompts, then matching state prompts. Within each group, items keep their creation order across edits. Two newline characters separate nonempty parts. A state prompt matches the workflow and state ID across definition revisions. Prompt readback reports the workflow's current revision. When the total exceeds 8,192 bytes, the server holds the issue. Use `shunt issue show ISSUE_ID` to see the reason. Shorten or retire a prompt to retry. An edit affects future claims. The stored launch records the resolved text and ordered prompt revisions for each attempt.

## Append and read evidence

An admitted executor sends `POST /v1/runs/{run}/journal` with its run key. The JSON body contains its `execution_id`, a caller-generated UUID in `request_id`, and nonblank text in `body` up to 8,192 bytes. The server uses the frozen launch to find the workflow and state. Entries stay in that journal across definition revisions. A new append requires the same state entry to remain current. After exit, the admitted execution can still replay an existing append receipt. The receipt includes the workflow revision, state, journal revision, run ID, and request ID. Concurrent appends receive successive revisions in commit order. Retry a lost response with the same request ID and body while the execution is active. A changed body with that ID returns HTTP 409.

The launch's `journal_revision` is the last entry visible to the executor. Zero means the journal was empty. Historical launches created before journal capture retain their original fields. Only a run with a captured journal revision can use the run journal route. The launch omits entry bodies. Fetch a page with `GET /v1/runs/{run}/journal?execution_id=UUID&after=N` and the active run key. A direct user can inspect the journal using the workflow's current definition revision with `GET /v1/journals/{workflow_revision}/{state}?after=N`. Each response contains the workflow revision, state, upper revision in `through`, and up to eight ordered entries. Start at zero and pass the last returned revision as the next cursor. Run reads keep the same upper revision throughout the attempt. The direct user's upper revision follows the current head.

Journal appends leave issue versions, activity, and run progress unchanged. The executor's journal authority ends when its run settles or expires. The runner and external workflow actor have no journal access. Keep credentials out of prompt and journal text.
