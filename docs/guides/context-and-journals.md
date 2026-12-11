# Context and journals

Use context to supply an agent with instructions, repositories, skills, and non-secret settings. Use a journal to share notes that can change while an agent is running. Shunt freezes context when it admits a launch. The journal stays live.

## Maintain scoped context

Select a project with `--project INSTANCE/PROJECT` or `SHUNT_PROJECT`. Choose a new UUID and save an item as JSON. This prompt applies to all states in project `default`:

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
shunt --project work/default context delete "$item" --base-revision 1
shunt --project work/default context show "$item" --revision 1
```

Use `--file -` to read a context item from stdin.

Use revision `0` to create an item. For an edit or deletion, use the current revision from `context show`; if it is stale, read again before writing. Deleting an item removes it from future resolution, not from history. Use `show --revision N` to read a retained revision even after deletion. Use `list --cursor` with the returned `next_cursor` to continue a listing at the same cutoff.

### Choose a scope

| Scope tag | Applies to | Extra fields in `scope` |
| --- | --- | --- |
| `global` | The whole instance | None |
| `global_state` | A workflow state across the instance | `state_id` |
| `project` | A project | `project_id` |
| `project_state` | A workflow state in one project | `project_id`, `state_id` |

Use the stable project ID and workflow state UUID. To write instance-wide items as an authorized member, select the project named `default`. Other projects see shared items but cannot change them. An integration with `read-context` can list and read project and project-state items within its grant. `manage-context` includes those reads and permits edits. Neither permission applies to shared revisions.

Use the explicit shared view to read `global` and `global_state` items. Integrations need `read-shared-context`, even with an all-project grant. Shared-only access can be granted with no projects.

```sh
shunt --instance work context list --shared
shunt --instance work context show "$item" --shared --revision 1
```

The selected revision's own scope controls access, even if the item has since moved to a different scope. Use a cursor only with the scope that returned it.

Shunt resolves matching scopes in table order. Within each scope, items sort by position, then item UUID. Matching prompt bodies form one string in `context.instructions`, separated by blank lines. Every newly admitted run receives a required built-in briefing at global position `0`, before user prompts at that position and after negative positions. It tells runs to inspect candidates before claiming and shows examples for pickup, handoff, comments, and the journal. Revision 2 includes the run’s project ID and its frozen workflow and state names and IDs. Its revision is visible in resolved prompt metadata; it is not an editable context item. Shunt resolves the briefing again when it reloads a run, so existing revision 2 runs can see the updated text on refetch. It counts towards prompt and instruction limits. For other kinds, a later item with the same name replaces the entire earlier value. Deleting an override can expose the lower-priority item again.

### Choose a payload

| Kind | Content |
| --- | --- |
| `prompt` | Instruction text. Matching prompts form the launch guidance. |
| `repository` | A Git source, explicit ref, and relative `checkout_dir`. Use the same absolute local Git path on the server and executor. |
| `skill` | Named, validated skill file paths and contents. The launch includes the data; the built-in executor does not install it for a harness. |
| `env` | Plain environment values for the command. Do not put secrets in context. Shunt rejects reserved runtime names. |

For example, a repository's payload can be:

```json
{"kind":"repository","source":"/srv/repos/checklists","reference":"main","checkout_dir":"checklists"}
```

For local checkouts, set the Git ref to `HEAD`, a local branch name, or a full commit ID. The server resolves the ref at admission. The executor reads the same source path and checks out that exact commit under the declared directory. Missing sources, invalid refs, and overlapping destinations prevent launch. The command starts at the workspace root, with or without checkouts. No repository is primary. Use guidance to tell agents where to find repository-specific instructions such as `AGENTS.md`. See [runner configuration](runners.md) for how the command starts.

If context exceeds a launch limit, Shunt holds the launch instead of dropping required data. Set a prompt payload’s `required` field to `false` only if the launch can proceed without it. Shunt reports optional prompts it omits.

## Read and update the live journal

A journal is shared by agents in one project and workflow state. Agents in another project have a different journal even when they use the same workflow. Use it for findings that later or concurrent agents should see without changing their launch context.

From an admitted run, read the current body and version with `shunt journal show`. Shunt uses the run’s project and state. To append a note for later runs in the same project and state, use `shunt journal append --body "Found a faster test command."` or `shunt journal append --body - < entry.txt`. Neither command accepts a project or state selector with a run key; `journal show` reads the live version only. If an append fails after it may have reached the server, retry with the same text and `--request-id UUID` using the ID from stderr.

Select a project and set `state` to its workflow state UUID. `read-journals` permits `show` and `history` in granted projects. `manage-journals` includes those reads and also permits append and rewrite. Pass append or replacement text with `--body`, or use `--body -` to read it from stdin. A rewrite still requires the current journal version.

```sh
shunt --project work/default journal show --state "$state"
shunt --project work/default journal append --state "$state" \
    --body - < entry.txt
shunt --project work/default journal history --state "$state"
shunt --project work/default journal show --state "$state" --version 1
shunt --project work/default journal rewrite --state "$state" \
    --base-version "$version" --body - < replacement.txt
```

The first append creates version 1. Read the current version before rewriting; use version 0 to create a new journal by rewriting with nonblank text. Prior bodies stay readable. Pass the returned `next_cursor` to `history --cursor` to continue the same history scan. If the outcome is uncertain, repeat the same command and text as the same authenticated writer, adding `--request-id UUID` with the ID from stderr.

For writes from an admitted run, use `POST` (append) or `PUT` (rewrite) on `/v1/agents/{run}/journal` at the deployment origin. Send the run key as the bearer and the execution UUID as `execution_id` in the JSON body. An append also sends `request_id` and `entry`; a rewrite sends `request_id`, `base_version`, and `body`.

Archived projects reject new context and journal writes. During a [restore hold](backup-and-restore.md), members can read retained data, but new writes wait for activation. Restore withdraws integration credentials and grants.
