# Offline database maintenance

This page covers standalone databases. For a registry and several instances, use [local deployment maintenance](local-deployment.md#back-up-and-restore).

Stop the server before taking a backup. Use directories owned by the operator for the source, destination parent, and temporary files. Keep those paths stable for the entire command. Other processes with write access could replace a path between checks. Use a fresh destination name for each backup and restore.

The bundle contains `manifest.json` and `shunt.sqlite`. The database can contain sensitive task text, comments, logs, routing policy, and execution history. Restrict access to the bundle. Back up the server seed, credentials, and Git repositories separately. The SHA-256 digest detects changes relative to the manifest. The operator must establish the provenance of the manifest.

Backup creation, verification, and restore require the current schema. Before 1.0.0, Shunt does not migrate older databases. Keep the original database and backup bundle if the current build cannot use them.

Verification checks the manifest, SQLite integrity, foreign keys, artifact numbering and hashes, and folder manifests. It checks transition evidence against the action requirement recorded at the time. Primary and related activity retain the definition revision of the issue they describe. Verification checks each revision against the issue’s workflow when the event occurred. It also validates settlements, comments, cancellation, and resume. Direct moves retain the source and destination revisions, the exact revoked claim when present, and the acting key and grant at the time of the move. Integration-created issues retain their creation actor, credential, grant, and initial consent. Integration proposal decisions retain the reviewer, credential, and grant used at the time.

Restore sets a fresh dispatch hold in a private staged copy, retires the snapshot’s integration credential and any active explicit grant, validates it, and publishes the directory. Neither the restored snapshot bearer nor any later source bearer is accepted by the copy. Activating the copy does not restore integration access. Register a fresh credential and grant only the needed scope after activation. The original database, bundle image, and bundle manifest retain their original bytes. The destination contains `shunt.sqlite` and `restore-manifest.json`. The restore manifest records the verified snapshot digest, restored database digest at publication, restored schema, restore ID, live claim count, and outstanding stop hold count.

A restored server accepts connections and exact recovery reports. It withholds new claims, assignment replay, start admission, execution launch and run-authored workflow completion. Recovery deadlines continue to apply. An outstanding process stop hold requires exact stop evidence. Moving the database or restarting the server preserves the dispatch hold. Ordinary restarts preserve the existing dispatch posture.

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


### Reconcile membership before exposing a restored copy

Member grants in a backup reflect the snapshot, not any later withdrawals.
Start the restored server on an isolated, trusted connection. Review
`shunt member list` and revoke stale grants before you expose the server or
release its restore hold. The hold blocks dispatch, not reads by credentials
that were active in the snapshot.
