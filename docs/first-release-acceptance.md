# First-release acceptance runbook

Use one owner, one configured project, disposable data, and a local fixture repository. Run the [locked checks](verification.md#executable-checks), then [install the release binary](installed-server.md) from the commit under test. Record the Shunt commit and the fixture repository commit.

## Run the installed command check

From the source checkout used to install Shunt, run this opt-in tracer test. It uses the installed executable for all Shunt processes, a temporary Git repository and database, and synthetic keys.

```sh
SHUNT_ACCEPTANCE_BIN="$prefix/bin/shunt" cargo test --locked --test tracer \
  installed_acceptance::installed_command_acceptance -- --ignored --exact --nocapture
```

Expect one passing test and an `Installed command executor:` summary covering the queue and evidence, comment replay, cancel and resume, usage window, verified stop, and held restore. Child processes and temporary data are cleaned up by the fixture. To check failure reporting, repeat with `SHUNT_ACCEPTANCE_EXPECTED_FIXTURE="deliberate mismatch"` and require a nonzero exit with `installed checkout fixture failed before it reached the ready gate`. This check covers the command executor. The Codex preflight remains separate.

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

Use the real [assignment stream](local-tracer.md#declare-the-runners-slot) and feed its four-field assignment to the installed `"$bin" --server "$url" executor -- /bin/sh -ec COMMAND` with the deterministic checkout check from [verification](verification.md#first-end-to-end-milestone). The executor emits its `execution_id` on private stdout before sending the start request. Confirm admission by waiting for the fixture command's ready marker after its checkout check, or by successfully reading the admitted run with `run inspect`. Keep the fixture command waiting at a bounded gate while the trusted executor-side client takes `submit`. Use the assigned `run_id`, run key, and confirmed execution ID. Keep the run key in the executor-side client environment and out of the fixture command and transcripts.

```bash
run_version=$("$bin" --server "$url" run inspect "$run_id" |
  jq -er 'select(.available_actions | index("submit")) | .version')
"$bin" --server "$url" run take "$run_id" submit \
  --execution-id "$execution_id" --base-version "$run_version"
issue_version=$("$bin" --server "$url" issue show "$id" | jq -er .version)
proof=$("$bin" --server "$url" artifact upload "$id" verification ./proof.txt \
  --base-version "$issue_version" | jq -er .version_id)
actor_version=$("$bin" --server "$url" workflow inspect "$id" | jq -er .version)
"$bin" --server "$url" workflow take "$id" accept \
  --base-version "$actor_version" --evidence-version "$proof"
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

## Pending Codex workspace-write preflight

Use a compatible normal Linux host with a supported Codex sandbox and the operator's managed permissions. Record `codex --version`. Check that release's sandbox help and use the documented local Linux sandbox test with its workspace-write policy. The subcommand and profile flags vary by release. If the active release does not document the required invocation, record the blocker and stop. [Codex sandbox and approvals](https://developers.openai.com/codex/agent-approvals-security)

In a separate disposable Git checkout with a committed fixture file, run the following command **inside** that sandbox as the fixed edit payload. Keep network disabled and use an environment without provider or Shunt credentials.

```sh
/bin/sh -c 'printf "%s\n" "offline workspace edit" > fixture.txt'
```

Run `git diff -- fixture.txt` from the operator shell after the sandbox command returns. Record the exact sandbox invocation, exit status, diagnostics, and the expected one-file diff. A sandbox startup error blocks this preflight. Keep the sandbox and approval requirements in force.

The offline edit checks workspace writes without a model call. The synthetic app-server fixture exercises transport only. Running Codex through a Shunt adapter and observing real provider behavior remain pending until a separately authorized test.

## Record the outcome

For each check, record pass, fail, or pending, with the exact invocation or test selector. Keep the fixture revision, issue and run IDs, state entry and issue versions, actor event or cursor, artifact ID and hash, process outcome and reported usage, stop disposition, and backup digest and restore status. Redact bearer values and keep disposable data out of release artifacts. The [proposal](proposal.md#first-release-acceptance) defines the acceptance gates.
