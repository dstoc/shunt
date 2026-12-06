# Controlled repository work and self-development

Run this rehearsal from a local Shunt Git checkout:

```sh
cargo test --locked --test tracer self_development::accepts_a_checked_shunt_documentation_commit -- --ignored --exact
```

The tracer uses the Cargo-built Shunt server, runner, and executor, an actual local-command harness, and a disposable database and pair of Git clones. The harness claims an issue, checks its pinned prompt and checkout, makes one documentation commit, and attaches its patch. A separate checkout verifies the patch applies to the pinned base, passes `git diff --check`, and changes only the intended text. The owner reaffirms those bytes in the Check state, then the external actor accepts that exact version. Replacement leaves the original checked bytes and actor attribution readable. Issue run history retains the frozen context, repository revision, claim, log, observed checkout, and synthetic reported usage.

The harness also attempts a stale comment after attaching the patch. The stale write fails without leaving a comment. `reentry::owner_direct_move_revokes_one_claim_and_preserves_audited_entries` separately checks that a revoked claim cannot write, even after the issue returns to its original state. `guidance::frozen_guidance_and_live_journal_survive_transition_retries_and_offline_restore` checks prompt snapshot isolation and the launch-state journal through restore. `owner_context::declared_local_repository_runs_at_frozen_commit_and_survives_held_restore` checks frozen checkout metadata and held restore.

This is a local execution and acceptance rehearsal, not a live-provider or hosted-CI test. It does not merge the fixture commit into the source checkout, publish, or deploy.
