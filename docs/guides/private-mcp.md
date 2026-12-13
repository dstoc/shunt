# Connect a private Shunt integration to ChatGPT

Run one adapter for **one ChatGPT user, one Shunt instance and one integration key**. The adapter exposes a loopback Streamable HTTP endpoint at `/mcp` for the [Secure MCP Tunnel](https://developers.openai.com/api/docs/guides/secure-mcp-tunnels). The integration's ordinary Shunt grants determine access. Do not expose this endpoint on the public internet or share it between users.

## Start the adapter

1. Use an integration key for the selected Shunt instance. Configure `SHUNT_API_KEY` as for the [integration CLI](integrations.md); a member, runner or run key does not work. Set `SHUNT_SERVER` to the upstream Shunt API origin, such as `https://shunt.example.ts.net` or `http://127.0.0.1:3000` (the default). Plain HTTP is allowed only with a numeric loopback address. Omit credentials, paths, queries and fragments. The adapter verifies HTTPS certificates, connects directly without a client proxy, and does not follow redirects. This does not change the loopback `/mcp` endpoint used by the tunnel.
2. Create a private directory owned by the adapter user (mode `0700`) for its SQLite subscription file. Each connection needs its own file. The adapter requires a regular file, mode `0600` or stricter, and holds an exclusive lock while running. Protect it like a secret: it contains callback signing keys. Do not use a Shunt database or share state across connections.
3. Create `mcp.toml` with these three fields:

   ```toml
   listen = "127.0.0.1:8787"
   state_file = "/absolute/private/shunt-mcp/subscriptions.sqlite"
   callback_origin = "https://receiver.example"
   ```

   Replace the example callback origin with the exact HTTPS origin approved for your ChatGPT event receiver. Subscription requests can select a path on that origin, not another origin. Do not put signing keys or the Shunt bearer in this file.

4. Start `shunt --instance work mcp --config mcp.toml`, replacing `work` with your instance ID. Configure your private tunnel client to reach the reported loopback URL, including `/mcp`. Keep the tunnel and adapter within the same isolated host or network namespace. Host and Origin checks are not proof of a ChatGPT user's identity: another local process able to reach the loopback port could act as this integration. No public listener or OAuth fallback is provided.

## Operator logs

The adapter writes its loopback readiness URL and tool name, outcome, and elapsed
milliseconds for each call to stdout. Unknown tool names are logged as
`unknown`. It also reports terminal callback delivery failures, exhausted
retries, and event checkpoint resets. Routine delivery attempts are silent.
Logs omit tool arguments, results, request IDs, credentials, upstream and
callback URLs, and issue data. The MCP protocol still uses the HTTP endpoint,
not stdout.

## Tools and access

| Tool | Required authority |
| --- | --- |
| `server_info` | Valid integration key; no grant required. Reports `adapter_version` and `server_version`. An upstream with no version endpoint returns `null` for `server_version`. |
| `list_issues` | `read-issues` in the named project. Optional limit and cursor paginate results. |
| `show_issue` | A current route or `read-issues` in the named project. Returns the parent, children and [typed blockers](issues-and-workflows.md#group-work-under-a-parent). A route alone shows same-project relations without granting access to the related issues. Identify the issue by number (as a string) or UUID. |
| `list_projects`, `show_project` | Require `read-projects`. Continue listing with `next_after`. |
| `list_issue_comments`, `list_comment_revisions` | A current route permits listing current comments. Reading revisions or listing comments off route requires `read-issues`. Use a comment's `issue_version` as `comment_version` when reading revisions, and pass `next_after` to resume either listing. |
| `list_routed_issues` | Requires a project grant. Returns one complete snapshot of this integration's current queue, with issue titles and without a live watch or resume token. If titles exceed the snapshot limit, returns all rows without titles. An oversized or incomplete metadata-only snapshot fails. |
| `list_routed_issue_actions` | Requires a project grant and current routing. Shows permitted action IDs, versions, gates, and any exact pull request evidence exposed by the current action view. |
| `take_routed_issue_action` | Uses the same grant and routing checks. Pass the observed issue version, workflow revision, action ID, and evidence version IDs required by that action. |
| `list_runs`, `show_run` | Require `read-runs` in the named project. List up to 32 runs per page or show one run and up to 32 claim outcomes. |
| `list_run_usage`, `show_run_usage` | Require `read-usage` in the named project. List up to 32 settled runs per page or show usage for one settled run. |
| `create_issue` | Requires `create-issue`. Supply a nonblank title, and an optional description (each at most 8192 UTF-8 bytes). Optional `workflow_id` selects an active workflow in the instance. Otherwise uses the project default. Optional `parent` names an issue in the same project by number or UUID. The new issue starts in the current initial state. Retry an uncertain creation only with the same project, request UUID, workflow selector, and content. |
| `edit_issue` | Requires `edit-issue`. Set a title, a description, or both in one write. Use an empty description to clear it. Omit `base_version` to use the current issue. |
| `edit_issue_title` | Requires `edit-issue`. Replaces the title; omit `base_version` to use the current issue. Even an unchanged title advances the version. |
| `change_issue_label` | Requires `edit-issue` or legacy `edit-labels`. Add or remove one exact, case-sensitive label at the observed issue version. The receipt reports the resulting version and whether the label changed. |
| `change_issue_blocker` | One routed endpoint suffices within one project. Otherwise grant `edit-issue` or legacy `edit-issue-relations` in both projects. Add or remove a blocker edge within this instance. |
| `park_issue` / `resume_issue` | Requires `park-issue`. Park an established issue (withdraws any claim) or resume eligible work. Supply the observed issue version. Resume does not guarantee a run. |
| `direct_move_issue` | Requires `direct-move`. Move a known approved issue directly to a different state by UUID, optionally in a different workflow. Supply the observed issue version. This does not run a named transition and can revoke an active claim. |
| `review_issue_proposal` | Requires `review-proposals`. Approve or reject a known pending proposal using its observed version. This tool cannot discover proposals. |
| `change_issue_parent` | Supply `project`, `child`, and `edit`. Use `{"action":"add","target":"12"}`, `{"action":"move","from":"12","to":"13"}`, or `{"action":"remove","target":"13"}`. All issues must be in one project. Each changed edge needs a routed endpoint unless the integration has `edit-issue` or `edit-issue-relations`. |
| `change_issue_duplicate` | Without `edit-issue` or legacy `edit-issue-relations`, each changed link needs a routed endpoint. A move requires the alias or both targets routed to the integration. Add, conditionally move or remove a duplicate target in one project. |
| `append_issue_comment` | Requires a project grant and either `edit-issue` or a current route to the integration. `read-issues` alone is not enough. |

Project and issue tools take a project ID in the configured instance, except for the instance-wide project list. The [configuration tools](#instance-configuration) operate on the whole instance. A caller cannot override the instance, credential or server. Each tool makes one Shunt request. For comments, title edits, and label changes, supply the observed `base_version` to reject a stale write or omit it to write against the current issue. If the result is uncertain, resend the same arguments and request ID. For an intentional new comment after a version conflict, inspect the issue first and use a fresh request ID and base version. The adapter never silently retries with a newer version.

**Request IDs and retries.** `request_id` is optional for `create_issue`, `append_issue_comment`, `append_journal`, `replace_journal`, and `attach_issue_artifact`. If omitted, the adapter generates a UUID for that call. A tool error includes that UUID in both the error text and `structuredContent.request_id`. To retry an uncertain write, supply that UUID and keep every other argument unchanged. Omitting it again starts a new operation. If you need to recover even when the entire MCP response is lost, supply and save your own UUID before the first call.

Create, title, and label grants do not require current routing or grant issue reads. Title and label edits have no replay receipt. If an edit conflicts or its outcome is uncertain, inspect the issue (with read authority) before deciding whether to submit a new edit. The adapter never refreshes a version or retries for you.

Relation edits return an acknowledgment, not a version or a replay receipt. Repeating an edit may be a no-op, but Shunt still checks the current relation and authority. The adapter does not retry. Inspect the relation after a conflict or uncertain result.

A routed transition has no replay receipt or automatic retry. After a conflict or uncertain result, inspect current state before deciding whether to take a new action. Routed tools do not require `read-issues` or grant general artifact access.

## Artifact metadata

A current route in a granted project permits these reads for that issue.
To read other issues’ artifacts, grant `read-artifacts` on the project.

- `list_issue_artifacts`: List artifact names and current version metadata.
  Pass `next_after` as `after` to continue on the same issue.
- `show_issue_artifact`: Read metadata for a named artifact. Omit `version`
  for the current version, or set it to an exact numbered version.
- `list_issue_artifact_versions`: Read current and older version metadata.
  Pass `next_before` as `before` with the same issue and name to continue.

Metadata includes the version number, its immutable UUID, issue version, kind,
and content type when available. The tools do not return artifact contents,
link URLs, or folder manifests and cannot attach or remove anything.

### Read artifact content

`read_issue_artifact` uses the same authorization as
metadata and existing downloads. Pass the project, issue number or UUID,
exact artifact name, and a positive `version` from metadata. The tool resolves
that numbered version, then reads the manifest or bytes by its immutable UUID.
Shunt checks the project grant for both requests, including each folder-member
read. There is no new grant and no separate download URL.

- Text up to 8 KiB, links, and pull-request URLs are inline. The adapter never
  fetches a returned URL.
- Files, larger text, and folder members are MCP embedded resources with a
  base64 `blob`. Filename, size, SHA-256, content type, and resource URI appear
  separately in the result metadata. The URI identifies the embedded payload;
  it is not a download URL or a separate `resources/read` endpoint.
- A folder read returns its manifest (up to 16 entries) with each relative
  path, byte count, and SHA-256. To read a file from that folder, repeat the same
  read with its exact `member_path`. Each artifact or member fits Shunt's
  existing 64 KiB limit and is returned in one result.

An agent host with access to raw MCP results can write the decoded bytes to
its workspace, verify the SHA-256, and return only metadata to the model.
The adapter does not write host paths or control which content other MCP
hosts expose to their models. Do not print the raw result or blob in chat if
the goal is to keep file bytes out of model context.

### Attach inline evidence

`attach_issue_artifact` requires an actionable issue currently routed to this
integration in a granted project. Supply the project,
issue, exact name, observed issue version, and an `artifact`:
`{"kind":"file","content_base64":"AP8="}`, `{"kind":"text","text":"..."}`, `{"kind":"link","url":"https://..."}`, or
`{"kind":"pull_request","url":"https://..."}`. Files accept up to 64 KiB of bytes in standard base64 and an optional concrete media type. Text can specify a concrete
`content_type` (default `text/plain`). Links accept HTTP or HTTPS; pull requests
require HTTPS. Neither accepts credentials in its URL. No URL is fetched.

One call adds an immutable version and advances the issue version, without
transitioning it. The receipt returns only `version_id`, `version`, and
`issue_version`. After an uncertain result, repeat the exact arguments and
request UUID only; an authorized replay returns the original receipt. Do not
automatically retry a conflict with a newer version. The tool does not read host paths or upload folders.

## Run history and usage

Run history and usage use separate grants. Neither requires the issue to be
routed to the integration. Continue either list by passing its `next_cursor` as
`cursor` with the same project and other arguments. The adapter returns one
page per call. Usage windows use Unix seconds, including `since` and excluding
`until`. Counters are null if no run-scoped usage was reported; individual
unknown counters are also null. Run history marks claim outcomes as truncated
when more than 32 are available.

Run history does not include usage, and usage does not include run status or
claim outcomes. Neither exposes logs, runner identities, launch inputs, raw
provider reports, or billing.

## Context and journals

- `list_project_context` and `show_project_context` require `read-context` or
  `manage-context` in the named project. They include project-state items but
  exclude shared items.
- `list_shared_context` and `show_shared_context` require
  `read-shared-context`. They include only instance and shared-state items
  and work with a no-projects grant. They do not accept a project.
- `create_project_context`, `replace_project_context`, and
  `delete_project_context` require `manage-context` in the selected project.
  Create takes a fresh item UUID. Replace and delete take the observed revision.
  Create and replace take a complete item: position, name, and a typed prompt,
  skill, repository, or environment payload. Specify a workflow state UUID for
  state-specific context, or omit it for the entire project. Replacement does
  not change an item's kind. Deletion tombstones the item without purging its
  retained revisions and cannot be undone.
- Context writes can change instructions, skill files, repository checkouts,
  and non-secret environment settings for future launches. The adapter stores
  the supplied text; it does not run it or fetch repositories. Do not put
  credentials in context. After a failed or uncertain write, read the current
  item before deciding what to do. The adapter does not retry or refresh the
  revision.
- `show_journal` and `list_journal_versions` require `read-journals` or
  `manage-journals` in the named project. Supply a known workflow state UUID.
  Omit `version` for the current journal. The version list contains metadata,
  not journal bodies.
- `append_journal` and `replace_journal` require `manage-journals` for the
  selected project. Supply its workflow state UUID.
  Append takes a nonblank entry (up to 8 KiB). Replacement takes the complete
  new body (up to 64 KiB) and the version you observed. Use base version 0
  to create a nonblank journal, or an exact empty string to clear an existing
  journal. Neither operation deletes retained versions.
- If a write result is lost, repeat the same tool with the **exact same**
  arguments and request UUID under the same grant. The adapter never retries
  or selects a newer version. After a conflict, read the journal before deciding
  whether to make a new write.

Context lists contain metadata, including deleted items. Use the item's UUID
with a show tool to retrieve its contents. A deleted revision has a null
payload; pass a retained `revision` to retrieve earlier contents. Every
revision is visible only in its own scope. For either context list or the
journal version list, pass `next_cursor` as `cursor` to continue with the
same scope. Each call returns one page of up to 32 records.

The read tools only return stored data. They do not execute prompts, skill files,
or journal text. Context item details can include full skill files,
repository references, and plain environment values. Use those values only
for non-secret settings; the adapter does not redact selected content.

## Instance configuration

A dedicated administration connection can manage configuration without access to
any project. The server checks the integration grant on every request.

- With `read-workflows` or `manage-workflows`, use `list_workflows` (pass
  `next_after` back as `after`) and `show_workflow` (optionally at a saved
  revision). With `manage-workflows`, use `create_workflow` with a complete
  new definition and no revision; use `replace_workflow` with the complete
  edited definition, retaining its ID and observed revision. Retire an unused
  workflow with `retire_workflow` and its observed revision.
- With `manage-routing-policy`, use `show_routing_policy` and
  `replace_routing_policy`. Supply the complete Rego source (up to 16 KiB UTF-8)
  and the observed `base_revision`. No workflow permission is implied.
- Conflicts are reported without retrying. Read the current configuration after
  a conflict or uncertain write before deciding whether to make another change.
  Instance configuration tools do not accept a project, instance override, or key.

Ordinary MCP requests retain their 32 KiB limit. These writes have larger,
operation-specific JSON-RPC limits:
- Inline artifact attachment allows 64 KiB of exact UTF-8 content plus JSON escaping and bounded envelope overhead.
- Workflow create and replace allow the compact workflow JSON limit plus 1 KiB.
- Routing policy replacement and journal append or replacement allow the
  maximum JSON-escaped source or text plus 1 KiB. The decoded limits are
  16 KiB for policy source, 8 KiB for journal entries, and 64 KiB for full
  journal bodies.
- Project context create and replace allow the encoded context item limit
  plus 1 KiB. A skill can contain up to 128 KiB of decoded paths and content
  combined. Context deletion remains subject to the ordinary 32 KiB limit.

## Verify event delivery

All [MCP events](https://developers.openai.com/plugins/build/mcp-events) require an explicit project ID in the connection's instance:

- `shunt.test` checks delivery. It requires `read-issues` and sends one synthetic occurrence per new subscription. A refresh does not send another.
- `issue.routed` reports entries into the integration's queue. A project grant is sufficient; `read-issues` is not required. The callback's `data` is `{"project":"ops","issue":"<issue UUID>"}`. Read the current permitted actions before deciding what to do. Initial queue contents, updates, and exits do not notify.
- `issue.changed` requires `read-activity` and the UUID of one public issue in the named project. The callback's `data` contains only `project`, `issue`, and `kind` (`created` or `updated` from Shunt's coarse feed). There is no project-wide subscription or catch-up on first subscribe. This event does not distinguish comments, labels, artifacts, or workflow transitions, and never includes quarantined proposals.

The adapter stores the Shunt checkpoint privately, in the same transaction as pending events. It resumes after a restart. If Shunt rejects the checkpoint, it takes a new quiet snapshot; entries missed across that gap are not reconstructed. Use `list_routed_issues` to reconcile the current queue. Caller-supplied replay cursors are not supported.

The adapter reads up to one routed page (64 occurrences) or one issue change per subscription at a time and waits for delivery to settle before advancing. An idle source read yields to other subscriptions after two seconds. Callback retries use the same event ID. If an issue is no longer routed here, the adapter drops its pending routed occurrence without sending it. For an issue change, the originating checkpoint must still be valid under the current grant and the same issue must remain visible.

Callback verification and delivery use HTTPS, signed requests and the approved origin. The private outbox retains the event ID, occurrence timestamp and body across restart. A retry has a fresh signature timestamp, so receivers must deduplicate by event ID. A subscription may live for up to 24 hours. Each adapter admits at most 64 subscriptions and attempts a delivery at most eight times. Unsubscribe, expiration or loss of project access suppresses subsequent sends; a receiver's HTTP 410 removes the subscription, and 413 ends delivery of that event.

The adapter checks Shunt authority before starting each send. It cannot recall an in-flight request or observe a ChatGPT connection being unlinked through the tunnel. To disconnect, unsubscribe when possible, then stop the adapter and revoke its Shunt key. Protect or securely remove its private state according to your retention policy.

## Before enabling a real connection

Automated tests exercise the Shunt entry point with a disposable server and rehearse callback verification, retry, restart, key rotation and revocation with a mock receiver. They do not establish account isolation on ChatGPT. Before granting a real integration access, verify two distinct users in the same ChatGPT workspace cannot list, invoke, refresh or receive each other's private connection; then disconnect/revoke one and verify the other still works. Start with synthetic data only.
