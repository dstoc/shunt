# Guidance and state journals

The local tracer selects project `work/default` in the named instance `work`. The server records an instance activity cutoff when it admits an agent. The launch uses prompts resolved from scoped context at that cutoff. The agent reads the live journal for its registered project and state separately.

## Maintain scoped context

Use the direct user key in `SHUNT_API_KEY`. Select a project as `instance/project`. HTTP paths in this guide are relative to `/instances/{instance}` except the agent journal path, which uses the server origin and infers the instance from the run key. Choose a non-nil UUID for a new context item. Save one item in a JSON file, for example:

```json
{
  "scope": {"scope": "project", "project_id": "default"},
  "position": 0,
  "name": "implementation guidance",
  "payload": {"kind": "prompt", "body": "Run the focused tests before finishing."}
}
```

```sh
item=fe137938-f7bf-4f72-9d00-a18e245cc144
shunt --project work/default context put "$item" --base-revision 0 --file context.json
shunt --project work/default context list
shunt --project work/default context show "$item"
shunt --project work/default context show "$item" --revision 1
shunt --project work/default context delete "$item" --base-revision 1
```

Use the observed revision for a replacement or deletion. Read the current record again after a stale write returns HTTP 409. A deletion records a new revision with a null payload. An older revision remains readable from its own project or, for shared revisions, from any selected project.

Use `/v1/projects/{project}/context/items` for metadata pages and `/v1/projects/{project}/context/items/{item}` for individual records. Use the stable project ID in the path. Pass `revision` on a GET of an item to inspect a retained version. Use PUT on the item path with `{"base_revision":0,"item":{...}}`, where `item` has the file format above. Use DELETE on that path with `base_revision` in the query. The unqualified `/v1/context/items` and `/v1/context/items/{item}` paths remain read-only compatibility views of the selected instance’s `default` project and shared context.

The metadata list returns up to 32 visible items in stable UUID order, including tombstones. Pass `next_cursor` as `cursor` or use `shunt --project work/default context list --cursor CURSOR` to continue in the same project at the same activity cutoff.

Use `shunt --project work/ops context list` to select project ID `ops`. The same selector works with `show`, `put`, and `delete`. A selected project shows its own revisions and shared instance revisions. To write a project-scoped item, set the item's `project_id` to the selected project's stable ID. To write a shared instance item, select `work/default`; sibling projects can read shared revisions but cannot write them.

The scope tag is one of `global`, `global_state`, `project`, or `project_state`. Use the installed state UUID for state scope and the selected project's stable ID for project scope. Owner reads are available on a held restore. Writes return HTTP 409 until owner activation.

Context PUT accepts up to 800 KiB of encoded JSON. This covers six-byte JSON escapes on up to 128 KiB of decoded skill paths and contents, plus 32 KiB for the request wrapper, scope, name, and up to 16 file records. The CLI reads at most 2 MiB from the input file and sends compact JSON within the same 800 KiB request limit. The decoded payload limits are unchanged.

## Inspect or edit a legacy prompt record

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

These endpoints use the legacy prompt record store. Edits here do not change an agent's scoped launch context. Use `shunt context` to manage prompts for new launches.

## Read and update the live journal

Use the admitted run key and execution ID on `/v1/agents/{run}/journal`. The server takes the project and state from that run. The endpoint requires a live execution and respects restore holds.

- `GET` takes `execution_id` in the query and reads the current journal version.
- `POST` takes `execution_id`, `request_id`, and `entry` in the JSON body and appends an entry.
- `PUT` takes `execution_id`, `request_id`, `base_version`, and `body` in the JSON body and replaces the live body at the observed version.

Use the same request ID and intent to retry an append or rewrite from the same run. The owner endpoint at `/v1/journals/{revision}/{state}` reads the legacy evidence store. It does not read the agent's live journal.

## Scoped launch context storage

Agent launches use the [proposal's context and journal model](proposal.md#guidance-and-journals). Only resolved prompt items contribute to the launch guidance text. Skills, environment values, and live journal text stay separate from that text. The trusted command receives the launch JSON on stdin, including the resolved context. The local executor leaves scoped skill files uninstalled. Each resolved named repository supplies an absolute local Git root, an explicit ref, and a relative checkout directory. Use HEAD, a short local branch name such as main, or a full commit ID for the ref. Admission freezes every commit and the corresponding context item revision at the same cutoff. An unavailable source, unknown ref, or invalid or overlapping destination prevents launch.

The command starts at the root of a fresh workspace. If no repository is declared, the workspace starts empty. Otherwise, each repository is checked out under its declared directory before the command starts. Shunt does not select a primary repository. Execution reports list the checkout directory and exact commit for each prepared checkout. Because the command starts above the checkout directories, use launch guidance to tell agents to read the applicable repository-local AGENTS.md before editing there.

The executor clears the inherited environment, sets `PATH` and `SHUNT_USAGE_FILE`, and injects resolved scoped environment variables from the frozen launch. It also sets `SHUNT_SERVER`, `SHUNT_AGENT_RUN`, `SHUNT_AGENT_EXECUTION`, `SHUNT_AGENT_CLI`, and the run-scoped `SHUNT_API_KEY`. Keep the run key out of logs and untrusted subprocesses.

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

### Maintain a live journal as owner

Select `instance/project` with `--project` or `SHUNT_PROJECT` and the state by UUID. The same workflow state has a separate journal in each project.

```sh
state=b27b9e16-41d0-486a-90cf-b0681f9a0056
shunt --project work/ops journal show --state "$state"
shunt --project work/ops journal append --state "$state" --request-id 1b377b25-d3cc-4fd8-a735-a861ab4fb7bf --file entry.txt
shunt --project work/ops journal history --state "$state"
shunt --project work/ops journal show --state "$state" --version 1
shunt --project work/ops journal rewrite --state "$state" --request-id e27f5a23-8f0a-4779-bcd1-e085e10b9473 --base-version 1 --file replacement.txt
```

The owner and active agents in the same scope see the same live journal. History returns up to 32 versions of metadata per page. Pass `next_cursor` unchanged as `--cursor` for the same project and state to continue through the version observed on the first page. Use `show --version` to read a retained body.

The API uses `GET /v1/projects/{project}/states/{state}/journal` for the live journal and accepts a `version` query for an exact read. Use `GET /v1/projects/{project}/states/{state}/journal/versions` for history and pass `next_cursor` as the `cursor` query. Send `request_id` and `entry` to the journal path with `POST`, or `request_id`, `base_version`, and `body` with `PUT`. Keep the same request ID and text when recovering a lost response. The same ID with a different writer or intent returns HTTP 409.

New writes require a current state and wait for owner activation on a held restore. Owner reads and exact retries of that owner's committed writes remain available while held.
