# Offline deployment maintenance

Back up the whole deployment, including the registry and every named instance. Installations with one instance use the same commands.

Stop the server before taking a backup. Use directories owned by the operator for the source, destination parent, and temporary files. Keep those paths stable for the entire command. Other processes with write access could replace a path between checks. Use a fresh destination name for each backup and restore.

The bundle contains `manifest.json`, `registry.sqlite3`, and the `instances/` directory. The databases can contain sensitive task text, comments, logs, routing policy, and execution history. Restrict access to the bundle. Back up the server seed, credentials, and Git repositories separately. The SHA-256 digest detects changes relative to the manifest. The operator must establish the provenance of the manifest.

Backup creation, verification, and restore require the current schema. Before 1.0.0, Shunt does not migrate older databases. Keep the original database and backup bundle if the current build cannot use them.

Verification checks the manifest, SQLite integrity, foreign keys, artifact numbering and hashes, and folder manifests. It checks transition evidence against the action requirement recorded at the time. Primary and related activity retain the definition revision of the issue they describe. Verification checks each revision against the issue’s workflow when the event occurred. It also validates settlements, comments, cancellation, and resume. Direct moves retain the source and destination revisions, the exact revoked claim when present, and the acting key and grant at the time of the move. Integration-created issues retain their creation actor, credential, grant, and initial consent. Integration proposal decisions retain the reviewer, credential, and grant used at the time.

Restore sets a fresh dispatch hold in a private staged copy, retires the snapshot’s integration credential and any active explicit grant, validates it, and publishes the directory. Neither the restored snapshot bearer nor any later source bearer is accepted by the copy. Activating the copy does not restore integration access. Register a fresh credential and grant only the needed scope after activation. Restore leaves the source deployment and backup unchanged. The restored deployment includes `restore-manifest.json`. For each instance, it records the snapshot and restored database digests, schema, restore ID, live claims, and outstanding stop holds.

A restored server accepts connections and exact recovery reports. It withholds new claims, assignment replay, start admission, execution launch and run-authored workflow completion. Recovery deadlines continue to apply. An outstanding process stop hold requires exact stop evidence. Restarting the restored deployment preserves its dispatch holds. Ordinary restarts preserve the existing dispatch posture.

If publication succeeds but syncing the destination parent fails, the command exits with an error and the destination may already be visible. Its durability after a crash is unknown. Verify the source bundle and check the destination database against the restored digest before starting it.

Set `SHUNT_SERVER_SEED` to the deployment seed. Use two unused destination paths.

```sh
shunt instance backup --deployment /srv/shunt/deployment /srv/backups/shunt-001
shunt instance verify /srv/backups/shunt-001
shunt instance restore /srv/backups/shunt-001 /srv/restore/shunt-001
shunt serve --deployment /srv/restore/shunt-001
```

After starting the restored server, inspect each instance’s hold with its owner key. Replace `work` with the instance ID. Fence the original deployment and reconcile its reservations and outstanding local stops. Set `restore_id` to the ID in the status response. Only then confirm fencing and release that hold.

```sh
shunt --instance work restore status
shunt --instance work restore activate "$restore_id" --original-fenced
```

Activation checks for unresolved live claims and stop holds in the same transaction as release. If activation reports a stale restore ID, run `restore status` against the same instance. Check the current restore ID before retrying.

If activation reports unresolved reservations or outstanding stop proof, reconcile the reservations and obtain any required verified stop from the supervising runner. A replacement runner cannot certify the previous runner's execution tree. Keep dispatch held when stop proof is unavailable. [Local stop recovery](local-tracer.md#recover-a-local-attempt)

Scheduling and manual triggers are outside the current tracer.


### Reconcile membership before exposing a restored copy

Member grants in a backup reflect the snapshot, not any later withdrawals.
Start the restored server on an isolated, trusted connection. Review
`shunt --instance work member list` and revoke stale grants before you expose the server or
release its restore hold. The hold blocks dispatch, not reads by credentials
that were active in the snapshot.
