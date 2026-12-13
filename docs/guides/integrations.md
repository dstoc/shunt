# Integrations

An **integration** is an automated external participant—such as a CI watcher, PR bot, or supervisor service—that connects to Shunt under a named actor identity (for example, `ci` or `supervisor`).

Integrations act within strict boundaries:
- They can only access projects explicitly included in their **grant**.
- They cannot claim work as an agent.
- Ordinary workflow actions require **both** a current project grant and a matching [routing destination](routing.md) (`external_actor` or `any_actor`).
- Additional powers (creating issues, direct moves, managing context or journals, reviewing quarantined proposals) must be granted explicitly as capabilities.

## 1. Register an integration key

Only the instance owner can manage integration credentials. Run these commands with your direct-user key and an explicit `--instance` (or `SHUNT_INSTANCE`):

```sh
umask 077
shunt --instance work integration key register ci --key-out ./ci.key
```

The CLI creates a private `0600` file containing the bearer key and prints only public key metadata to stdout. Give `ci.key` only to the integration service, which sets it in `SHUNT_API_KEY`.

### Find enrolled integrations

Run `shunt --instance work integration list` with the instance owner's key. The JSON page shows actor names, integration IDs, and whether each key is active. Revoked integrations remain listed with an inactive key. The list does not return credentials or grant details. Pass `next_after` to `--after` for the next page in the same instance. Use `integration key show ACTOR` or `integration grant show ACTOR` for details.

### Inspect, rotate, or revoke a key

Read the current key `version` before rotating or revoking:

```sh
shunt --instance work integration key show ci
shunt --instance work integration key rotate ci --base-version "$key_version" --key-out ./ci-new.key
shunt --instance work integration key revoke ci --base-version "$key_version"
```

- **Rotation** writes a new private file, invalidates the old key and its stream cursors, and preserves the actor's project grant.
- **Revocation** ends access immediately and retires the actor's grant. Re-registering that actor later does not restore its old grant.

## 2. Grant project access and capabilities

A newly registered integration has no grant. The instance owner controls project selection and capabilities. Read the opaque `version` token with `integration grant show` before changing or revoking it:

```sh
grant_version=$(shunt --instance work integration grant show ci | jq -er .version)

# Grant access to specific project IDs with chosen capabilities
shunt --instance work integration grant set ci default ops \
  --capability create-issue \
  --base-version "$grant_version"
```

Pass `--all` instead of project IDs to grant access to every project in the instance, including projects created later:

```sh
shunt --instance work integration grant set ci --all \
  --capability review-proposals \
  --base-version "$grant_version"
```

To remove the grant and all its capabilities without revoking the key:

```sh
shunt --instance work integration grant revoke ci --base-version "$grant_version"
```

> Each `integration grant set` replaces **both** the project selection and the capability set. Grant only the minimum capabilities an integration needs.

### Work on a routed issue

A project grant with no extra capabilities is enough while the issue is actionable and routed to this integration. For example, if issue 42 is routed to you, you can inspect its current comments and read an older artifact version.

```sh
shunt issue show work/ops/42
shunt issue comments work/ops/42
shunt artifact get work/ops/42 proof --version 2 --out proof
```

The issue view shows up to 32 direct links in each blocker direction within the project, with truncation flags, and the direct duplicate target if present. Seeing a related ID gives no access to that issue or its evidence. Each request checks access again, including later pages and individual folder members.

You can add or remove a same-project blocker or duplicate link when either endpoint is routed to you. Moving a duplicate changes two links, so you need the alias or both the old and new targets routed to you. Shunt checks the direct endpoints in the write transaction, even for a repeat. A newly blocked dependent or duplicate alias can lose its route immediately. In that case a retry or undo needs another qualifying endpoint or an explicit relation capability.

### Available capabilities

