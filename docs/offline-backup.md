# Offline database maintenance

Stop the server before taking a backup. Use directories owned by the operator for the source, destination parent, and temporary files. Keep those paths stable for the entire command. Other processes with write access could replace a path between checks. Use a fresh destination name for each backup and restore.

The bundle contains `manifest.json` and `shunt.sqlite`. The database can contain sensitive task text, comments, logs, routing policy, and execution history. Restrict access to the bundle. Back up the server seed, credentials, and Git repositories separately. The SHA-256 digest detects changes relative to the manifest. The operator must establish the provenance of the manifest.

Verification checks the manifest, schema, SQLite integrity, foreign keys and artifact content hashes on a temporary copy. Schema 13 and later also check immutable folder manifests and member lengths. Schema 14 and later also check transition evidence against the action requirement recorded for the transition. The current verifier accepts schemas 11 through 22. Schema 16 adds indexes for actor activity snapshots and replay. Schema 18 records each settled attempt's activity timestamp and sequence for usage export. Schema 19 stores owner comments and their append receipts. Schema 20 stores owner cancellation and resume receipts for unadmitted assignments. Restoring schema 14 materializes its original actions in the pinned definitions. Restore upgrades earlier supported schemas in the private destination staging directory. It sets a fresh dispatch hold in the staged database, validates it, then publishes the directory. The original database, bundle image and bundle manifest retain their original bytes. The destination contains `shunt.sqlite` and `restore-manifest.json`. The latter records the verified snapshot digest, restored database digest at publication, restored schema, restore ID, live claim count and outstanding stop hold count.

For schema 18 and later, verification checks each settled attempt's timestamp and sequence against its terminal activity. For schema 19 and later, verification checks that each comment links to the activity that records its append and resulting issue version.

For schema 20 and later, verification checks that owner cancellation and resume receipts match their activity for the same run, issue, and resulting issue version. It also rejects owner cancellation or resume activity without a matching receipt.

Schema 21 verification checks the recorded workflow definition revision on primary and related activity against each row's own issue pin. It also checks any explicit transition revision. Restoring a schema-20 or earlier snapshot fills in that provenance on the staged copy.

Schema 22 assigns each existing workflow revision its own identity and makes that revision its current definition. Issues, state prompts, and journals refer to that identity. Verification checks that each primary and related activity revision belongs to its own issue's workflow and that any explicit transition revision matches the activity revision. Historical revisions remain available for replay and frozen launch inputs. The upgrade leaves issue and run IDs, event sequences, evidence, launch snapshots, settlements, and stop records intact.

A restored server accepts connections and exact recovery reports. It withholds new claims, assignment replay, start admission, execution launch and run-authored workflow completion. Recovery deadlines continue to apply. An outstanding process stop hold requires exact stop evidence. Moving the database or restarting the server preserves the dispatch hold. Ordinary in-place upgrades and restarts preserve the existing dispatch posture.

If publication succeeds but syncing the destination parent fails, the command exits with an error and the destination may already be visible. Its durability after a crash is unknown. Verify the source bundle and check the destination database against the restored digest before starting it.

Run these commands with your database and two unused directory names.

```sh
shunt backup create /srv/shunt/store.db /srv/backups/shunt-001
shunt backup verify /srv/backups/shunt-001
shunt backup restore /srv/backups/shunt-001 /srv/restore/shunt-001
```

After starting the restored server, inspect the hold with the direct user key. Fence the original deployment and reconcile its reservations and outstanding local stops. Set `restore_id` to the ID in the status response. Only then confirm fencing and release that hold.

```sh
shunt restore status
shunt restore activate "$restore_id" --original-fenced
```

Activation checks for unresolved live claims and stop holds in the same transaction as release. If activation reports a stale restore ID, run `restore status` against the same server. Check the current restore ID before retrying.

If activation reports unresolved reservations or outstanding stop proof, reconcile the reservations and obtain any required verified stop from the supervising runner. A replacement runner cannot certify the previous runner's execution tree. Keep dispatch held when stop proof is unavailable. [Local stop recovery](local-tracer.md#recover-a-local-attempt)

Scheduling and manual triggers are outside the current tracer.
