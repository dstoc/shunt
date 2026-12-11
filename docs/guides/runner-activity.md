# Runner activity and pickup controls

## Control pickup and stop work

Pause the smallest scope you need. A project pause stops new pickup in one project, while a runner pause stops new pickup by that runner across all its configured projects. Neither stops currently admitted work.

### Pause or archive a project

Use the project’s `revision` from `project show` for a pause or resume:

```sh
shunt --project work/ops project show
shunt --project work/ops project pause --base-revision "$pickup_revision"
```

Existing claims can finish. Authorized actors can still take workflow actions until the project is archived. To stop an active run, cancel it separately. Then wait for its supervising runner to verify that it stopped.

Archive requires paused pickup and no pending reservations, live claims, active runs, or unverified stops for that project. Use the current `archive_revision` from `project show`:

```sh
shunt --project work/ops project archive --base-revision "$archive_revision"
```

Archived projects remain readable and reject new writes. To restore writes, run `project unarchive --base-revision REVISION` with the current archive revision. Pickup stays paused. Read the pickup revision again and use `project resume --base-revision REVISION` to resume. Active work in another project does not prevent archive.

### Pause a runner or cancel a run

```sh
shunt runner show "$runner_id"
shunt runner pause "$runner_id" --base-revision "$runner_revision"
shunt runner resume "$runner_id" --base-revision "$runner_revision"
shunt --instance work agent list
shunt --instance work agent history "$run_id"
shunt --instance work agent cancel "$run_id"
```

Use the runner owner's key for runner controls. Get the runner ID from `runner list`. Use the current revision from `runner show` for each update. Run IDs are scoped to an instance. Inspect the run before cancelling. A run that never started does not need a process stop; an admitted run keeps its slot until the runner confirms the exact process tree stopped. Cancelling does not clear other runners’ work. To release just one claim rather than cancel its run, a member can use `issue revoke ISSUE --claim CLAIM_UUID`.

## Read your runner activity

`shunt runner activity` reads your own runner activity, oldest first. Another user’s runner log stays private even if you own an instance they work in. Runner, run, and integration keys cannot read this log.

Each page reports connections, disconnections, pickup pauses and resumes, and changes to advertised runner capabilities such as model or slot limits. Routine heartbeats do not add events. A server restart records previously open connections as disconnected. A replacement connection with no offline interval does not.

```sh
shunt runner activity
shunt runner activity --after "$cursor"
```

Save `next_cursor` after processing the page, even when it contains no events. If `more` is false, use the same cursor when you check again later. This command does not stream. An older cursor can replay events.

Cursors are private to your account and deployment. They survive a server restart, not a restore. A restore preserves the recorded events; omit `--after` to start from the beginning with a fresh cursor. Runner activity is separate from [issue activity](issue-activity.md).

## Export run usage

When a harness command writes a JSON usage report to `SHUNT_USAGE_FILE`, Shunt persists that payload when the run settles.

To inspect the usage recorded for a single run on an issue:

```sh
shunt issue usage work/ops/42 --run "$run_id"
```

To export settled run usage across a project for a Unix timestamp window (`--since` inclusive, `--until` exclusive):

```sh
shunt --project work/ops usage export --since 1735689600 --until 1738368000
```

Pass the returned `next_cursor` to `--cursor` with the same project and time window to read subsequent pages.

## Read and follow run logs

Use your member key to read harness output from a run on one of your own
runners. The run does not need to have claimed an issue.

```sh
shunt run logs "$run_id"             # Read the saved snapshot and exit
shunt run logs "$run_id" --follow    # Replay saved output, then follow live
shunt --json run logs "$run_id" --follow --after 12
```

Text output preserves stdout and stderr. JSON mode emits newline-delimited
chunk and end records. Use the last chunk's sequence with `--after` to resume
after it. A follow ends when the run settles and the saved output has been
read. Shunt reports when output was truncated, missing, or could not be
verified as complete.

## List settled agent runs

Use `shunt --instance work agent list --settled` to see runs on **your own runners**
in that instance. The default list shows occupied slots and profile cooldowns with a reason and retry time. A run that never
started appears in the settled list as soon as it settles. An admitted run
stays in the default list as `stop_pending` until its runner verifies the stop.

Results contain summary fields, not logs, launch instructions, or usage payloads.
Pages contain up to 32 runs, newest slot release first; `settled_at` is the
settlement timestamp, not the stop verification time. To continue, use
`shunt --instance work agent list --settled --cursor "$next_cursor"`.
Each page scans a bounded slice of activity. A short or empty page can still
have a cursor; only a null cursor means no more results. Restart without the cursor to see newly
released slots. Integration keys use the separate project-scoped `agent list`
and cannot use this option.
