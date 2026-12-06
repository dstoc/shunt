# State agent configuration acceptance

The [proposal](proposal.md#later-delivery-gates) allows several model and effort pairs in one state queue. A settings edit applies to new launches and claims, not work an admitted agent already holds. The following checks use disposable data and local fixtures, not model providers.

| Boundary | Check |
| --- | --- |
| Distinct pairs, concurrent claims, capacity, and exact stop | `supervision::two_local_profiles_share_capacity_but_not_stop_confirmation` runs a local daemon with two pairs in the same state queue. Both claim different issues; a third waits for a verified stop. The daemon finishes the withdrawn pair's existing claim and runs the remaining pair on the waiting issue. |
| Pair removal across the API | `state_agent_configuration::withdrawing_a_project_pair_fences_pending_start_and_new_claims` rejects registration from a buffered offer and start of a reservation made before removal. After admission and a successful claim, a second withdrawal empties the queue and rejects a previously observed candidate. The committed claim replay remains exact and the agent finishes that claim. |
| Admission and claim transaction boundaries | `store::agent_settings::tests::withdrawal_rechecks_pickup_without_rewriting_committed_outcomes` removes a pair between planning and committing a start, then checks that no new claim can bypass the changed settings. `store::agent_tests::one_agent_slot_and_one_claim_winner_under_concurrent_attempts` checks that overlapping requests cannot commit two live claims for the same issue or exceed capacity. |
| Project-specific edits | `project_pause::project_agent_pairs_cli_reads_replaces_and_clears_an_exact_project_setting` exercises CLI reads and writes at observed revisions for the chosen project. |

Run a named tracer with `cargo test --locked --test tracer TEST_NAME -- --exact` (the daemon case requires Linux). Run a store case with `cargo test --locked --bin shunt TEST_NAME -- --exact`.
