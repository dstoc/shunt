# Verification

## Executable checks

From the repository root, install the pinned Rust toolchain with rustfmt and Clippy. Then run the full suite.

```sh
rustup toolchain install
RUST_TEST_THREADS=1 scripts/all-checks.sh
```

To run only the tracer process and checkout tests:

```sh
cargo test --locked --test tracer --test tracer_checkout
```

These tests exercise CLI creation and readback, real executor processes, replay, transaction rollback, server restart, and fresh Git checkouts. They run on loopback with synthetic credentials and local repositories.

The [first-release runbook](first-release-acceptance.md) separates component evidence, the source-installed release candidate, and the published archive. The checks workflow compiles but does not run the ignored installed-command or self-development rehearsals. An earlier pass, or a green checks run, is not a pass for either opt-in on a new candidate.

The HTTP types shared by the CLI, server and MCP adapter live in
`crates/api`. To check the wire shapes, run `cargo test --locked -p shunt-api`.
To exercise the three issue tools through a disposable server and `shunt mcp`, run
`cargo test --locked --test tracer private_mcp::`. No tunnel, account or live key is needed.

### Offline verification

While online, run `rustup toolchain install` from the repository root. Cache the locked workspace dependencies in the Cargo home you will use offline.

```sh
cargo fetch --locked
```

With that toolchain and cache installed, run the following command on Linux with Bash, Git and a native C build toolchain. The tracer tests use loopback connections and local Git repositories.

```sh
CARGO_NET_OFFLINE=true RUST_TEST_THREADS=1 scripts/all-checks.sh
```

## First end-to-end milestone

