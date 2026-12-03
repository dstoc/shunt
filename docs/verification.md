# Verification

## Executable checks

From the repository root, install the pinned Rust toolchain with rustfmt, Clippy, and the `wasm32-unknown-unknown` guest target. Then run the full suite.

```sh
rustup toolchain install
scripts/all-checks.sh
```

To run only the tracer process and checkout tests:

```sh
cargo test --locked --test tracer --test tracer_checkout
```

These tests exercise CLI creation and readback, real executor processes, replay, transaction rollback, server restart, and fresh Git checkouts. For a manual round trip, follow the [local tracer guide](local-tracer.md). The later delivery gates remain pending. The [proposal](proposal.md#implementation-and-acceptance) defines their scope.

### Offline verification

While online, run `rustup toolchain install` from the repository root. Cache both locked dependency graphs in the Cargo home you will use offline.

```sh
cargo fetch --locked
cargo fetch --locked --manifest-path policy/guest/Cargo.toml
```

With that toolchain and cache installed, run the following command on Linux with Bash, Git and a native C build toolchain. The host build script passes its environment to the guest Cargo process, so both builds use offline mode. The tracer tests use loopback connections and local Git repositories.

```sh
CARGO_NET_OFFLINE=true scripts/all-checks.sh
```

## First end-to-end milestone

Use temporary SQLite storage and a local Git repository. Commit a file named `fixture.txt` containing the single line `shunt-fixture`. Record the commit ID. Use this command as the deterministic harness in the checkout:

```sh
test "$(cat fixture.txt)" = shunt-fixture &&
  test ! -e prior-attempt &&
  touch prior-attempt &&
  git rev-parse HEAD &&
  echo shunt-checkout-ok
```

1. Start the built server, then the runner as a separate process. Wait for its advertised model and effort to be available. Create one eligible issue with the CLI and save the returned issue ID. Use synthetic credentials and one fixed model and effort.
2. Pause delivery after the claim commits. Verify the stored run ID, assignment and assignment event before releasing the message. At the stream and executor boundaries, assert that the assignment contains exactly the run ID, run key, requested model and requested effort. Compare values in memory and retain only field names and nonsecret values. Observe a separate executor process fetching this run's launch inputs with its run key. Verify that its environment contains neither the user nor the runner credential.
3. Let the command exit. Start a new CLI process to read the issue's run. Require the expected commit ID, the log marker exactly once, exit status zero, and the assigned model and effort. Keep the process outcome separate from workflow progress. This one-shot fixture requires no transition.
4. Stop the server and start a new process against the same data directory. Use another CLI process to read the same issue. Compare the run ID, terminal result, logs and usage with the pre-restart record. Save both reads and the server process identities.

Repeat with a fresh data directory for each failure below. Use synchronization at the indicated boundary and bounded waits. Keep the real server and runner on the execution path.

| Fault to introduce | Observation required |
| --- | --- |
| Interrupt the stream after claim commit and before acknowledgement. Reconnect within the grace period and reconcile. | The delivered run ID matches the committed claim. Count executor starts in the fixture, independently of Shunt's log. Expect one start, one attempt and one terminal result. |
| Withhold the response after a log chunk commits. Resend the same chunk and sequence, then send the next chunk. Use the same sequence numbers and distinct markers on a second run. | Each run's log contains only its own markers, once and in order. |
| Drop the finish response after commit. Restart the server and resend the identical finish with the same run ID and run key. | The settled key retrieves the original finish receipt. A fresh CLI read shows the original result and usage. Verify one usage contribution and one terminal event in SQLite. |
| After accepting a finish, try two retries separately. Change only the usage count in one. Change only the run key in the other. Use the settled key to fetch launch inputs and to append a new log chunk. | Every request fails. None discloses the receipt or launch inputs. The recorded result, usage, event count and log stay unchanged. |
| Fail the claim transaction before commit. | The runner receives no assignment for that transaction. Storage contains neither a partial claim nor its assignment event. |
| Use one active run's key to fetch another run's launch inputs. | Access fails and discloses no launch inputs. The matching active key can fetch its own snapshot. |
| Exit with status 7 after emitting the marker. Write an optional usage report to the executor-provided `SHUNT_USAGE_FILE` with input count 11, output count 0 and omitted cache counters. Repeat with an invalid optional counter. | The failed process result, marker and supplied usage evidence survive settlement and restart. Zero remains zero and missing counts remain unknown. An invalid optional counter does not block settlement. |
| Start a second attempt on the same fixture revision after the first wrote `prior-attempt`. | The new checkout passes the command again. Record distinct attempt IDs and the actual revision for each. |

**Settlement rollback.** The expected finish path commits settlement, usage, the replay receipt and terminal activity in one guarded transaction. Inject a failure after staging these writes and before commit. Expect no success response. Reopen SQLite before retrying. Verify the claim is live, issue accounting matches its prior value, and no terminal result, usage contribution, receipt or terminal event exists. Remove the fault and retry. Expect one complete settlement.

**Write already in flight.** Pause a new log append after authentication and before its write. Settle the run and release the append. Expect rejection and no new bytes. When issue editing is available, repeat with an issue edit and compare its contents and version with their values immediately after settlement.

For each gate, attach the tested Shunt commit, the exact invocation or test selector, the fixture revision or inputs, and the observed result. Include the failing assertion for an incomplete gate. Redact bearer material from command transcripts, process observations and diagnostics.

## Later delivery gates

### Controlled repository work

Run an actual harness on a small fixture repository change. Save the requested and observed Git revisions, diff, launch prompt snapshot, log, evidence version and reported usage. Change guidance after assignment and check that the executor still reads the snapshot. Move the issue after launch and check that its run's journal contribution remains anchored to the launch state. Attempt a stale edit and a write after key revocation. Compare the issue version and contents before and after each denied write. Use synthetic credentials for these tests. [Pinned Tines journal tests](https://github.com/tbuckley/tines/blob/264c86dcd2577924be4fa5e50ca231be18f036c4/apps/web/src/lib/server/api/journal.test.ts#L91-L108)

### Parallel and delegated work

Use two users, a shared instance, a separate private instance and two prerequisite issues with different model requirements. Compare initial consent for a nonterminal issue created with a direct-user key and one created with an integration key. Have a run create the prerequisites. Verify quarantine before dispatch, then approve both and supply missing personal consent. Record which user's runner and model execute each prerequisite. Try reading the private instance and the other user's private log as the shared member. Both reads must fail.

In a separate run, create a single proposed blocker and confirm the parent's handoff. Subscribe to parent changes. Reject the child before the parent finishes. Repeat with the parent finishing first. In both cases require a parent notification on unblocking, an advanced parent version, no remaining effective blocker and progress on settlement. As a control, let another actor transition the parent during a run that has no confirmed handoff or transition of its own. Require a stall. Save the parent events and run outcomes.

### Programmable routing

The tracer suite installs a source through the loopback API, reads distinct routing holds through the CLI, and executes a frozen assignment after a policy replacement and a restart. A Store test stops after evaluation and changes the policy revision, connection state, workflow entry, or claim before committing. The selector and evaluator tests cover equal and unavailable choices, restricted source, malformed output, and execution budgets. The remaining rehearsal includes multiple users and instances.

Prepare ready, waiting and assigned issues. Pause the assigned executor before launch. Replace the policy and release the executor. Compare the delivered model and effort with the original assignment. Verify that ready issues affected by the change use the new policy and that another instance is unaffected. Compare activity cursors around a heartbeat, reevaluation and committed assignment. Only the assignment emits an instance event.

Test empty or invalid output, an unavailable model, and two equally acceptable pairs. Expect a routing error, a wait that ends when capacity returns, and selection from the supplied set, respectively.

- Give two eligible runners spare capacity. Pause two dispatch passes after both select the same issue, then release them. Expect one live claim, one run and one assignment event. Only the chosen runner receives the assignment.
- Pause a dispatch pass after it selects a runner for a shared issue. Commit the runner owner's opt-out, then resume the pass. Expect no run, assignment event or delivery for that selection.
- Race claims from two instances against one remaining runner slot. Record both decisions and the durable reservation count. Stop the server after the winning claim commits and before delivery. Restart while that claim is live. Verify the second issue still waits.

### Integration and recovery

Have a CI actor snapshot its query, disconnect and change the issue's PR reference. Attempt the transition using the inspected version. Require a conflict. Resume from the saved cursor, read the new PR and submit a fresh decision. Save the cursor, version conflict, transition and query exit. Repeat with an expired cursor. Require an error, then a current snapshot and a gap-free tail from its high-water sequence.

Kill the runner before acknowledgement. Advance a controlled clock to the five-minute deadline. Require launch failure and runner backoff.

In a separate run, keep an acknowledged, quiet worker connected and owned for more than five minutes. Its claim must survive. Terminate the runner after execution starts and leave the fixture worker alive. Sweep just before the offline grace period expires and verify the claim is live. Sweep again at expiry. Require settlement, run-key revocation and no issue strike. With the runner still disconnected, verify the server has received no local stop acknowledgement. Restart the runner and require the server to return the settled ID during reconciliation. Observe the surviving fixture worker stop before accepting the local acknowledgement. Also cancel a live harness with a child process and observe both processes exit. [Pinned runner cancellation test](https://github.com/dstoc/tines-runner-rs/blob/5e94dbc870378c1de3d73659789b1d7130f483f0/tests/assignment_cancellation.rs#L361-L431) · [Pinned runner failed-finish retry test](https://github.com/dstoc/tines-runner-rs/blob/5e94dbc870378c1de3d73659789b1d7130f483f0/tests/assignment_execution.rs#L368-L370)

Race an ordinary finish against the offline sweep for a started run with no workflow progress. Exercise both commit orders. After restart, expect one terminal result and one matching terminal event. If finish wins, the stall adds one strike and the supplied usage counts once. If the sweep wins, the interruption preserves the prior strike count. The late finish receives no receipt and contributes no usage.

### Self-development

Drive one small Shunt change through Shunt. From the issue, recover the run, commit, check results and accepted evidence versions. Replace a logical artifact and verify the acceptance record still resolves its original bytes. Record the accepting actor and transition.

### Project workflow rehearsals

Run two separate fixture workflows and retain the issue histories. In the first, decompose a parent, clear a backlog child's blocker and verify it stays in backlog until activation. Trigger scheduled assessment with two simultaneous ticks for the same occurrence. Require one receipt and one issue waiting for the external actor. Record its decision and the milestone acceptance.

In the second, follow implementation, checks, review, rework and merge in a fixture repository. Record each state entry, routing decision, checkout revision and evidence version. On return to Review, try to advance with the earlier visit's evidence. Require a rejected transition until the current entry has qualifying evidence or an explicit reaffirmation.

### Cutover

Rehearse in isolation with scheduling and dispatch paused. Restore an offline backup with the real binary. Compare registry and instance records, reservations, access, cursors and referenced blob hashes against the manifest and source reads. Repeat with a missing or damaged blob and require validation to fail before activation.

Trial-import the selected projects and their dependency and context closure. Reconcile source IDs, counts, links, workflow state, effective context, evidence hashes and historical usage. Record gaps and confirm imported runs remain historical. For the final rehearsal, freeze the fixture source, reconcile credentials and outstanding claims, then repeat both workflows with only Shunt scheduling the projects. Record who controls the scheduler during rollback and how to reconcile external effects already performed.
