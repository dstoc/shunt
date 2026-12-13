# Issues and workflows

An issue belongs to a project and follows a workflow. A workflow defines the states an issue can enter, the actions that connect them, and the evidence required by each action. The [routing policy](routing.md) decides who can act on ready work. See [Core concepts](concepts.md) for the mental model, and [Quickstart](quickstart.md) for the `work/default` setup used in the examples below. Replace those IDs with yours.

## Find and create issues

```sh
export SHUNT_PROJECT=work/default
shunt issue create 'Review the checklist' --description 'Confirm the release steps.'
shunt issue list
shunt issue list --search checklist --output table
shunt issue show work/default/1
shunt issue show 1
```

Pass the title as one argument. If it starts with a dash, put options first and end them with `--`, for example `shunt issue create -- '- investigate the failure'`.

An ordinary issue list hides duplicate and terminal issues. Use `--include-duplicates` and `--include-terminal` independently; an issue that is both needs both flags. The claimed and pending-proposal views do not apply these exclusions.

To list blocked work in one state, use `shunt issue list --workflow Delivery --state Review --effective-status blocked`. A workflow accepts its UUID or exact name. A state UUID works alone; an exact state name needs a workflow. An ambiguous workflow name requires a UUID. MCP `list_issues` accepts `workflow_id` and `state_id` UUIDs, the same effective statuses, and the two inclusion flags. Neither surface filters labels. List filters select inventory, not queue eligibility.

JSON distinguishes the configured workflow state, its category (backlog, active or terminal), and the issue’s effective status (for example, blocked or claimed). For a compact human view use `--output table`; add `--verbose` to see the workflow and additional fields. Follow a non-null cursor with the same project and selectors even when the page is empty. If a name changes or now resolves to a different ID, restart the query; use UUIDs for stable references.

These examples assume a fresh project, where the first issue is number 1. Otherwise, use the number from `issue list`.

Use `INSTANCE/PROJECT/NUMBER` to identify an issue without relying on shell settings. Use IDs, not display names. In a selected project, you can use a number or UUID alone. Set `SHUNT_PROJECT` for your shell or pass `shunt --project INSTANCE/PROJECT` for one command. An agent run uses its admitted project; a qualified reference must match it.

List searches match literal title text. In JSON, pass a non-null `next_cursor` to `--cursor` with the same filters to get the next page. A page can be empty and still have a cursor. Use `show` to read the full description, current version, and state. With `--output table`, the list shows the state name, category, and effective status separately. To include the workflow name and the workflow and state IDs, add `--verbose`.

Pass `--description - < description.md` to read Markdown from stdin. The new issue uses the project’s default workflow unless a member or an integration with `create-issue` passes `--workflow-id UUID`. It starts in the selected workflow’s current initial state. Agent runs cannot select a workflow; they propose issues in their own workflow. A proposed issue stays outside the workflow until a member or authorized integration approves it. Use `issue approve ISSUE --base-version VERSION` or `issue reject ISSUE --base-version VERSION`. Approval starts the first state visit. Rejection keeps the issue in history and removes its effect as a blocker.

As a member, use `shunt --project work/default issue list --pending-proposals` to find undecided proposals. Add `--output table` for a table with the qualified issue reference and version for review; JSON uses the normal issue page format. After approval or rejection, the issue disappears from this view. Keep the same project and filters when continuing a page. This filter is not available with run or integration keys.

Where a write takes a base version, use the version you observed. If Shunt reports that it changed, read the issue again before deciding whether the write is still appropriate. Where a command accepts a request ID, save it before sending a write you may need to retry. If the response is lost, reuse that ID with the same inputs.

## Understand an issue's status

In `issue show`, `workflow_state` is the workflow state UUID. `effective_status` describes whether the issue is ready, blocked, parked, or otherwise outside normal pickup. `route` shows the current destination, or why routing is held or ineligible. `pickup_hold_reason` can report a separate operational hold, such as a paused project, unavailable repository, or no free runner slot matching a routed pair (`agent_pair_unavailable`). A ready issue is not necessarily assigned to an agent.

