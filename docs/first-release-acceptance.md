# First-release acceptance runbook

Use one owner, one configured project, disposable data, and a local fixture repository. Run the [locked checks](verification.md#executable-checks), then [build and install Shunt from source](installed-server.md#build-from-source) at the commit under test. Record the Shunt commit and the fixture repository commit. Start with a fresh schema 62 database. Shunt provides no migration from earlier schemas. Use the matching binary for backup, verification, and restore, including inspection of older evidence.

## First-release controls

The direct owner can use [`shunt issue move`](local-tracer.md#move-an-issue-directly) between distinct active states in the issue's current workflow. The move records a new state entry and revokes the live claim atomically. Without a direct-move grant, external actors take only configured actions on issues routed to them. The owner can [pause project pickup](local-tracer.md#pause-project-pickup), [revoke a claim or cancel an agent](local-tracer.md#cancel-an-agent-or-revoke-a-claim), and inspect verified process stop. Scoped external direct moves, per-runner pause, and execution-access withdrawal are [later delivery gates](proposal.md#later-delivery-gates), not first-release acceptance requirements. The [runner controls](local-tracer.md#pause-runner-pickup) and [manual issue parking](local-tracer.md#park-and-resume-an-issue) cover the current single configured runner only.

## Run the installed command check

From the source checkout used to install Shunt, run this opt-in tracer test. It uses the installed executable for all Shunt processes, a temporary Git repository and database, and synthetic keys.

```sh
SHUNT_ACCEPTANCE_BIN="$prefix/bin/shunt" cargo test --locked --all-features --test tracer \
  installed_acceptance::installed_command_acceptance -- --ignored --exact --nocapture
```

Expect one passing test and an `Installed command executor:` summary covering the queue and evidence, comment replay, cancellation and a fresh claim, the usage window, verified stop, and held restore with fresh completion. To check failure reporting, repeat with `SHUNT_ACCEPTANCE_EXPECTED_FIXTURE="deliberate mismatch"` and require a nonzero exit with `installed checkout fixture failed before it reached the ready gate`.

## Verified installed Shunt flow

Use the [installed fixture](../tests/tracer/installed_acceptance.rs) as the executable recipe. The [local tracer](local-tracer.md#build-and-prepare-the-fixture) covers setup and disposable credentials.

1. Start the server on loopback with `--workflow-definition PATH` and the fixture's canonical revision 13 definition. It uses UUIDs for the definition, states, and transitions, sets `initial_state_id` to Work, and declares two actions. The agent's `submit` leads to Check. The external actor `tracer` can take `accept` from Check to Accepted with a file artifact named `verification`. Use the owner key to configure `local-command/fixed` for Work in the `default` project with `base_revision: 0`. Install the fixture's destination policy, then create the issue and a dependent blocked by it. [Configure project agent pairs](local-tracer.md#configure-project-agent-pairs)
2. Declare one `local-command/fixed` slot, read the Work availability observation, and register a launch. Availability and registration leave issue selection to the agent. Start the installed `execute` command for the registered run and let it validate the committed checkout. The trusted agent client sets `SHUNT_AGENT_RUN`, `SHUNT_AGENT_EXECUTION`, and `SHUNT_API_KEY` for the admitted execution. Read `issue queue`, send the full observed candidate to `issue claim --candidate`, and read the issue version and workflow revision with `issue actions "$issue_uuid"`. Run `issue transition "$issue_uuid" submit --base-version "$base" --workflow-revision "$revision"` using that observation. [Launch and claim sequence](local-tracer.md#declare-capacity-and-launch-an-agent)
3. With the owner key, upload `verification` at the current issue version and retain its exact version UUID. Wait for Check to re-enter the actor queue at the version returned by upload. Under the external key, read `issue actions` and use that observation for `issue transition "$id" accept --base-version "$version" --workflow-revision "$revision" --evidence-version "$proof"`. The fixture matches the queue exit with the durable transition and verifies that replacing the artifact leaves the original evidence pin intact. [Routed actor commands](local-tracer.md#take-a-workflow-action)
4. Release the local command. Use `agent history` to check the claim, process exit, checkout revision, log marker, and stop hold. Check the fixture's raw usage, including the reported zero, with `usage export`. A mismatched stop report leaves the slot held. The fixture's supervisor supplies the matching run and execution after the child exits. The fixture then cancels a registered agent before admission, restarts the server, and launches a fresh agent that claims the dependent. [Recovery and stop](local-tracer.md#recover-an-agent-run)
5. Create an eligible witness issue on the source while the dependent agent's stop hold is outstanding. Shut down the source, then create and restore the backup with the matching schema 62 binary. Start the isolated copy and verify the original evidence bytes, comment replay, and usage. Check that `restore activate "$restore_id" --original-fenced` conflicts while stop is unresolved. Submit the retained matching stop report and check that the restored witness has no claim and the runner receives no work offer. [Offline backup and restore](offline-backup.md)
6. Fence the source and activate the restored copy with the owner key. Register a fresh local-command run on the restored copy. Verify that it checks out the fixture revision, claims the witness by its original issue ID, and completes it. Check the successful process result and confirm the matching stop.

The installed fixture uses a deterministic local command and a supervising fixture for stop reports.

## Acceptance status and recovery evidence

The planned installed Codex rehearsal was skipped by owner decision. It remains unverified, and [first-release acceptance](proposal.md#first-release-acceptance) remains open.

- A local harness exit with three live claims produced one run settlement and one stalled outcome, one matching activity event, and one strike per claim. Exact finish replay returned the same receipt. [#97](https://github.com/dstoc/shunt/pull/97)
- A surviving runner handled the loss of its supervised executor with three live claims. The fixture verifies per-claim settlement, matching stop replay, and slot reuse. [#98](https://github.com/dstoc/shunt/pull/98)
- A deterministic store fixture covers owner revocation during offline grace, renewal before the deadline, and expiry without strikes when ownership is not renewed. Real network reconnect is outside this fixture. [#99](https://github.com/dstoc/shunt/pull/99)
- The optimized installed local-command fixture passed the held-restore check. Matching stop proof cleared the stop hold while restore still withheld work offers. After fenced owner activation, a fresh run claimed the backed-up witness and completed it with exit code 0 and matching stop proof. [#104](https://github.com/dstoc/shunt/pull/104)

## Historical linked App Server rehearsal

This schema 20 rehearsal used Shunt commit `e2e31aa78c8666d9d42e9908ba45d1e7abda8ff6`, Shunt `0.1.0`, and Codex `0.172.0-alpha.2`. It used the earlier issue-assignment protocol in one disposable project. Use the matching old binary for that database and backup.

The rehearsal used a local extension of the installed tracer. It launched real Codex App Server over private stdio with a credential-free configuration and a loopback Responses stub. The stub called a fixture tool once. The trusted client checked the thread, turn, arguments, and starting bytes before editing `fixture.txt`. The client compared the full diff before checkout cleanup and uploaded it as the exact evidence for acceptance. The current checked-in selector runs the deterministic command described above.

### Recorded outcome


- Parent run `83c131a5-fe94-4a02-bb9d-cee1554e4467` received the same assignment after reconnecting. Codex completed one turn with two credential-free localhost Responses requests and one trusted-client edit. The captured diff replaced `before` with `after` in `fixture.txt` and had SHA-256 `78eadb6c52f7a1f3115795ea34cde2f0d9237888154493b9cc13e41e04a34505`. The source repository stayed unchanged. Shunt removed the checkout and settled the run with exit 0 and outcome `progress`. The usage figures came from a fixture.
- The actor accepted at version 7. A stale action returned HTTP 409 and two cross-role actions returned HTTP 403. Reconnecting the queue after sequence 5 replayed the exit and checkpoint at sequence 8. The original pin and diff bytes survived replacement and restore.
- Schema 20 backup, verification, and restore reported one stop hold and zero live claims. A mismatched stop ID left the dependent unassigned. On the restored copy, matching stop proof cleared the hold while dispatch stayed paused. Only owner activation released dispatch. After a cancel and resume control, dependent run `1e6f794e-fb80-44ae-b87a-d271125cbb3b` settled with exit 0 and verified stop.

`scripts/all-checks.sh` passed independently on a clean checkout of that schema 20 candidate. It covered discarded completion and finish responses in `execution_identity::restart_after_discarded_completion_and_finish_replies` and two restored boots with dispatch held in `restore::connected_runner_waits_through_two_restored_boots_until_fenced_owner_activation`. The linked run covered assignment reconnect and a restore with a stop hold. Lost finish acknowledgements and a restore with live claims were outside that linked run.

The trusted client performed the edit requested by real Codex App Server. Built-in Codex shell and filesystem tools, live provider behavior, and provider usage remain unverified.

## Record the outcome

For each check, record pass, fail, skipped, or pending, with the exact invocation or test selector. Keep the fixture revision, issue and run IDs, state entry and issue versions, actor event or cursor, artifact ID and hash, process outcome and reported usage, stop disposition, and backup digest and restore status. Redact bearer values and keep disposable data out of release artifacts. The [proposal](proposal.md#first-release-acceptance) defines the acceptance gates.
