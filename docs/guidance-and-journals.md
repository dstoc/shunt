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

## Scoped launch context and live journals (schema 23 storage)

Schema 23 adds internal storage and resolution for the four-scope context model and live project/state journals described in [the proposal](proposal.md#guidance-and-journals). The HTTP server and CLI continue to expose the tracer routes above until the launch-wiring and authorization workers cut over.

### Context items and launch cutoff resolution

Each context item has a canonical non-nil UUID, an immutable kind (`prompt`, `skill`, `repository`, or `env`), and revision rows linked to `activity(sequence)` via `context_item_updated` or `context_item_deleted` events recorded through the shared instance-event helper.

- **Scopes and canonical identities:** Resolution applies matching scopes in fixed order: `global`, `global + state`, `project`, and `project + state`. Items match explicit `project_id` identifiers (`1` to `64` lowercase ASCII `[a-z0-9_-]`) and canonical non-nil lowercase `state_id` UUIDs matching [`workflow_graph::State::id`](../src/workflow_graph.rs). Alternate UUID spellings parse into the same canonical `Uuid` value and never create separate scopes. Immutable revision tables do not carry foreign keys to deletable live state rows. Within a scope, items sort by `(position, item_id)`.
- **Composition:** Prompts concatenate in sorted order using `\n\n` separators. For `skill`, `repository`, and `env` items, a later matching item with the same name replaces the entire prior value. Resolved outputs report the winning `item_id`, `revision`, `activity_sequence`, `scope`, and `position` for each item.
- **Cutoff and deletions:** Launch resolution takes a committed `activity.sequence` cutoff and reads each item's latest revision at or before that cutoff. Deletions commit a tombstone revision (`payload = NULL`) on the activity sequence, so launches after a deletion omit the item and expose any lower-precedence override.
- **Metadata-first bounded resolution:** Resolution runs in two phases. First, SQLite loads bounded metadata (`required`, `content_bytes`, and stored JSON byte length) without reading payload blobs, selects same-name winners, checks candidate-count, prompt-count, instruction-byte, per-kind byte, and total decoded-payload byte limits, and holds launch rather than decoding losing/oversized payloads or silently dropping required context. Optional prompts that do not fit in the instruction budget are omitted and reported without decoding. Second, SQLite fetches and validates only the winning payloads.
- **Validation and backup checks:** Payload validators enforce nonblank prompts, bounded skill files without path traversal or prefix collisions, safe HTTPS/SSH/SCP/absolute repository sources and Git references without embedded credentials, and plain non-secret environment variables (`SHUNT_*` and reserved runtime variables are rejected). Backup verification and restore validate every stored context payload, its `required` and `content_bytes` metadata, and every journal version before accepting or publishing a database.

### Live project and state journals

Each `(project_id, state_id)` pair has at most one live journal row in `journals` and an immutable version history in `journal_versions`, keyed by `project_id` and canonical non-nil lowercase `state_id` UUID and linked to a `journal_updated` row on `activity(sequence)`.

- **First append and writer-bound retries:** Concurrent appends serialize in immediate SQLite transactions so the first append creates version `1` atomically and subsequent appends receive sequential versions. Retries deduplicate by `(project_id, state_id, request_id)` and verify the same authenticated `actor` and write intent; a different actor or changed intent receives a conflict.
- **Version-guarded rewrites:** Rewrites require the observed `base_version` (`0` for initial creation with nonblank text, or the current live version to replace or clear the body), bind retries to the writer `actor` and intent, and retain all prior versions.

### Pending cutover seams

- Add `projects` and live-reference delete guards in the project and workflow slices without adding foreign keys from immutable context/journal revision tables to deletable live state rows.
- Coordinate the shared `activity` non-issue schema (`CHECK` constraints and high-water persistence) with the agent-launch branch, reusing the shared `record_instance_event` seam.
- Wire agent admission, launch snapshots, and skill fetchers to capture `activity.sequence` cutoffs and resolve context and live journals instead of `prompt_versions` and `journal_entries`.
- Expose authenticated HTTP and CLI interfaces, enforce member/external-actor permissions, and remove the legacy tracer tables.


