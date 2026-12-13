# First-release acceptance runbook

Use one owner, one configured project, synthetic credentials, loopback networking, and disposable data. Run the [locked checks](verification.md#executable-checks) and the rehearsals below on the exact candidate. Use a fresh database initialized by that candidate, not one from an older Shunt build. This fresh-database rehearsal does not verify upgrades. Verify released-schema upgrades separately under the [migration rules](../../AGENTS.md#database-schema-migrations). Use the matching binary for historical evidence or formats outside the supported upgrade path.

## First-release controls

The owner can [move an issue directly](../local-tracer.md#move-an-issue-directly) between distinct backlog, active, and terminal states. The move records a state entry and revokes the live claim atomically. Without a direct-move grant, external actors use configured actions on issues routed to them. The owner can also [pause project pickup](../local-tracer.md#pause-project-pickup), [revoke a claim or cancel an agent](../local-tracer.md#cancel-an-agent-or-revoke-a-claim), and inspect verified process stop. Scoped direct moves by external actors, per-runner pause, and execution-access withdrawal are [later delivery gates](../proposal.md#later-delivery-gates).

## Run the installed command check

Run the following blocks in Bash. Start in a clean local Git checkout at the exact candidate commit. Use Linux with procfs, pidfd support, Git, `jq`, the pinned Rust toolchain, and a native build toolchain. The fixtures look for Git and `jq` in `/usr/bin` or `/bin`. Set up the [locked dependency cache](verification.md#offline-verification) first if running offline.

After the locked checks, install the candidate without replacing any existing Shunt installation:

```bash
set -euo pipefail
test -z "$(git status --porcelain)"
git rev-parse HEAD
work=$(mktemp -d)
prefix="$work/install"
cargo install --locked --path . --root "$prefix"
"$prefix/bin/shunt" --version
sha256sum "$prefix/bin/shunt"
```

### Run the fixture

Run the [installed fixture](../../tests/tracer/installed_acceptance.rs) from that same checkout. Supply the installed binary by its absolute path. The fixture creates its own repository and database. It uses a deterministic local command, the real installed Shunt server, CLI, and executor, and a fixture that supervises launch and supplies stop reports.

```bash
env -u SHUNT_ACCEPTANCE_EXPECTED_FIXTURE TMPDIR="$work" \
    SHUNT_ACCEPTANCE_BIN="$prefix/bin/shunt" \
    cargo test --locked --all-features --test tracer \
    installed_acceptance::installed_command_acceptance -- --ignored --exact --nocapture \
    2>&1 | tee "$work/installed-command.log"
```

Require exactly one passing test and the `Installed command executor:` summary. The fixture checks issue creation and checkout, claim and submission, the external actor's acceptance with exact artifact evidence, comment replay, verified stop, cancellation and a fresh claim, usage, and held restore. The restored witness stays unassigned after matching stop clears the process hold. Only fenced owner activation allows a fresh run to claim and complete it. The backup and restore reports in the transcript identify the exercised schema.

### Run the source-built self-development rehearsal

Next, run the [self-development rehearsal](self-development-acceptance.md) from the same candidate checkout. It launches Cargo-built Shunt processes, **not** the installed executable. It independently checks the stock runner and local-command harness against a disposable copy of Shunt itself.

```bash
TMPDIR="$work" cargo test --locked --all-features --test tracer \
    self_development::accepts_a_checked_shunt_documentation_commit -- --ignored --exact \
    2>&1 | tee "$work/self-development.log"
test -z "$(git status --porcelain)"
```

Require exactly one passing test and an unchanged candidate checkout. Together these runs cover the installed path and the repository edit and acceptance path. Neither uses a live provider or GitHub as fixture input. The default checks compile these two opt-ins but do not run them.

## Smoke-test a published release asset

If an archive has already been published, test it separately. Use a clean local checkout of the **release tag**, which can differ from the earlier candidate commit. The [release workflow](../../.github/workflows/release-please.yml) builds a locked release binary for x86-64 Linux with glibc and packages one file, `shunt`. Compare the archive to the digest recorded for that asset in the published release metadata. Do not derive the expected digest from the downloaded file. Fail the check if the digest is missing or differs.

In Bash set `tag` to the release tag, `archive` to the absolute path of `shunt-TAG-x86_64-unknown-linux-gnu.tar.gz`, and `expected_sha256` to its recorded SHA-256 hex digest (without the `sha256:` prefix). From the tag's matching source checkout:

```bash
set -euo pipefail
test -z "$(git status --porcelain)"
test "$(git rev-parse HEAD)" = "$(git rev-parse --verify "refs/tags/$tag^{commit}")"
git rev-parse HEAD
test "$(basename -- "$archive")" = "shunt-$tag-x86_64-unknown-linux-gnu.tar.gz"
printf '%s  %s\n' "$expected_sha256" "$archive" | sha256sum --check --strict
test "$(tar -tzf "$archive")" = shunt
work=$(mktemp -d)
prefix="$work/install"
mkdir -p "$prefix/bin"
tar -xzf "$archive" -C "$prefix/bin" shunt
test "$("$prefix/bin/shunt" --version)" = "shunt ${tag#v}"
sha256sum "$prefix/bin/shunt"
```

Repeat the [installed fixture invocation](#run-the-fixture) with this `work` and `prefix`, **without** reinstalling from source. Require the same claim, acceptance, stop, and held-restore checks from the extracted executable. Record the release tag, archive and executable digests, platform, and result separately. Archive validation alone does not establish that the executable works, and this smoke test does not publish or deploy anything.

## Recorded evidence

These are earlier results, not sign-off for another candidate. The planned installed Codex rehearsal was skipped. The historical App Server experiment below is not a substitute for a current installed Codex or live-provider check.

- A local harness exit with three live claims produced one run settlement and one stalled outcome, one matching activity event, and one strike per claim. Exact finish replay returned the same receipt. [#97](https://github.com/dstoc/shunt/pull/97)
- A surviving runner handled the loss of its supervised executor with three live claims. The fixture verifies per-claim settlement, matching stop replay, and slot reuse. [#98](https://github.com/dstoc/shunt/pull/98)
- A deterministic store fixture covers owner revocation during offline grace, renewal before the deadline, and expiry without strikes when ownership is not renewed. Real network reconnect is outside this fixture. [#99](https://github.com/dstoc/shunt/pull/99)
- The optimized installed local-command fixture passed the held-restore check. Matching stop proof cleared the stop hold while restore still withheld work offers. After fenced owner activation, a fresh run claimed the backed-up witness and completed it with exit code 0 and matching stop proof. [#104](https://github.com/dstoc/shunt/pull/104)
- The source-built self-development rehearsal passed with a local-command runner and disposable checkouts. It proved independent verification and acceptance of the exact patch, not an installed-binary or release-asset pass. [#270](https://github.com/dstoc/shunt/pull/270)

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

Record pass, fail, skipped, or pending against the exact commit, schema, binary digest, and invocation. Keep the transcripts and any reported fixture revision, issue and run IDs, evidence digest, process outcome, usage, verified stop, and backup or restore result. Record a failing assertion rather than marking the entire gate passed. Redact bearer values and keep disposable data out of release artifacts. The [proposal](../proposal.md#first-release-acceptance) defines the acceptance gates; their component tests are mapped in [Verification](verification.md).