| Capability | What it allows within granted projects |
| --- | --- |
| `create-issue` | Create issues in the default or a selected workflow’s initial state (`issue create TITLE --workflow-id UUID`). |
| `direct-move` | Move an approved issue between different backlog, active, or terminal states without taking a configured transition (`issue move`). |
| `edit-issue` | Edit titles, descriptions, labels, blockers, parent links, and duplicate links, and append new comments, without requiring a route. Every relation endpoint must be in a granted project. |
| `edit-issue-relations` (legacy) | Add or remove blockers, and add, move, or remove parent or duplicate links only. Every supplied endpoint must be in a granted project. |
| `park-issue` | Park and resume issues. Parking ends any live claim on that issue without adding a strike. This does not allow standalone claim revocation. |
| `edit-labels` (legacy) | Add or remove issue labels only (`issue label add`, `issue label remove`). |
| `manage-context` | Read and write project-scoped launch context items (`context`). Excludes instance-wide shared items. |
| `manage-journals` | Read, append, and rewrite project state journals (`journal`). |
| `read-projects` | List granted projects and inspect their default workflow, pause, and archive settings. |
| `read-activity` | Follow coarse issue changes in granted projects. |
| `read-issues` | List and inspect shared issues, labels, comments, and retained comment revisions. Relations omit endpoints or resolution paths outside the grant. |
| `read-artifacts` | List attachments, inspect retained versions, and retrieve their exact stored contents. |
| `attach-artifacts` | Also attach folder snapshots to issues currently routed to the integration. |
| `read-context` | List and read context in granted projects, including project-state context and retained revisions. Excludes shared context. |
| `read-journals` | Read the current and retained journal versions in granted projects. |
| `read-runs` | Read shared run metadata and claim outcomes in granted projects. |
| `read-usage` | Read numeric usage for settled runs in granted projects. |
| `read-shared-context` | List and read shared instance and shared state context using the explicit `--shared` on `context list` or `context show`. Excludes project context. |
| `review-proposals` | Approve or reject quarantined issues created by agents (`issue approve`, `issue reject`). |

### Delegate instance configuration

Use a separate integration identity for configuration when possible. These capabilities apply to one instance, independent of which projects its grant names.

| Capability | What it allows in the instance |
| --- | --- |
| `read-workflows` | List and show shared definitions, including workflows that no project uses. |
| `manage-workflows` | Read, create, edit, and retire shared definitions. Normal validation, revision, and live-reference checks apply. |
| `manage-routing-policy` | Inspect and replace the routing policy with `routing show` and `routing set`. Normal validation and revision checks apply. The capability does not allow editing workflows. |

```sh
grant_version=$(shunt --instance work integration grant show configurator | jq -er .version)
shunt --instance work integration grant set configurator --no-projects \
  --capability manage-workflows --base-version "$grant_version"
```

`--no-projects` sets an active grant without project membership. It does not mean `--all` or revoke the grant. The equivalent API scope is `{"scope":"no_projects","capabilities":["manage-workflows"]}`. Configuration grants do not let an integration inspect project work or receive routed issues, even if the policy names that integration as a destination. An owner can deliberately combine instance capabilities with project access in the same grant.

### Edit relationships and control issue pickup

These capabilities use the ordinary issue commands without requiring the issue to be routed to the integration:

```sh
shunt issue block work/ops/42 work/docs/8
shunt issue parent add work/ops/42 work/ops/20
shunt issue duplicate move work/ops/42 work/ops/12 work/ops/19
shunt issue park work/ops/42 --base-version 5
shunt issue resume work/ops/42 --base-version 6
```

With `edit-issue` or `edit-issue-relations`, blockers may cross granted projects within one instance. Parent and duplicate links stay within one project. Send `POST /v1/projects/{project}/issues/{child}/parent` with `{"action":"add","target":"20"}`, `{"action":"move","from":"20","to":"21"}`, or `{"action":"remove","target":"21"}`. To create a child, include `"parent":"20"` in the create request. Shunt updates existing dependent issues as their blockers change, but this does not grant access to those issues. Resuming an issue does not bypass blockers, routing rules, project pause, or archiving.

### Read shared work

Use the usual project-qualified commands. These capabilities are independent and do not require an issue to be routed to the integration.

```sh
shunt --instance work project list
shunt --project work/ops project show
shunt issue show work/ops/42
shunt issue comments work/ops/42
shunt artifact get work/ops/42 proof --version 2 --out proof
```

