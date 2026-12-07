# Local deployments

Run one or more named Shunt instances on one local server. Instances have independent work and share the runner pool. Each instance has its own projects, workflow definitions, routing policy, context, activity and artifact data. The deployment registry owns users, memberships, runners and occupied runner slots.

The server listens on loopback. `/healthz` checks liveness; `/readyz` checks that the registry and all instance stores are readable. A dispatch hold does not make the server unready. Provisioning an instance is a local operator action, not an HTTP endpoint or a permission that instance members receive. Keep the registry and instance files in one private directory on a reliable local filesystem. Do not move or attach individual database files.

## Provision and select an instance

Set `SHUNT_SERVER_SEED` to the deployment's private server seed. Generate a direct-user key locally and keep the key file private. Initialization takes the printed fingerprint, not the bearer:

```sh
shunt member key --key-file alice.key
mkdir -m 700 deployment
shunt instance init --deployment deployment --user alice --fingerprint "$fingerprint" --initial-instance work
shunt serve --deployment deployment
```

To give another user ownership of an instance, first enroll that identity through an existing instance owner's membership grant. Stop the deployment, then create the new instance using the registered user ID. Owning one instance does not grant ownership or membership in another.

Manage your own direct-user keys with `shunt member keys`; their names and generations belong to your deployment account, not a selected instance.

Run `shunt instance list` with a direct-user key to see the named instances you own or have joined. The command sends one request to `GET /v1/instances` on the deployment and returns a JSON array of instance IDs in sorted order. It does not require or use an instance selector.

Use `instance/project` for project operations. For example, `shunt issue show work/ops/42` sends `GET /instances/work/v1/projects/ops/issues/42`. Set `SHUNT_PROJECT=work/ops` to use a bare issue number. Instance-wide commands such as workflow definition management still take an instance ID. Issue numbers, project IDs and workflow names are local to the selected instance. Shunt does not guess an instance for user or integration requests. A run key selects its own instance and project internally. A qualified issue reference must match that scope.

## Runners and activity

Use `shunt runner register NAME --key-file runner.key` once per runner. Registry-level runner commands use the server origin without an instance selector. Start the daemon with `shunt runner --config runner.toml` to configure several named harness profiles under the same runner key. Each profile has its own command and slot limit, within the daemon's shared limit. See the [runner configuration example](local-tracer.md#declare-capacity-and-launch-an-agent).

A profile selects an instance (`work`) or one project (`work/ops`). An instance selector includes eligible projects created later. Without a configuration file, use repeatable `--enable-agent` flags with the same selector forms and supply the command after `--`. The owner must be eligible to run work in every declared instance.

Pausing a runner stops new reservations and claims across its instances without stopping existing work. Rotating or revoking its credential fences the retired generation immediately. An admitted execution continues to count against the slot budget until its runner proves that the exact execution stopped. The retired credential cannot take new work; it can reconcile its own outstanding stops.

`shunt runner activity` reads the user's private runner history, not instance activity. Its cursor belongs to the user, deployment and current restore epoch. After restoring a deployment, start reading without the old cursor.

## Back up and restore

Stop the server before using deployment maintenance. The snapshot contains the full registry and every registered instance file, including database-stored artifact bytes. It cannot be used to import an individual instance.

```sh
shunt instance backup --deployment deployment deployment.backup
shunt instance verify deployment.backup
shunt instance restore deployment.backup deployment.restored
shunt serve --deployment deployment.restored
```

The restored copy starts with a persistent hold in every instance. Each instance owner must confirm the original deployment is fenced and settle all stop obligations in that instance before releasing its hold. Releasing one hold never clears a sibling's hold or frees a slot owed for a sibling execution. Use the matching instance selector with `shunt restore status` and `shunt restore activate`. See [offline deployment maintenance](offline-backup.md) for verification and recovery details.
