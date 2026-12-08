# Model and effort routing acceptance

The [proposal](../proposal.md#model-and-effort-selection) lets the router set an issue's acceptable pairs. Runner profiles supply the pairs and slots they can serve. A policy edit affects new launches and claims, not work an admitted agent already holds. These checks use disposable data and local fixtures, not model providers.

| Boundary | Check |
| --- | --- |
| Distinct pairs, concurrent claims, capacity, and exact stop | `supervision::two_local_profiles_share_capacity_but_not_stop_confirmation` runs a daemon with two profiles that claim different issues. A third issue waits for capacity. The withdrawn pair's run still finishes its existing claim, and the remaining pair can take the waiting issue after an exact stop. |
| Pair withdrawal through the routing API | `routing_pairs::withdrawing_a_routed_pair_fences_pending_start_and_new_claims` rejects a buffered offer, a pending admission, and a fresh claim after the policy stops routing to the run's pair. The committed claim replay and existing claim still work. |
| Selection and queue limits | `store::agent_work::tests::ordered_pair_selection_fallback_and_admission_recheck` covers router preference, profile fallback, and a policy edit racing with admission. `store::agent_work::tests::compatible_candidates_filter_before_queue_page_limit` checks that incompatible issues do not fill the returned page. |
| Indexed scope enumeration | `store::agent_work::tests::availability_does_not_visit_unrelated_workflow_definitions` and `store::agent_work::tests::omitted_declaration_seeks_past_actor_only_state_backlog` bound the work of locating an eligible route. |
| Policy-only configuration | `project_pause::project_pair_controls_are_not_exposed` confirms the CLI and API have no separate pair setting. |

Run one tracer with `cargo test --locked --test tracer TEST_NAME -- --exact` (the daemon case requires Linux). Run a store case with `cargo test --locked --bin shunt TEST_NAME -- --exact`.
