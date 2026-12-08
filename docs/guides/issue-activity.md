# Follow issue activity

Watch changes instead of polling `issue show`. Each CLI line is a JSON object. A watch can remain quiet while nothing changes. Press Ctrl-C to stop it.

## Watch a selected project’s issue

Use the same issue reference and member credential as for [`issue show`](issues-and-workflows.md#find-and-create-issues):

```sh
shunt issue watch work/ops/42 --snapshot
shunt --project work/ops issue watch 42 --after 120
```

The first command prints the current issue and follows new changes. The second replays changes after sequence 120, then follows new changes. Use `--after 0` for all visible history. The watch closes if the credential or project access is withdrawn. For an issue in the default project, you can also use `shunt --instance work issue watch ISSUE_UUID`. For another project, pass the UUID with `--project INSTANCE/PROJECT` or use a qualified issue number. Do not pass a separate instance selector with either form.

Filter by `--state STATE_UUID` to see entries to, updates in, and exits from one state. Add `--kind KIND` to filter updates without hiding state entries or exits. Use `--since` (inclusive) and `--until` (exclusive) with Unix seconds to select historical changes. Time bounds do not filter new changes after the opening history boundary.

### Save and resume a watch

| Frame | Meaning |
| --- | --- |
| `snapshot` | Current issue and the log's `high_water`, read together. |
| `opened` | Opening `high_water` when you did not ask for a snapshot. |
| `replay` | A matching change at or before the opening high water. |
| `tail` | A matching change after the opening high water. |
| `checkpoint` | All matching changes through `through` have been sent. A page may have no matches. |

Save each checkpoint's `through` once you process the preceding changes. Reconnect with `--after` and the same issue and filters. If you disconnect before saving a checkpoint, the watch can replay events. For a single issue, deduplicate by event sequence, not issue version. On a live-only connection you can save the opening high water. If you ask for history, wait for a replay checkpoint rather than skipping to the opening high water.

For time-filtered history, also save the original opening high water. On reconnect, pass it as `--history-through` with the original time bounds to keep the same history boundary. Reuse the original `--after` value (or 0) if the first replay page was interrupted.

Events carry change metadata, not comment bodies, task descriptions, credentials, or private runner logs. A blocker edit can appear at the same sequence on both endpoint issues. Each issue's own event reports its resulting version. For the current state, blockers, or actions, read the issue instead of inferring them from the event stream. The member HTTP endpoint is `GET /instances/{instance}/v1/projects/{project}/issues/{issue}/activity`.

## Watch one issue during a run

```sh
shunt issue watch 42 --snapshot
shunt issue watch 42 --after "$checkpoint"
```

An admitted run can watch an issue it can read, without claiming it. A bare number uses the run’s project. The stream accepts `--snapshot` and `--after` but not the member state, kind, or time filters. The opening `high_water` and checkpoint `through` are opaque tokens valid for that issue and execution. Use the last processed checkpoint for reconnect, or `--after 0` for all visible history. The watch closes when the run loses access. If the command fails while reading, resume from the last saved token. Separate issues and private runner activity do not advance this watch.

## Follow an integration queue

An integration with a current project grant can follow its routed issues with Server-Sent Events at `GET /instances/{instance}/v1/projects/{project}/activity`. Send its credential on each connection. This endpoint takes no query parameters. See [Integrations](integrations.md) for key registration, grants, and capabilities.

Start without a resume ID to receive a snapshot. Apply the whole snapshot before saving its event ID. On reconnect, send the saved opaque ID as `Last-Event-ID`. Apply each subsequent frame before advancing that position. A large snapshot can be refused rather than truncated. Reconnect from a fresh snapshot after a grant replacement or restore. Withdrawal or a restore hold closes the stream; a frame already in transit may still arrive. Queue membership does not authorize a transition by itself; inspect the [current actions and evidence](issues-and-workflows.md#inspect-and-take-a-workflow-action).

## Use the CLI as an integration

```sh
shunt --project work/ops issue watch --queue --snapshot
shunt issue watch work/ops/42 --snapshot
```

Select one granted project per watch. To watch by UUID or bare issue number, select the project with `--project INSTANCE/PROJECT` or `SHUNT_PROJECT`. A single-issue watch opens only while the issue is routed to the integration and closes if it loses that route or project access. Use the queue watch to see issues enter or leave.

The first line is a `snapshot` with `issues` for a queue or `issue` for a single issue. Later lines are `page` objects with an `events` list. Add or update an issue on `entered` or `updated`; remove it on `exited`. After applying a whole line, save its opaque `through` token together with local state. Resume with `--after TOKEN` and the same project and target. Start without `--after` for a fresh snapshot after a grant change, key rotation, or restore. Loss of access closes the watch quietly. If the stream fails while reading, resume from the last processed token.

The integration watch does not accept state, kind, or time filters, or numeric checkpoints. To narrow a feed, apply your own filters after processing each complete page, or follow one currently routed issue instead of the whole queue.
