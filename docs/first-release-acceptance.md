# First-release acceptance runbook

Use one owner, one configured project, disposable data, and a local fixture repository. Run the [locked checks](verification.md#executable-checks), then [build and install Shunt from source](installed-server.md#build-from-source) at the commit under test. Record the Shunt commit and the fixture repository commit.

## Run the installed command check

From the source checkout used to install Shunt, run this opt-in tracer test. It uses the installed executable for all Shunt processes, a temporary Git repository and database, and synthetic keys.

```sh
SHUNT_ACCEPTANCE_BIN="$prefix/bin/shunt" cargo test --locked --test tracer \
  installed_acceptance::installed_command_acceptance -- --ignored --exact --nocapture
```

Expect one passing test and an `Installed command executor:` summary covering the queue and evidence, comment replay, cancel and resume, usage window, verified stop, and held restore. Child processes and temporary data are cleaned up by the fixture. To check failure reporting, repeat with `SHUNT_ACCEPTANCE_EXPECTED_FIXTURE="deliberate mismatch"` and require a nonzero exit with `installed checkout fixture failed before it reached the ready gate`. The checked-in selector uses a deterministic local command. See the [linked App Server rehearsal](#linked-app-server-rehearsal) for the Codex evidence.

## Verified installed Shunt flow

The installed-binary smoke exercised the commands below with a deterministic local command, an admitted client that submitted the run action, and a supervising fixture that reported exact stop. Use the [tracer fixture and disposable keys](local-tracer.md#build-and-prepare-the-fixture). In the installed-server command, set the disposable `SHUNT_EXTERNAL_KEY` and pass `--workflow-definition PATH` with this definition for a fresh database.

```json
{
  "revision": 13,
  "initial": "work",
  "states": {"work": "work", "check": "external_wait", "accepted": "terminal"},
  "actions": [
    {"id": "submit", "from": "work", "to": "check", "actors": ["run"]},
    {"id": "accept", "from": "check", "to": "accepted", "actors": ["external:tracer"],
     "evidence": {"kind": "file", "name": "verification"}}
  ]
}
```

Set `bin="$prefix/bin/shunt"` and `url` to the server's printed loopback URL. Give the owner CLI its disposable `SHUNT_USER_KEY`. Create the issue and a dependent to observe assignment after verified stop.

```bash
id=$("$bin" --server "$url" issue create --task "Verify installed workflow" \
  --workflow-revision 13 | jq -er .issue_id)
"$bin" --server "$url" issue create --task "Wait for verified stop" --blocked-by "$id"
```

Use the real [assignment stream](local-tracer.md#declare-the-runners-slot) and feed its four-field assignment to the installed `"$bin" --server "$url" execute -- /bin/sh -ec COMMAND` with the deterministic checkout check from [verification](verification.md#first-end-to-end-milestone). The executor emits its `execution_id` on private stdout before sending the start request. Confirm admission by waiting for the fixture command's ready marker after its checkout check, or by successfully reading the admitted run with `run inspect`. Keep the fixture command waiting at a bounded gate while the trusted executor-side client takes `submit`. Use the assigned `run_id`, run key, and confirmed execution ID. Keep the run key in the executor-side client environment and out of the fixture command and transcripts.

```bash
run_view=$("$bin" --server "$url" run inspect "$run_id" |
  jq -er 'select(.available_actions | index("submit"))')
"$bin" --server "$url" run take "$run_id" submit \
  --execution-id "$execution_id" --base-version "$(jq -er .version <<< "$run_view")" \
  --workflow-revision "$(jq -er .workflow_revision <<< "$run_view")"
issue_version=$("$bin" --server "$url" issue show "$id" | jq -er .version)
proof=$("$bin" --server "$url" artifact upload "$id" verification ./proof.txt \
  --base-version "$issue_version" | jq -er .version_id)
actor_view=$("$bin" --server "$url" workflow inspect "$id")
"$bin" --server "$url" workflow take "$id" accept \
  --base-version "$(jq -er .version <<< "$actor_view")" \
  --workflow-revision "$(jq -er .workflow_revision <<< "$actor_view")" --evidence-version "$proof"
"$bin" --server "$url" artifact download "$id" "$proof" ./pinned-proof.txt
cmp ./proof.txt ./pinned-proof.txt
```

Use `SHUNT_RUN_KEY` for the two run commands and `SHUNT_EXTERNAL_KEY` for workflow inspection and acceptance. The artifact commands use the owner key. Prepare `proof.txt` with the checkout check result and choose an unused download path.

- Publish a replacement under the same name at the current issue version. Check that `artifact current` returns its new ID and `issue show` retains the accepted actor and original version. Download that original ID again and compare its bytes.

### Restore with a stop hold

1. On the source, release the local command and inspect settlement with `issue show`. Record the process exit, logs, workflow outcome, and `run.stop_pending`. Send a mismatched execution ID through the fixture runner's ownership path. Verify that the hold persists and the dependent has no assignment.
2. Have the trusted fixture supervisor verify that the original execution tree has stopped and retain its exact run and execution IDs with the stop proof. Withhold the matching report on the source, where accepting it would release runner capacity. Stop and fence the source so it cannot dispatch again. With the stop hold still durable, use `backup create`, `backup verify`, and `backup restore`. [Offline backup and restore](offline-backup.md)
3. On the restored copy, connect the fixture runner and check `restore status`. Verify the pinned evidence bytes and require activation to fail while the stop hold is unresolved. Submit the retained matching stop proof to the restored instance. Check that the stop hold clears and the dependent remains unassigned while dispatch is held.
4. Use `restore activate "$restore_id" --original-fenced` and verify that the dependent receives and settles a fresh assignment. For an independent clean-stop control, use the [local tracer](local-tracer.md#recover-a-local-attempt).

## Linked App Server rehearsal

The [first-release proposal](proposal.md#first-release-acceptance) calls for a small repository change through an installed Shunt binary, scoped acceptance with exact evidence, and settlement and held restore. One linked rehearsal passed on Shunt commit `e2e31aa78c8666d9d42e9908ba45d1e7abda8ff6` with Shunt `0.1.0` and Codex `0.172.0-alpha.2`. It used the workflow and restore sequence above in one disposable project.

### Fixture recipe

1. Install Shunt from the candidate with `cargo install --locked --path . --root "$prefix"`. Commit a file named `fixture.txt` containing `before` and a trailing newline in the disposable source repository. Use the installed command executor, workflow revision 13 above, and a routing revision that returns `local-command` with effort `fixed`.
2. In the fresh executor checkout, have a trusted client launch the real Codex binary with the invocation below. Use a temporary credential-free Codex home configured for a fake model and a Responses endpoint bound to loopback. Keep the runner's sandbox and approval requirements in force.

   ```sh
   "$codex_bin" app-server --listen stdio:// --strict-config
   ```

3. Initialize the private stdio session. Start an ephemeral thread with `environments: []` and one dynamic tool, `shunt_fixture_edit`, whose schema takes an empty object. Start one turn. Script the first Responses stream to request that tool with a fixed call ID. Have the trusted client correlate `item/tool/call` to the active thread and turn, check the arguments and the file's starting bytes, and change only `fixture.txt` to `after` with a trailing newline. Return success once. Script the second stream to send a terminal message only after receiving output for the matching call ID. Require `turn/completed` with status `completed`. Reject unexpected calls, provider or model values, and requests carrying credentials.
4. Before checkout cleanup, compare the full Git diff with the expected one-line replacement and reject any other tracked or untracked change. Keep the command waiting at the bounded gate above while the admitted run takes `submit`. Upload the captured diff as `verification` for the actor to pin with `accept`. Reconnect the assignment stream before admission and the actor queue from its observed cursor. Run the stop and restore sequence above and check the pin and diff bytes after replacement and restore.

The linked run used a local extension of the installed tracer, including an App Server launcher and two-response stub. The checked-in selector does not include that extension. The recipe describes the fixture for a repeat rehearsal.

### Recorded outcome

- Parent run `83c131a5-fe94-4a02-bb9d-cee1554e4467` received the same assignment after reconnecting. Codex completed one turn with two credential-free localhost Responses requests and one trusted-client edit. The captured diff replaced `before` with `after` in `fixture.txt` and had SHA-256 `78eadb6c52f7a1f3115795ea34cde2f0d9237888154493b9cc13e41e04a34505`. The source repository stayed unchanged. Shunt removed the checkout and settled the run with exit 0 and outcome `progress`. The usage figures came from a fixture.
- The actor accepted at version 7. A stale action returned HTTP 409 and two cross-role actions returned HTTP 403. Reconnecting the queue after sequence 5 replayed the exit and checkpoint at sequence 8. The original pin and diff bytes survived replacement and restore.
- Schema 20 backup, verification, and restore reported one stop hold and zero live claims. A mismatched stop ID left the dependent unassigned. On the restored copy, matching stop proof cleared the hold while dispatch stayed paused. Only owner activation released dispatch. After a cancel and resume control, dependent run `1e6f794e-fb80-44ae-b87a-d271125cbb3b` settled with exit 0 and verified stop.

`scripts/all-checks.sh` passed independently on a clean checkout of the same candidate. It covered discarded completion and finish responses in `execution_identity::restart_after_discarded_completion_and_finish_replies` and two restored boots with dispatch held in `restore::connected_runner_waits_through_two_restored_boots_until_fenced_owner_activation`. The linked run covered assignment reconnect and a restore with a stop hold. Lost finish acknowledgements and a restore with live claims were outside that linked run.

The trusted client performed the edit requested by real Codex App Server. Built-in Codex shell and filesystem tools, live provider behavior, and provider usage remain unverified.

## Record the outcome

For each check, record pass, fail, or pending, with the exact invocation or test selector. Keep the fixture revision, issue and run IDs, state entry and issue versions, actor event or cursor, artifact ID and hash, process outcome and reported usage, stop disposition, and backup digest and restore status. Redact bearer values and keep disposable data out of release artifacts. The [proposal](proposal.md#first-release-acceptance) defines the acceptance gates.