The shared issue view does not include execution details, private activity, or artifact evidence. Use the routed actions endpoint for the existing action and evidence preflight. Artifact downloads read stored contents only and do not fetch external URLs. Every request, including each folder member download, checks the current credential and grant. Explicit read capabilities continue to cover archived projects while the grant remains active. None of the read capabilities authorizes a change.

### Read issue changes

Use a selected project to watch its public issue changes, or supply an issue to watch only that one. Add the `read-activity` capability to the project grant.

```sh
shunt --project work/default issue watch --changes
shunt issue watch work/default/42 --changes
shunt issue watch work/default/42 --changes --after "$checkpoint"
```

The opening frame has an opaque `through` checkpoint but no snapshot or history. Each later frame has the issue UUID and either `created` or `updated`. Save `through` after processing each frame. Resume with the same project, target, and grant. Open without a checkpoint after rotating the key, changing the grant, or restoring the deployment.

The changes feed does not include run or route details, private proposals awaiting approval, or events for related issues. It grants no access to issue records and does not change the routed watch or queue. Integrations use the qualified watches; the legacy bare issue activity URL is for members.

## 3. Follow routed work

### Project-scoped SSE queue (recommended)

An integration with a current project grant can stream its routed issues via Server-Sent Events:

```text
GET /instances/{instance}/v1/projects/{project}/activity
Authorization: Bearer <integration-key>
```

This endpoint takes no query parameters:

1. Connect without `Last-Event-ID` to receive one complete **snapshot** frame. Apply the entire snapshot before saving its SSE event ID.
2. On reconnect, send the saved opaque ID in the `Last-Event-ID` header. Apply each subsequent frame before advancing your saved position.
3. Reconnect from a fresh snapshot after a grant replacement, key rotation, or server restore.
4. A grant withdrawal or restore hold closes the stream (a frame already in transit may still arrive).

### CLI queue and issue watch

For a one-time list, run `shunt --project work/ops issue queue` (or set `SHUNT_PROJECT=work/ops`). The command prints the current routed queue as `{"issues":[...]}`, with each issue’s title, and exits, including `{"issues":[]}` when there is no routed work. If the titles would exceed the snapshot size limit, the command returns the same queue without titles. It uses the same project grant as the routed watch, not the broader `read-issues` capability. The MCP equivalent is `list_routed_issues`.

To follow changes, select any granted project. Watch a single issue by UUID or number in that project, or by a fully qualified issue number.

```sh
shunt --project work/ops issue watch --queue --snapshot
shunt issue watch work/ops/42 --snapshot
```

The CLI writes one JSON object per line. Start from the snapshot, apply each subsequent `page`, and save the line’s opaque `through` token only after processing the whole line. Pass it as `--after TOKEN` to resume the same watch. To select a project without `--project`, set `SHUNT_PROJECT=work/ops`. Watch each granted project separately. Follow a single issue only while it is routed to that integration.

An integration watch does not accept state, kind, or time filters. For a large snapshot, Shunt can refuse the connection instead of returning an incomplete queue.

### Read context and journals

Grant `read-context` or `read-journals` for project-scoped reads. `manage-context` and `manage-journals` include the corresponding project-scoped reads. Neither permission exposes shared context.

Grant `read-shared-context` and select the instance explicitly for shared reads. This capability works with `--no-projects` and does not confer access to any project.

```sh
shunt --project work/ops context list
shunt --project work/ops journal show --state "$state"
shunt --instance work context list --shared
shunt --instance work context show "$item" --shared --revision 1
```

A retained context revision is visible only within that revision’s scope. Continue a listing with its original scope.


## Read shared run metadata or usage

Use `--project INSTANCE/PROJECT` or set `SHUNT_PROJECT` to select a granted project. Neither permission requires an issue to be routed to the integration, and both work for archived projects.

- `read-runs`: use `shunt agent list` for active and settled runs in registration order. Use `shunt agent list --cursor CURSOR` to continue. Use `shunt agent history RUN` for one run and up to 32 claim outcomes. The response marks a truncated claim list.
- `read-usage`: use `shunt usage show RUN` for one settled run, or `shunt usage export --since FROM --until TO` for a page of settlements. Pass its cursor to `--cursor` with the same interval. Windows use Unix seconds and exclude the end. Counters are null when no explicitly run-scoped report was supplied; provider totals and unscoped reports are not shared. Individual unknown counters are null.

