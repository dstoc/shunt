# Run an installed server

From the Shunt checkout, install a release-profile binary into a disposable directory.

```bash
example=$(mktemp -d)
prefix="$example/install"
cargo install --locked --path . --root "$prefix"
```

Cargo uses the release profile. The build needs the pinned toolchain and its `wasm32-unknown-unknown` target. The installed binary embeds the policy guest. At runtime, keep Git on the server's `PATH` to resolve a named branch. The example assumes the work repository has a committed `main` branch. The runner also needs Git and access to that repository.

Set `repo` to the absolute path of a local test repository. Use the [local tracer fixture](local-tracer.md#build-and-prepare-the-fixture) to create a repository or generate disposable values for `seed`, `user_key`, and `runner_key`. Retain those values across restarts. Create the database's parent directory before starting the server.

```bash
umask 077
state="$example/state"
mkdir -p "$state"
cd "$example"
SHUNT_SERVER_SEED="$seed" SHUNT_USER_KEY="$user_key" SHUNT_RUNNER_KEY="$runner_key" \
"$prefix/bin/shunt" serve --database "$state/shunt.sqlite" \
    --repository "$repo" --revision main --listen 127.0.0.1:0
```

The server prints its loopback URL after opening the database. Use that URL as `--server` for the installed CLI. A successful `/healthz` response confirms HTTP liveness. A successful `/readyz` response confirms a read from the live store at that instant. Before an upgrade, verify the offline backup separately. See [probe behavior](local-tracer.md#check-the-server). Set `SHUNT_USER_KEY` in the issue client's environment. To stop the foreground server, press Ctrl-C and wait for it to exit. After a successful exit, create a backup at a fresh path.

```bash
bundle="$example/backup"
"$prefix/bin/shunt" backup create "$state/shunt.sqlite" "$bundle"
"$prefix/bin/shunt" backup verify "$bundle"
```

Keep the repository and credentials separately when backing up or moving the installation. See [offline database maintenance](offline-backup.md) for restore and reactivation.
