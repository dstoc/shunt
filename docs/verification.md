# Verification

## Executable checks

From the repository root, install the pinned Rust toolchain with rustfmt and Clippy. Then run the full suite.

```sh
rustup toolchain install
scripts/all-checks.sh
```

To run only the tracer process and checkout tests:

```sh
cargo test --locked --test tracer --test tracer_checkout
```

These tests exercise CLI creation and readback, real executor processes, replay, transaction rollback, server restart, and fresh Git checkouts. For a manual round trip, follow the [local tracer guide](local-tracer.md). The later delivery gates remain pending. The [proposal](proposal.md#implementation-and-acceptance) defines their scope.

The [first-release runbook](first-release-acceptance.md) covers the installed command check, historical schema 20 evidence, and the remaining first-release gates.

### Offline verification

While online, run `rustup toolchain install` from the repository root. Cache the locked workspace dependencies in the Cargo home you will use offline.

```sh
cargo fetch --locked
```

With that toolchain and cache installed, run the following command on Linux with Bash, Git and a native C build toolchain. The tracer tests use loopback connections and local Git repositories.

```sh
CARGO_NET_OFFLINE=true scripts/all-checks.sh
```

## First end-to-end milestone

For a manual run, use the [local tracer](local-tracer.md#run-one-issue), a fresh schema 62 database, synthetic credentials, and a disposable Git repository. Record the checkout commit and check the marker, claim, and process result with `agent history`. Restart the server on the same database and read the same run again. Use the matching binary to verify and restore a backup. This schema has no migration from earlier databases.

The [installed command check](first-release-acceptance.md#run-the-installed-command-check) adds a canonical startup graph, a claimed agent action, external acceptance at an observed route and workflow revision, exact evidence, and held restore. The regular tracer suite tests these failure boundaries against local processes and SQLite:

| Boundary | Test and expected record |
| --- | --- |
| Availability reconnect and lost replies | `real_cli_runner_executor_survive_lost_delivery_and_acknowledgements` interrupts delivery and drops responses for registration, start, claim, log, and finish. Registration replay returns the same four fields and no issue ID. The agent chooses an issue after admission. Expect one checkout invocation, claim, log marker, and terminal result. The failure exit, raw supplied usage, and unknown counters survive restart. |
| Exact callbacks after restart | `execution_identity::restart_after_discarded_completion_and_finish_replies` checks completion and finish receipts with the admitted execution. Replay preserves the original results without another transition or settlement. A changed report or different execution cannot retrieve the original receipt. |
| Claim rollback | `failed_claim_commits_no_claim_or_activity` aborts the claim write on an admitted agent. Neither the claim nor its activity survives. |
| Stop and held restore | `agent_daemon_cancel::canceled_live_agent_is_reaped_by_the_daemon_before_capacity_returns` checks real process reaping before capacity returns. `restore::connected_runner_waits_through_two_restored_boots_until_fenced_owner_activation` checks that a connected runner stays held across two restored boots before fenced owner activation. |

For additional fault checks, use a fresh database for each run and bounded waits at the transaction boundary. For settlement rollback, abort after staging the result, raw usage, receipt and terminal activity. Reopen SQLite, check the prior claim and issue accounting, and retry for one complete settlement. For a write already in flight, pause a log append after authentication, settle the run, then release the append and check that no bytes were added.

Record the tested commit, invocation or selector, fixture inputs, and observed result for each gate. Include the failing assertion for an incomplete gate. Redact bearer values from transcripts and diagnostics.

## Later delivery gates

### Controlled repository work

Run an actual harness on a small fixture repository change. Save the requested and observed Git revisions, diff, launch prompt snapshot, log, evidence version and reported usage. Change guidance after launch and check that the executor still reads the snapshot. Move the issue after launch and check that its run's journal contribution remains anchored to the launch state. Attempt a stale edit and a write after key revocation. Compare the issue version and contents before and after each denied write. Use synthetic credentials for these tests. [Pinned Tines journal tests](https://github.com/tbuckley/tines/blob/264c86dcd2577924be4fa5e50ca231be18f036c4/apps/web/src/lib/server/api/journal.test.ts#L91-L108)

### Parallel and delegated work

Use two users, a shared instance, a separate private instance and two prerequisite issues with different model requirements. Compare initial consent for a nonterminal issue created with a direct-user key and one created with an integration key. Have a run create the prerequisites. Verify quarantine before dispatch, then approve both and supply missing personal consent. Record which user's runner and model execute each prerequisite. Try reading the private instance and the other user's private log as the shared member. Both reads must fail.

In a separate run, create a single proposed blocker and confirm the parent's handoff. Subscribe to parent changes. Reject the child before the parent finishes. Repeat with the parent finishing first. In both cases require a parent notification on unblocking, an advanced parent version, no remaining effective blocker and progress on settlement. As a control, let another actor transition the parent during a run that has no confirmed handoff or transition of its own. Require a stall. Save the parent events and run outcomes.

### Programmable routing

Install a destination program and verify ready issues enter the agent or external actor queue indicated by the program. Before installation and on invalid output, inspect the hold and verify there is no pickup fallback. Change a routing input and check the affected queue exits and entries. Attempt to claim or take a routed action with the stale observation while the issue version is otherwise unchanged. Verify that the accepted launch retains its registered model and effort and that an existing live claim stays fenced to its admitted agent.

Exercise equally acceptable model and effort choices and an unavailable pair. Use two eligible agents to race a claim for one issue and require one live claim. Exercise [manual issue parking](local-tracer.md#park-and-resume-an-issue) before reservation, during admission, and with multiple live claims on one run. Verify manual parking revokes only the target claim without a strike, resume requires a fresh claim, that neither queue dispatches a parked issue, and that both backup verification and restored pickup honor the recorded choice. Broader deployments also need instance-isolation checks, including two instances contending for one runner slot. Record the committed claim and the durable reservation count before and after restart.

### Integration and recovery

Have a CI actor snapshot its query, disconnect and change the issue's PR reference. Attempt the transition using the inspected issue version, workflow revision, and route decision. Require a conflict. Resume from the saved cursor, read the new PR and submit a fresh decision. Save the cursor, version conflict, transition and query exit. Repeat with an expired cursor. Require an error, then a current snapshot and a gap-free tail from its high-water sequence.

Kill the runner after registration and before start admission. Advance a controlled clock to the five-minute deadline. Require launch failure and runner backoff.

In a separate run, keep an admitted, quiet agent connected and owned for more than five minutes. Its claim must survive. Terminate the runner after execution starts and leave the fixture worker alive. Sweep just before the offline grace period expires and verify the claim is live. Sweep again at expiry. Require settlement, run-key revocation and no issue strike. With the runner still disconnected, verify the server has received no local stop acknowledgement. Restart the runner and require the server to return the settled ID during reconciliation. Observe the surviving fixture worker stop before accepting the local acknowledgement. Also cancel an owned agent whose harness has a child process and observe both processes exit. [Pinned runner cancellation test](https://github.com/dstoc/tines-runner-rs/blob/5e94dbc870378c1de3d73659789b1d7130f483f0/tests/assignment_cancellation.rs#L361-L431) · [Pinned runner failed-finish retry test](https://github.com/dstoc/tines-runner-rs/blob/5e94dbc870378c1de3d73659789b1d7130f483f0/tests/assignment_execution.rs#L368-L370)

Race an ordinary finish against the offline sweep for a started run with no workflow progress. Exercise both commit orders. After restart, expect one terminal result and one matching terminal event. If finish wins, the stall adds one strike and the supplied usage counts once. If the sweep wins, the interruption preserves the prior strike count. The late finish receives no receipt and contributes no usage.

### Self-development

Drive one small Shunt change through Shunt. From the issue, recover the run, commit, check results and accepted evidence versions. Replace a logical artifact and verify the acceptance record still resolves its original bytes. Record the accepting actor and transition.

### Multi-project workflow rehearsals

Run the following tracer tests with a fresh fixture per test. Use `cargo test --locked --test tracer MODULE::TEST -- --exact` for each named case. These checks use local processes and synthetic credentials; they do not exercise a live provider or CI integration.

| Observable behavior | Tracer tests |
| --- | --- |
| Two projects use one workflow; the current definition edit applies in both. Project-local numbering, reads, agent settings, and repository context remain separate. | `two_project_pickup::shared_workflow_edit_changes_claim_actions_in_both_projects` |
| A project default or a sibling issue's current state prevents removal. After references are cleared, the historical definition or state remains readable. | `workflow_edit::owner_retires_unused_definition_and_reads_it_under_held_restore`, `workflow_edit::state_removal_checks_current_issues_in_a_sibling_project`, `workflow_edit::state_removal_keeps_rejected_proposal_and_context_history_through_held_restore` |
| Owner-authorized cross-project relations use the intended issue on both sides and survive a dependent project archive. | `reentry::owner_links_projects_and_archived_dependents_follow_live_prerequisites` |
| Pause stops pickup, not the active agent. Archive refuses until its matching stop, including after settlement or a mismatched acknowledgement. Unarchive restores writes but not pickup. | `project_pause::project_archive_requires_verified_stop_and_unarchive_keeps_pickup_paused` |
| Decompose a parent, explicitly activate the backlog work, and let the configured external actor assess and accept it. | `activation::local_command_decomposes_then_owner_activates_and_actor_accepts` |
| Build, Check, and Review get distinct state-agent claims on each pass. Rework requires fresh claims; old review evidence cannot satisfy Merge, and the accepted evidence version is pinned. | `reentry::state_agents_check_review_and_merge_after_rework` |

### Cutover

Rehearse in isolation with scheduling and dispatch paused. Restore an offline backup with the real binary. Compare registry and instance records, reservations, access, cursors and referenced blob hashes against the manifest and source reads. Repeat with a missing or damaged blob and require validation to fail before activation.

For future bulk transfer tooling, trial-import the selected projects and their dependency and context closure. Reconcile source IDs, counts, links, workflow state, effective context, evidence hashes and historical usage. Record gaps and confirm imported runs remain historical. For the final rehearsal, freeze the fixture source, reconcile credentials and outstanding claims, then repeat both workflows with only Shunt scheduling the projects. Record who controls the scheduler during rollback and how to reconcile external effects already performed.