The two permissions are independent. Run history does not expose usage; usage does not expose claims or run status. Neither exposes logs, raw reports, runner identity, launch input, paths, or billing. Private owner and member run commands keep their original behavior.

## 4. Inspect and act on issues

Queue membership does not authorize a transition by itself—an issue's state, route, or workflow may change before you act. Always inspect `issue actions` first with the integration key and an explicit project (or `INSTANCE/PROJECT/NUMBER` reference):

```sh
export SHUNT_API_KEY="$(cat ./ci.key)"

actions=$(shunt --project work/default issue actions 1)
shunt --project work/default issue transition 1 accept \
  --base-version "$(printf '%s' "$actions" | jq -er .version)" \
  --workflow-revision "$(printf '%s' "$actions" | jq -er .workflow_revision)"
```

On a routed issue, use `shunt artifact attach ISSUE NAME` for a file, text, link or pull request. Folder uploads also require `attach-artifacts`. Supply the observed issue version. The route and grant must still permit the upload when it finishes. An attachment keeps the issue in its current state; inspect the action again to see its current evidence. The folder capability does not authorize off-route reads or reaffirmation.

If the transition requires evidence, read `artifact_gates` from `issue actions` and pass one `--evidence-version UUID` per satisfied gate in definition order. If Shunt returns HTTP 409, inspect the issue again before retrying.

An integration can also append to an issue currently routed to it in a granted project:

```sh
shunt issue comment work/default/1 --base-version 7 --body 'CI is running.'
```

Get the current version from `issue actions`. Omit `--base-version` if the comment does not depend on what you read. A successful comment advances the issue version, so check the new version before taking a workflow action.

The project grant and current route are sufficient to append a comment. With `edit-issue`, the issue does not need to be routed to the integration, even if it is terminal. You can list current comments on routed issues. Reading retained revisions or listing comments off route requires `read-issues`. Integrations cannot edit comments. To retry a lost response, reuse the same `--request-id`, issue, text, and base version (or omit it again). The actor must still have a valid key, project grant, and either `edit-issue` or the current route. After restoring a backup, old comments remain in history but integrations cannot replay their old receipts.

With the corresponding capability granted, integrations can also:
- Create issues (`shunt --project work/default issue create ...`)
- Approve or reject quarantined agent issues (`shunt issue approve work/default/2 --base-version "$v"`)
- Directly move issues (`shunt issue move work/default/2 "$state_id" --base-version "$v"`)
- Manage project-scoped [context and journals](context-and-journals.md)

### Change issue metadata

`edit-issue` applies whether or not an issue is routed to the integration. Set a title, description, or both in one edit. Pass an empty description to clear it. Existing `edit-issue` grants gain these permissions on upgrade; review grants if an integration should not have them. The legacy `edit-labels` and `edit-issue-relations` grants remain accepted and retain only their narrower write permissions. `direct-move` remains separate. Supply a base version to limit the write to the version you observed. Read it with `issue show` and `read-issues`, or use a version you already obtained through an authorized observation of the issue.

```sh
shunt issue edit work/ops/42 --title "Verify upstream changes" --description "Check the new upstream API." --base-version "$version"
shunt issue label add work/ops/42 manual-check --base-version "$version"
```

Omit `--base-version` to apply the write to the current issue. A label change returns only `version` and `changed`, even if the label already had the requested state. Listing labels requires `read-issues`.

## Restore behavior

Restoring a deployment backup **retires all integration credentials and withdraws all integration grants** from the snapshot. After [activating a restored instance](backup-and-restore.md#reconcile-and-resume), re-register any integration that still needs access (passing `--base-version` from `integration key show ACTOR` when reusing an existing actor name) and issue a fresh grant.

## Next steps

- [Routing policies](routing.md) — Route ready issues to `external_actor` or `any_actor`.
- [Issues and workflows](issues-and-workflows.md) — Full details on actions, artifact gates, and direct moves.
- [Issue activity](issue-activity.md) — CLI watch modes and checkpoint formats.
