# Private runner activity

Run `shunt runner activity` to read your own runner activity, oldest first. The server derives the owner from the authenticated direct-user key. Neither sharing an instance nor holding its owner key lets you read another runner owner's log. Runner, run, and integration keys cannot read it.

The command makes one request to `GET /v1/runners/activity` and returns up to 100 events. Each event has a per-user `sequence`, Unix-second `timestamp`, `runner_id`, and `kind`:

- `connected` and `disconnected` record when a runner connection opens or closes. A server restart records any connections left open by the old process as disconnected. A current connection replacing another without an offline interval does not count as a disconnect.
- `pickup_paused` and `pickup_resumed` record actual changes to runner pickup, not project pause or a repeated request.
- `capabilities_changed` records a change in what an already connected runner advertises: model and effort pairs, capacity limits, or agent restrictions. Heartbeats, declaration sequence increments, reordered entries, and changing reservations do not add this event.

Timestamps never go backwards within an account’s log, even if the server clock does.

The response also contains `next_cursor` and `more`. Pass the cursor to `shunt runner activity --after CURSOR` (API query parameter `after`) to continue. If `more` is false, save the cursor and reuse it later. An empty page still returns a cursor. Save it after consuming the events; rerunning an older cursor can replay them. Do not compare positions across accounts or with instance activity.

The cursor survives a process restart, but it belongs to one account and database incarnation. Restoring a backup preserves its event history but changes the incarnation. An invalid cursor returns HTTP 422; omit `--after` and read from the beginning. This interface has no streaming mode. Events contain no keys or declaration payloads and are not projected into instance activity.
