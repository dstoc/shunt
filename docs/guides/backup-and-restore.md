# Back up and restore a deployment

An offline backup includes the deployment registry and every named instance. It includes all database-stored artifact versions and their bytes. It does not include the server seed, key files, or Git repositories. Back those up separately. Restrict access to the bundle: databases can contain task text, comments, logs, policy, and execution history.

## Upgrade from v0.4.9

The tested and supported upgrade starts from v0.4.9. Startup checks the schema version and database definitions. Other releases, including v0.4.8, share the schema 91 fingerprint. Compatibility with their actual data is unverified.

1. Stop the server. Use v0.4.9 to [create and verify a backup](#create-and-verify-a-backup) of the entire deployment. Keep the backup and the v0.4.9 binary together.
2. Start the new server. Startup upgrades each instance from schema 91 to 92 in its own exclusive transaction. The registry schema stays unchanged. Wait for the server to report readiness.
3. After a successful upgrade, stop the server and use the new binary to create and verify a new backup.

If an instance fails during migration, startup exits before readiness. Its transaction rolls back. Earlier instances can already be at 92 while the failed instance and later instances remain at 91. Keep the deployment stopped, preserve the pre-upgrade backup and correct the cause of the failure. Retry startup with the new binary. It opens instances already at 92 and upgrades the remaining instances at 91.

There is no automatic downgrade or backup format migration. Do not start v0.4.9 on a partially or fully upgraded deployment. To return to v0.4.9, restore the entire pre-upgrade backup in isolation with v0.4.9 and follow the restore procedure below. That backup excludes later changes. To upgrade a restored v0.4.9 backup, start the new server on the restored deployment. Offline backup, verification and restore require the matching format.

## Create and verify a backup

Stop the server and wait for it to exit. Use private operator-controlled directories for the deployment, the backup's parent, and temporary files. Keep those paths stable during maintenance. Use an unused destination for each backup or restore.

Set `SHUNT_SERVER_SEED` to the deployment seed. These examples assume the deployment is at `/srv/shunt/deployment`.

```sh
shunt instance backup --deployment /srv/shunt/deployment /srv/backups/shunt-001
shunt instance verify /srv/backups/shunt-001
```

Verification checks the bundle manifest, database integrity, stored artifacts, and application records such as evidence and execution history. The hashes detect changes relative to the manifest; keep the manifest somewhere you trust. Use a build that supports the bundle's schema.

## Restore in isolation

```sh
shunt instance restore /srv/backups/shunt-001 /srv/restore/shunt-001
shunt serve --deployment /srv/restore/shunt-001 --listen 127.0.0.1:3001
```

Restore validates the copy and gives each instance its own dispatch hold. It leaves the source deployment and backup unchanged. In the restored directory, `restore-manifest.json` records each instance’s restore ID, database digests, live claims, and pending stop obligations.

Keep the restored server on an isolated, trusted connection first. Set
`SHUNT_SERVER` to the address printed by the **restored** server before you
inspect or change access. For the example above:

```sh
export SHUNT_SERVER=http://127.0.0.1:3001
```

Member access reflects the snapshot, not any changes since it was taken. Review `shunt --instance work member list` and revoke stale grants before exposing the server or releasing the hold. The hold does not block reads by credentials that were active in the snapshot.

Restore retires the snapshot’s integration credentials and withdraws its grants. Source integration credentials do not work on the restored server, including ones issued after the backup. If an integration still needs access, register a fresh credential and grant
only the necessary scope after activation. To re-register an existing
integration name, read its current `version` with
`shunt --instance work integration key show ACTOR` and pass the token to
`integration key register` with `--base-version`. A new name does not need that
token.

## Reconcile and resume

With the instance owner's key, inspect each instance's hold on the restored server:

```sh
shunt --instance work restore status
```

Prevent the original deployment from serving or dispatching. Reconcile its reservations and obtain required stop confirmation for the exact execution from the runner supervising it. A replacement runner cannot certify that the original execution stopped. If you cannot verify a required stop, leave dispatch held.

After fencing and reconciliation, set `restore_id` to the ID from the status response:

```sh
shunt --instance work restore activate "$restore_id" --original-fenced
```

Activation requires all runs and reservations to be resolved and all required stops to be verified, even for a run that never claimed an issue. An old restore ID is not valid for another restore; read the current status before retrying. Releasing one hold does not release another instance’s hold or free its occupied slots.

A held server accepts connections and authorized recovery reports. It does not start or reassign agent work. Restarting the restored server does not remove the hold. Recovery deadlines still apply.

If the command reports a final sync failure, the new directory may already be visible but may not survive a crash. Verify the source bundle and check the restored databases against the recorded digests before starting the copy.
