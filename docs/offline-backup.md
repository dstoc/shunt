# Offline database maintenance

Stop the server before taking a backup. Use directories owned by the operator for the source, destination parent, and temporary files. Keep those paths stable for the entire command. Other processes with write access could replace a path between checks. Use a fresh destination name for each backup and restore.

The bundle contains `manifest.json` and `shunt.sqlite`. The database can contain sensitive issue text, logs, routing policy, and execution history. Restrict access to the bundle. Back up the server seed, credentials, and Git repositories separately. The SHA-256 digest detects changes relative to the manifest. The operator must establish the provenance of the manifest.

Verification requires temporary space for a database copy. Restore requires space in the destination parent for a staged database. Both operations check the manifest, schema, SQLite integrity, and foreign keys. Restore leaves a database named `shunt.sqlite` in the destination directory. It leaves scheduling and dispatch stopped.

For a backup from an earlier schema, use the matching Shunt build to verify and restore the bundle. When you are ready to reactivate the instance, start the newer Shunt build with the restored database. Normal server startup applies the schema upgrade.

If publication succeeds but syncing the destination parent fails, the command exits with an error and the destination may already be visible. Its durability after a crash is unknown. Preserve it and verify the bundle or compare the restored database with a verified bundle before use. Choose a fresh destination for another attempt.

Inspect live claims and outstanding local stop holds separately. Fence the old deployment and reconcile outstanding executions and credentials before any decision to reactivate a restored instance.

Run these commands with your database and two unused directory names.

```sh
shunt backup create /srv/shunt/store.db /srv/backups/shunt-001
shunt backup verify /srv/backups/shunt-001
shunt backup restore /srv/backups/shunt-001 /srv/restore/shunt-001
```

Each command writes a JSON object with the schema version, live claim count, and stop hold count.
