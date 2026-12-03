# Run an installed server

## Install the released Linux binary

On x86-64 Linux with glibc, download the asset whose name ends in `x86_64-unknown-linux-gnu.tar.gz` from the [latest Shunt release](https://github.com/dstoc/shunt/releases/latest). Set `archive` to the path of the downloaded file. Check its SHA-256 against the digest for that named asset in the [GitHub release metadata](https://api.github.com/repos/dstoc/shunt/releases/latest). Check that the archive contains only `shunt`.

```bash
sha256sum "$archive"
tar -tzf "$archive"
```

After those checks pass, extract the binary into a disposable directory. Confirm that its version matches the release you downloaded.

```bash
example=$(mktemp -d)
prefix="$example/install"
mkdir -p "$prefix/bin"
tar -xzf "$archive" -C "$prefix/bin" shunt
"$prefix/bin/shunt" --version
```

## Build from source

Use a source build to install from a specific commit or on a host without a compatible release archive. Run these commands from the Shunt checkout.

```bash
example=$(mktemp -d)
prefix="$example/install"
cargo install --locked --path . --root "$prefix"
```

Cargo uses the release profile and the pinned native Rust toolchain.

## Start the server

The installed binary includes the routing evaluator. At runtime, keep Git on the server's `PATH` to resolve a named branch. The example assumes the work repository has a committed `main` branch. The runner also needs Git and access to that repository.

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
