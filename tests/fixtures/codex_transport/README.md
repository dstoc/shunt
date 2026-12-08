# Rust Codex transport rehearsal

Run `cargo test --locked --test codex_transport` with the pinned Rust toolchain,
Git and Python 3. The target starts Shunt's real server, runner and executor
against a temporary database and repository. The executor checks out the
frozen revision and launches the Rust test executable as its trusted command.
The executable calls the [Rust transport](stdio.rs). Its
only peer is the fixed Python stdio fixture in this directory.

The transport owns one peer process and one turn. It exchanges newline-delimited
JSON, admits one outstanding numeric request ID, and requires its reply to
match. The client negotiates `fixture-model/medium` on the first model page.
An inconclusive paginated catalog produces an error. The actual Shunt
assignment stays `local-command/fixed`. The command builds its prompt from
`context.instructions` and a fixed rehearsal task. It passes the prompt and the
checkout working directory to the peer. The test reads a committed sentinel
to distinguish the checkout from the source working tree.

The matching thread and turn identify the usage updates and terminal result.
Notifications received while awaiting the start or interrupt reply can still
belong to that turn. A one-shot local signal exercises `turn/interrupt`; the
peer sends the interrupted terminal notification before acknowledging it.
Failed turns can supply a bounded diagnostic and usage. The latest thread
total is preserved separately from last-call counters. Optional unknown
counters and applied reasoning effort remain unknown.

| Peer behavior | Evidence in Shunt |
| --- | --- |
| Completes or fails a turn | Exit 0 or 1 respectively, with the matching usage |
| Confirms interruption | Exit 130 and absent usage |
| Lists the model without the requested effort | Exit 2 without opening a thread |
| Interleaves another thread's or turn's events | Only the matching terminal and counters settle |
| Supplies only stale terminal events, then disconnects | Transport failure |
| Drops the stream, sends a wrong reply ID or returns an RPC error | Transport failure |
| Sends an unsolicited request after the matching terminal | Transport failure without publishing pending usage |
| Sends a partial or oversized record, floods notifications or stalls shutdown | Transport failure |

Transport failures exit 70. The CLI checks that settlement releases the stop
hold for every case. The issue stays in its initial state, so all attempts have
the workflow outcome `stalled`.

The rehearsal limits each record to 32 KiB including its newline and each
session to 128 incoming records. One six-second deadline covers writes, reads,
interrupt acknowledgement, EOF and peer exit. On failure the client closes the
pipes, kills the direct child and waits up to two seconds to reap it. The
executor and runner retain their existing process supervision. The command
publishes usage to the executor-provided `SHUNT_USAGE_FILE` only after a clean
exchange. These limits apply to this short synthetic workload.

The Rust transport is compiled by the dedicated test target. Live integration
still requires the supported Codex workspace sandbox and operator approval
boundary, verified model discovery and routing, live turn deadlines and
cancellation, and run-bound reporting. A supported deterministic model hook
could exercise actual app-server ordering, approval and a confined edit while
the provider remains offline. See the [Codex app-server protocol](https://developers.openai.com/codex/app-server).

No real Codex executable or model provider runs in this rehearsal. The fixture
peer spawns no children. Timeout cleanup proves termination of that direct
peer; a live app-server and its descendants require separate stop verification
under the supported sandbox and approval configuration.

A separate Linux regression raises an assertion after the peer enters a live
turn. The single-threaded harness becomes a child subreaper before starting
Shunt. It starts the runner and server in private process groups, kills those
groups on scope exit, and reaps adopted descendants. Cleanup has a
five-second budget for adopted children. The regression requires the kernel
to report that the harness has no remaining children.
