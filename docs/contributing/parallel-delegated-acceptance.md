# Parallel and delegated work acceptance

These tests cover part of the [parallel and delegated work gate](../proposal.md#later-delivery-gates). The table distinguishes verified behavior from remaining work. The tests use the real Shunt server and CLI with disposable databases and synthetic credentials. Fixture model names verify pair selection, admission, and claim behavior, not live inference.

| Acceptance | Executable evidence |
| --- | --- |
| Two users work on approved prerequisites using different model and effort pairs. | `parallel_delegated_gate::two_users_claim_approved_prerequisites_with_distinct_pairs_and_private_logs` admits two runners on separate accounts. Each agent proposes a prerequisite. The prerequisite stays out of an otherwise eligible run’s queue after approval and before opt-in. Both agents hold a prerequisite claim concurrently. After both runs settle, the completed prerequisite has no strike. The stalled prerequisite has one. Both issue versions and claim histories match their own outcomes. |
| A member edits either project's issues and context, and edits a workflow used by both. | `parallel_delegated_gate::member_edits_both_projects_and_shared_graph_but_cannot_change_instance_controls` verifies both issue and context revisions and checks that both projects use the updated workflow. |
| Membership, routing, and held restore are owner-only. | The same member-edit test denies membership changes, policy changes, and activation of a held restore under a member key. It verifies that the owner can activate the unchanged hold. `member_access::membership_keeps_personal_pickup_private_and_preserves_held_stops` also checks owner-only reads. |
| Runner consent defaults to the right user and withdrawal ends that user's claim. | `member_access::membership_keeps_personal_pickup_private_and_preserves_held_stops` covers pre-sharing owner work, member-created work, and withdrawal without affecting the other user's claim. The two-user fixture verifies that approving a proposal does not itself grant consent. [Scoped integration creation](https://github.com/dstoc/shunt/pull/268) is covered by `integration_issue_create::explicit_create_grant_preserves_project_scope_consent_and_historical_identity`: the owner is opted in before sharing; after sharing, each runner owner starts opted out and can opt in only their own runners. The integration cannot change that consent. `integration_issue_create::integration_creation_requires_ordinary_issue_provenance_in_backup` checks rejection of changed creation provenance in a backup. |
| Quarantine, rejection, and confirmed handoff. | `quarantine::free_agent_skips_quarantined_child_until_owner_approves_initial_state` verifies admission after approval. `quarantine::claim_handoff::sibling_claims_record_distinct_handoffs_and_clear_independently` verifies a blocked parent handoff, then rejection of each quarantined prerequisite and independent unblocking. The handoff remains progress. `quarantine::claim_handoff::rejection_replays_one_parent_unblock_after_handoff` watches as the owner and as a direct member before the rejection. Both see one parent update at the rejection’s sequence. The parent version advances once without changing its state entry or handoff, and the unrelated sibling stays blocked. Replay from before the rejection delivers the same update once; resuming from its checkpoint does not repeat it. **Unverified here:** a stall during an unrelated external transition. |
| Instances and per-run logs remain isolated. | The two-user fixture confirms both users can read the shared issues but not each other's populated run logs. `deployment::explicit_instance_selection_distinguishes_two_owners_and_named_integrations` verifies that owners and integrations see only their authorized instances in one deployment. `deployment::deployment_runner_has_one_slot_across_instances_through_held_restore` verifies that the shared registry and separate issue and run histories survive restore. Each workflow resumes only after its own hold is released. |
| Private user activity logs remain isolated. | `runner_activity::private_runner_activity_follows_each_owner_through_restart_and_restore` checks that each user has a separate sequence and cursor for connection, pickup, and capability events. It rejects another account’s cursor, resumes after restart, and invalidates old cursors after restore. This [private runner activity](../guides/runner-activity.md) is separate from per-run logs. |

Run the two fixture tests and the complementary regressions:

```sh
cargo test --locked --test tracer parallel_delegated_gate::
cargo test --locked --test tracer membership_keeps_personal_pickup_private_and_preserves_held_stops
cargo test --locked --test tracer free_agent_skips_quarantined_child_until_owner_approves_initial_state
cargo test --locked --test tracer sibling_claims_record_distinct_handoffs_and_clear_independently
cargo test --locked --test tracer quarantine::claim_handoff::rejection_replays_one_parent_unblock_after_handoff -- --exact
cargo test --locked --test tracer integration_issue_create::
cargo test --locked --test tracer deployment::
cargo test --locked --test tracer runner_activity::private_runner_activity_follows_each_owner_through_restart_and_restore -- --exact
cargo test --locked --bin shunt handoff_remains_progress_through_unstarted_timeout_and_later_claim_stall
```

`supervision::two_local_profiles_share_capacity_but_not_stop_confirmation` separately runs two local fixture processes with different model and effort assignments. Actual harness execution for repository work is a separate proposal gate.