For a manual run, use the [local tracer](../local-tracer.md#run-one-issue), a fresh database initialized by the candidate, synthetic credentials, and a disposable Git repository. Record the checkout commit and check the marker, claim, and process result with `agent history`. Restart the server on the same database and read the same run again. Use the matching binary to verify and restore a backup. Shunt does not migrate pre-1.0 databases. Record the schema from the backup verification output.

The [installed command check](first-release-acceptance.md#run-the-installed-command-check) adds a canonical startup graph, a claimed agent action, external acceptance at an observed route and workflow revision, exact evidence, and held restore. The regular tracer suite tests these failure boundaries against local processes and SQLite:

| Boundary | Test and expected record |
| --- | --- |
| Availability reconnect and lost replies | `real_cli_runner_executor_survive_lost_delivery_and_acknowledgements` interrupts delivery and drops responses for registration, start, claim, log, and finish. Registration replay returns the same four fields and no issue ID. The agent chooses an issue after admission. Expect one checkout invocation, claim, log marker, and terminal result. The failure exit, raw supplied usage, and unknown counters survive restart. |
| Exact callbacks after restart | `execution_identity::restart_after_discarded_completion_and_finish_replies` checks completion and finish receipts with the admitted execution. Replay preserves the original results without another transition or settlement. A changed report or different execution cannot retrieve the original receipt. |
| Claim rollback | `failed_claim_commits_no_claim_or_activity` aborts the claim write on an admitted agent. Neither the claim nor its activity survives. |
| Stop and held restore | `agent_daemon_cancel::canceled_live_agent_is_reaped_by_the_daemon_before_capacity_returns` checks real process reaping before capacity returns. `restore::connected_runner_waits_through_two_restored_boots_until_fenced_owner_activation` checks that a connected runner stays held across two restored boots before fenced owner activation. |

For additional fault checks, use a fresh database for each run and bounded waits at the transaction boundary. For settlement rollback, abort after staging the result, raw usage, receipt and terminal activity. Reopen SQLite, check the prior claim and issue accounting, and retry for one complete settlement. For a write already in flight, pause a log append after authentication, settle the run, then release the append and check that no bytes were added.

Record the tested commit, invocation or selector, fixture inputs, and observed result for each gate. Include the failing assertion for an incomplete gate. Redact bearer values from transcripts and diagnostics.

## First-release component evidence

The [proposal](../proposal.md#first-release-acceptance) defines the gates. The following tests cover their main boundaries; they do not form one combined run on the candidate. Run a named tracer with `cargo test --locked --test tracer TEST_NAME -- --exact`. Use the [runbook](first-release-acceptance.md) for the ignored tests and the installed executable.

| Gate | Executable evidence |
| --- | --- |
| Workflow and execution | `quarantine::claim_handoff::admitted_agent_advances_one_live_claim_and_hands_off_the_other` exercises sibling claims. `comments::admitted_agent_reads_and_comments_with_exact_authority` and `quarantine::quarantine_guards_creation_and_accepts_both_link_directions_without_a_claim` cover agent read, comment, and creation authority. |
| Destination routing | `policy::replace_policy_routes_each_ready_issue_and_preserves_the_claim_through_restart` checks rerouting and an existing claim. `activity::actor_queue_replays_route_withdrawal_at_the_same_issue_version` checks withdrawal; `issue_parking::manual_park_withdraws_external_work_until_resume_routes_it_again` checks a parked issue does not reach the actor. |
| Scoped actor and evidence | [Integration and recovery acceptance](integration-recovery-acceptance.md) covers disconnect and evidence replacement. `activation::mixed_artifact_gates_require_the_exact_set_for_all_callers_and_survive_restore` checks the required evidence set. |
| Owner direct move | `reentry::owner_direct_move_revokes_one_claim_and_preserves_audited_entries` checks revocation, audited history, and denial of the old claim after returning the issue to its original state. |
| Revocation and recovery | [Integration and recovery acceptance](integration-recovery-acceptance.md) covers lost replies, process replacement, and expiry in distinct fixtures. `agent_cutover::harness_exit_settles_three_live_claims_once` checks settlement with three live claims. |
| Execution controls | `project_pause::project_pause_fences_fresh_operations_and_preserves_exact_replay` checks pause; `agent_daemon_cancel::canceled_live_agent_is_reaped_by_the_daemon_before_capacity_returns` checks cancellation, verified stop, and capacity. |
| Held restore | `restore::connected_runner_waits_through_two_restored_boots_until_fenced_owner_activation` checks that the hold survives restarts; the installed fixture separately checks exact stop and fresh completion after activation. |

## Later delivery gates

These are component and rehearsal results, not an acceptance run across a shared deployment.

| Gate | Evidence and limits |
| --- | --- |
| Scoped external direct moves | `reentry::scoped_external_move_preserves_source_claim_and_authorization_through_restore` covers a scoped move, authorization, and event attribution through restore. |
| Identity and execution access | `runner_pickup::runner_pause_holds_fresh_work_but_preserves_exact_retries_and_completion` covers an owned runner's pause. `member_access::membership_keeps_personal_pickup_private_and_preserves_held_stops` covers membership and consent. `runner_registry::rotation_retires_runner_authority_without_losing_stop_proof_on_restore` covers retired credentials and exact stop. |
| Controlled repository work | [Self-development acceptance](self-development-acceptance.md) exercises a real local-command harness, pinned checkout and guidance, evidence, and stale-write rejection. It does not test live inference. |
| Parallel and delegated work | [Parallel and delegated work acceptance](parallel-delegated-acceptance.md) covers shared issues, distinct users and agent pairs, execution consent, private activity, and isolation across instances in one deployment. |
| Model and effort routing | [Model and effort routing acceptance](model-and-effort-routing-acceptance.md) covers concurrent claims, pair withdrawal, and admission and capacity limits. |
| Integration and recovery | [Integration and recovery acceptance](integration-recovery-acceptance.md) covers the CI actor protocol with a fixture PR reference, runner restart with registration or claim replies still in flight, and expiry. It does not call a PR provider. |
| Self-development | The [opt-in rehearsal](self-development-acceptance.md) proves independent verification and durable acceptance of a local Shunt documentation change. It does not publish or deploy the new binary. |
| Multi-project workflows | See the [multi-project workflow rehearsals](#multi-project-workflow-rehearsals) below. |
| Multi-project and instance restore | `two_project_pickup::one_local_slot_runs_two_explicit_projects_and_restores_exact_stop_hold` covers two projects sharing one database. `deployment::deployment_runner_has_one_slot_across_instances_through_held_restore` backs up and restores the shared registry and two instance databases. The restored instances keep separate issue histories and holds. A verified stop frees runner capacity without activating the still-held instance. Each workflow completes an issue after its own activation. |

### Multi-project workflow rehearsals

Run the following tracer tests with a fresh fixture per test. Use `cargo test --locked --test tracer MODULE::TEST -- --exact` for each named case. These checks use local processes and synthetic credentials; they do not exercise a live provider or CI integration.

| Observable behavior | Tracer tests |
| --- | --- |
| Two projects use one workflow; the current definition edit applies in both. Project-local numbering, reads, and repository context remain separate. | `two_project_pickup::shared_workflow_edit_changes_claim_actions_in_both_projects` |
| A project default or a sibling issue's current state prevents removal. After references are cleared, the historical definition or state remains readable. | `workflow_edit::owner_retires_unused_definition_and_reads_it_under_held_restore`, `workflow_edit::state_removal_checks_current_issues_in_a_sibling_project`, `workflow_edit::state_removal_keeps_rejected_proposal_and_context_history_through_held_restore` |
| Owner-authorized cross-project relations use the intended issue on both sides and survive a dependent project archive. | `reentry::owner_links_projects_and_archived_dependents_follow_live_prerequisites` |
| Pause stops pickup, not the active agent. Archive refuses until its matching stop, including after settlement or a mismatched acknowledgement. Unarchive restores writes but not pickup. | `project_pause::project_archive_requires_verified_stop_and_unarchive_keeps_pickup_paused` |
| Decompose a parent, explicitly activate the backlog work, and let the configured external actor assess and accept it. | `activation::local_command_decomposes_then_owner_activates_and_actor_accepts` |
| Build, Check, and Review get distinct state-agent claims on each pass. Rework requires fresh claims; old review evidence cannot satisfy Merge, and the accepted evidence version is pinned. | `reentry::state_agents_check_review_and_merge_after_rework` |

### Multi-instance restore and cutover

The multi-instance gate needs one shared deployment, not two independent servers. Exercise global runner capacity, isolation of instance activity and authority, and restart and restore with durable reservations. Restore the registry and instance data in isolation with dispatch held. Compare access, cursors, reservations, and referenced blob hashes. Reject an invalid bundle before activation. Reconcile outstanding stops, fence the source, and resume both restored workflows independently.

[Bulk transfer and cutover tooling](../proposal.md#bulk-transfer-and-cutover-tooling) is deferred. It is not part of the current release rehearsal.