Use `issue park ISSUE --base-version VERSION` to prevent pickup, and `issue resume ISSUE --base-version VERSION` to resume either a manually parked issue or one parked after repeated stalls. A parked issue leaves both the agent and external actor queues. Manual parking revokes any claim on that issue without adding a strike. It does not change the workflow state or cancel the rest of the run. Resume does not bypass blockers, routing, or project pause. See [project and runner controls](runner-activity.md#control-pickup-and-stop-work) to stop work already in progress.

## Comment, label, and link work

Create a second issue to try the relation commands. Use the `version` returned by `issue label list` for the label write.

```sh
shunt issue comment 1 --body 'Checklist drafted.'
shunt issue comments 1
shunt issue label list 1
shunt issue label add 1 manual-check --base-version "$version"
shunt issue edit 1 --title 'New title' --description - < description.md
shunt issue block 1 2
shunt issue unblock 1 2
shunt issue duplicate add 2 1
```

Use `--body -` to read a comment from stdin. For comment append, label changes, and issue edit, pass `--base-version VERSION` if the write depends on the issue you just read. Omit it to apply the write to the current version. Members can edit their own comments with `issue comment-edit ISSUE COMMENT --base-revision REVISION --body TEXT`. Take the original `issue_version` as the comment ID and the current `revision` from `issue comments`. Use `issue comment-history ISSUE COMMENT` to read the retained revisions. For `issue edit`, pass `--title`, `--description`, or both. Omitted fields stay unchanged. Members can use `--description -` to read Markdown from stdin and `--description ''` to clear it.

Labels are exact, case-sensitive names. Use the version from `issue label list` when adding or removing one. A label can change the published route if the instance policy reads it; it does not end a live claim.

`issue block PREREQUISITE DEPENDENT` prevents new pickup of the dependent while the prerequisite is open. A prerequisite that is a duplicate resolves to its canonical issue. To set links while creating an issue, pass repeatable `--blocked-by ISSUE` or `--blocks ISSUE`, or pass `--duplicate-of ISSUE`. These links stay within the new issue's project. A run can set either blocker relation on create without claiming the existing issue, but cannot use `--duplicate-of` on create. To edit a blocker between existing issues, an agent must hold a live claim on at least one endpoint, and both issues must be in its project.

A duplicate keeps its own history and links, but does not enter the agent queue. Use `issue duplicate move ALIAS OLD_TARGET NEW_TARGET` to retarget it or `issue duplicate remove ALIAS TARGET` to remove the link. Duplicate links stay within one project. A run can add or remove one if it claims either endpoint. Retargeting requires a live claim on the alias or on both direct targets.

### Group work under a parent

A child can have one parent in its project. It can have children of its own. To create a child of issue 12 and later change its parent, use the new issue number in the following commands. This example assumes the new number is 15.

```sh
shunt issue create "Test the import" --parent 12
shunt issue parent move 15 12 13
shunt issue parent remove 15 13
shunt issue parent add 15 12
shunt issue show 15
```

A move names the current parent and the new parent. Remove only detaches the specified parent. Retry creation with the original parent and request ID, even after a move. A run can propose a child with `--parent`. It stays quarantined until approval. To edit an existing link, a run needs a live claim on the child or on each parent in the edit.

Each issue keeps its own workflow, route and claims. An unfinished child blocks new pickup of its parent. Completing the child leaves the parent in its current state. A terminal parent stays terminal when it gains a child. If it reopens, unfinished children block pickup again. Adding a child or a blocker preserves admitted claims.

The `blockers` array in issue detail gives the declared issue, its canonical issue, completion, and the relation's `kind` and `origin`.

- `explicit` identifies a prerequisite declared on this issue.
- `inherited` identifies a prerequisite declared on the ancestor in `origin`. It applies to all descendants.
- `child` identifies a direct child of this issue. This wait applies only to the parent. A child's own prerequisites do not pass to its siblings or ancestors.

Parking, retry limits and other pickup restrictions apply separately to each issue. A duplicate child stays under its declared parent. Its canonical issue determines completion but acquires no parent or inherited prerequisites. A duplicate parent keeps its own children. Shunt rejects cycles and dependencies that resolve to the same canonical issue.

`parent` gives the direct parent ID or null. `children` lists up to 32 direct child IDs in UUID order. Check `children_truncated` for more children. Run and integration views filter prerequisites by access before returning up to 32 typed blockers. Check `blockers_truncated` for more visible rows. Their `blocked_by` and `blocks` fields continue to describe explicit links.

## Inspect and take a workflow action

For this example, select an issue routed to a member and a workflow action
that a member may take. The quickstart's agent-only policy can leave
`available_actions` empty for your member key. An agent uses its run key on a
claimed issue instead.

```sh
shunt issue actions work/default/1
shunt issue transition work/default/1 "$action" \
    --base-version "$version" --workflow-revision "$revision"
```

Set `action`, `version`, and `revision` from the same `issue actions` response: an exact name in `available_actions`, plus `version` and `workflow_revision`. Use the current observation rather than choosing an older workflow definition. A stale observation or a change to the route can stop the action; inspect again before retrying.

Members can take eligible actions on work routed to them. Integration actions require both a current project grant and a matching route. An agent needs a live claim for that state visit. Backlog activation and terminal reopening use configured actions too, but do not require a route. An archived project or restore hold prevents new actions.

`issue move ISSUE STATE --base-version VERSION` moves an issue to a different backlog, active, or terminal state. Use the destination state's UUID or exact name. Add `--workflow-id UUID` to move into a different workflow in the same instance. The issue stays in its project.

Only members and integrations granted `direct-move` can use this override. A move does not run an action or satisfy its evidence gates. Use `issue transition` to take a configured action, and approve a quarantined issue before moving it. Rejected issues cannot be moved.

A move starts a new state visit and revokes any live claim on that issue without adding a strike. Moving a prerequisite into a terminal state clears it as a blocker; moving it out of a terminal state restores the blocker. A move does not clear parking or other pickup holds.

### Claim work during an agent run

Within an admitted run, pass an item from `issue queue` unchanged as JSON to `issue claim "$candidate"`. Listing an issue does not reserve it. Re-read the queue if the candidate is no longer available. Use `issue list --claimed` to see outstanding claims. A state-changing action releases the claim. If a prerequisite blocks progress, `issue handoff ISSUE --base-version VERSION` releases the claim without changing the workflow state and records why.

## Attach and use evidence

Read the current `version` from `issue show` before attaching.

```sh
shunt artifact attach 1 checklist --file ./checklist.md \
    --content-type text/markdown --base-version "$version"
shunt artifact list 1
shunt artifact show 1 checklist
shunt artifact get 1 checklist --version 1 --out ./saved-checklist.md
```

An admitted run can use `artifact list`, `artifact show`, `artifact current`, and `artifact get` on any issue in its project before claiming it. This includes older versions and folder contents. As with `issue show`, the run selects the project for a bare number. An explicit project or instance must match the run.

Choose one source: `--file PATH`, `--folder DIR`, `--text` (UTF-8 on stdin), `--link URL`, or `--pull-request URL`. Link artifacts use absolute HTTP(S) URLs and pull request artifacts use HTTPS. Shunt stores URLs without fetching them. Agents with a live claim can attach evidence other than folders. Folders are member-managed snapshots of up to 16 regular files; they do not follow symlinks. Use an unused output path for `artifact get`. Omit `--version` to get the current version.

Version numbers start at 1 for each case-sensitive name on each issue. Use the number to download a specific version and the immutable `version_id` for a workflow gate. A gate checks the latest version of the named artifact published during the current state visit. That version must satisfy the configured kind and any required media-type prefix. A newer mismatch does not fall back to an older version.

Read `artifact_gates` from `issue actions`. For a gated transition, pass one `--evidence-version UUID` per satisfied gate, in definition order. Shunt pins the accepted versions to the action. If the issue returns to the same state, publish or reaffirm the evidence during that new visit. To reaffirm, use `artifact reaffirm ISSUE NAME CURRENT_VERSION_UUID --base-version VERSION`. Shunt creates a new version that refers to the same content.

## Manage workflow definitions

Run `shunt --instance work workflow list` to find the UUID, name, and revision of any current workflow. Use a non-null `next_after` with `--after` to read the next page.

Workflow definitions are shared within an instance. Export the definition used by a project with a direct member key authorized to manage it:

```sh
shunt --project work/default project show
shunt --instance work workflow show "$workflow_id" > workflow.json
shunt --instance work workflow edit "$workflow_id" workflow.json
```

Set `workflow_id` to a UUID from `workflow list`. Edit the file before submitting it, preserving its ID, observed revision, and the IDs of retained states. A state ID cannot change category. Edits publish a new revision without moving issues out of their current state. Use `workflow show ID --revision N` to read an earlier revision. To create a separate workflow, use `workflow create FILE` with a new workflow UUID, unique name, its own state and transition IDs, and no `revision` field.

To read a JSON definition from stdin, use `workflow create -` or `workflow edit ID -`.

To change the workflow used for future issues, read `default_workflow_revision` from `project show`, then use `project set-default-workflow WORKFLOW_ID --base-revision REVISION` in the selected project. It does not move existing issues.

## Grant an integration access

An instance owner registers a key for a named integration with `shunt --instance work integration key register ACTOR --key-out PATH`. Use a new private path and give the credential only to the integration.

An instance owner can grant a named integration access to selected project IDs or to all projects in the instance, including those created later. Read the opaque `version` with `shunt --instance work integration grant show ci` before a change. For example, to let a registered `ci` integration create issues in `default`:

```sh
shunt --instance work integration grant set ci default \
    --capability create-issue --base-version "$grant_version"
```

A grant replaces both the project selection and the capability set. Add only capabilities the integration needs. A project grant does not give it unrestricted workflow access. An integration cannot claim work as an agent. See [Integrations](integrations.md) for all capabilities and stream setup, [activity streams](issue-activity.md#follow-an-integration-queue) for how to follow routed work, and [context and journals](context-and-journals.md) for scoped access to those resources.
