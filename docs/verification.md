# Verification

## Executable checks at the bootstrap revision

At `be1a4507`, run these commands from the repository root with the toolchain in `rust-toolchain.toml`.

```sh
scripts/all-checks.sh
cargo run --locked
```

The script checks formatting, runs Clippy with warnings as errors, and runs the tests. At this revision there are zero tests. The binary prints `Shunt is not implemented yet.` and exits successfully. The scenarios below are pending. Run each against the revision that implements its entry points. The [proposal](proposal.md#implementation-and-acceptance) defines the expected behavior.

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
| Interrupt the stream after claim commit and before acknowledgement. Reconnect within the grace period and reconcile. | The delivered run ID matches the committed claim. Count one executor launch, one attempt and one terminal result. |
| Withhold the response after a log chunk commits. Resend the same chunk and sequence. Do the same for finish. | The marker appears once in sequence. The repeated finish returns the recorded result. The usage report contributes once. A new mutation with the settled key fails. |
| Fail the claim transaction before commit. | The runner receives no assignment for that transaction. Storage contains neither a partial claim nor its assignment event. |
| Use one active run's key to fetch another run's launch inputs. | Access fails and discloses no launch inputs. The matching active key can fetch its own snapshot. |
| Exit with status 7 after emitting the marker. Supply a separate per-attempt usage fixture with input count 11, output count 0 and omitted cache counters. Repeat with an invalid optional counter. | The failed process result, marker and supplied usage evidence survive settlement and restart. Zero remains zero and missing counts remain unknown. An invalid optional counter does not block settlement. |
| Start a second attempt on the same fixture revision after the first wrote `prior-attempt`. | The new checkout passes the command again. Record distinct attempt IDs and the actual revision for each. |

For each gate, attach the tested Shunt commit, the exact invocation or test selector, the fixture revision or inputs, and the observed result. Include the failing assertion for an incomplete gate. Redact bearer material from command transcripts, process observations and diagnostics.

## Later delivery gates

### Controlled repository work

Run an actual harness on a small fixture repository change. Save the requested and observed Git revisions, diff, launch prompt snapshot, log, evidence version and reported usage. Change guidance after assignment and check that the executor still reads the snapshot. Move the issue after launch and check that its run's journal contribution remains anchored to the launch state. Attempt a stale edit and a write after key revocation. Compare the issue version and contents before and after each denied write. Use synthetic credentials for these tests. [Pinned Tines journal tests](https://github.com/tbuckley/tines/blob/264c86dcd2577924be4fa5e50ca231be18f036c4/apps/web/src/lib/server/api/journal.test.ts#L91-L108)

### Parallel and delegated work

Use two users, a shared instance, a separate private instance and two prerequisite issues with different model requirements. Compare initial consent for a nonterminal issue created with a direct-user key and one created with an integration key. Have a run create the prerequisites. Verify quarantine before dispatch, then approve both and supply missing personal consent. Record which user's runner and model execute each prerequisite. Try reading the private instance and the other user's private log as the shared member. Both reads must fail.

In a separate run, create a single proposed blocker and confirm the parent's handoff. Subscribe to parent changes. Reject the child between confirmation and finish. Require a parent notification, an advanced parent version, no remaining effective blocker and progress on settlement. Repeat without confirmation or a run-authored transition and require a stall. Save the parent events and both run outcomes.

### Programmable routing

Prepare ready, waiting and assigned issues. Pause the assigned executor before launch. Replace the policy and release the executor. Compare the delivered model and effort with the original assignment. Verify that ready issues affected by the change use the new policy and that another instance is unaffected. Compare activity cursors around a heartbeat, reevaluation and committed assignment. Only the assignment emits an instance event.

Test empty or invalid output, an unavailable model, and two equally acceptable pairs. Expect a routing error, a wait that ends when capacity returns, and selection from the supplied set, respectively. Race claims from two instances against a single remaining runner slot. Record both decisions and the durable reservation count. Restart the server while that slot is occupied and verify it cannot allocate the slot again.

### Integration and recovery

Have a CI actor snapshot its query, disconnect and change the issue's PR reference. Attempt the transition using the inspected version. Require a conflict. Resume from the saved cursor, read the new PR and submit a fresh decision. Save the cursor, version conflict, transition and query exit. Repeat with an expired cursor. Require an error, then a current snapshot and a gap-free tail from its high-water sequence.

Kill the runner before acknowledgement and, separately, after execution starts. Advance a controlled clock to either side of the five-minute deadline. Require backoff after an unacknowledged launch expires. For a started attempt lost beyond grace, require settlement, key revocation and no issue strike. Restart the runner, reconcile the run IDs and verify that any surviving fixture child stops. Record local stop acknowledgement separately from server settlement. Also cancel a live harness with a child process and observe both processes exit. [Pinned runner cancellation test](https://github.com/dstoc/tines-runner-rs/blob/5e94dbc870378c1de3d73659789b1d7130f483f0/tests/assignment_cancellation.rs#L361-L431) · [Pinned runner failed-finish retry test](https://github.com/dstoc/tines-runner-rs/blob/5e94dbc870378c1de3d73659789b1d7130f483f0/tests/assignment_execution.rs#L368-L370)

### Self-development

Drive one small Shunt change through Shunt. From the issue, recover the run, commit, check results and accepted evidence versions. Replace a logical artifact and verify the acceptance record still resolves its original bytes. Record the accepting actor and transition.

### Project workflow rehearsals

Run two separate fixture workflows and retain the issue histories. In the first, decompose a parent, clear a backlog child's blocker and verify it stays in backlog until activation. Trigger scheduled assessment with two simultaneous ticks for the same occurrence. Require one receipt and one issue waiting for the external actor. Record its decision and the milestone acceptance.

In the second, follow implementation, checks, review, rework and merge in a fixture repository. Record each state entry, routing decision, checkout revision and evidence version. On return to Review, try to advance with the earlier visit's evidence. Require a rejected transition until the current entry has qualifying evidence or an explicit reaffirmation.

### Cutover

Rehearse in isolation with scheduling and dispatch paused. Restore an offline backup with the real binary. Compare registry and instance records, reservations, access, cursors and referenced blob hashes against the manifest and source reads. Repeat with a missing or damaged blob and require validation to fail before activation.

Trial-import the selected projects and their dependency and context closure. Reconcile source IDs, counts, links, workflow state, effective context, evidence hashes and historical usage. Record gaps and confirm imported runs remain historical. For the final rehearsal, freeze the fixture source, reconcile credentials and outstanding claims, then repeat both workflows with only Shunt scheduling the projects. Record who controls the scheduler during rollback and how to reconcile external effects already performed.
