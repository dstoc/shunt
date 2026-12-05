# Run an installed server

## Select a binary

This guide follows the state-agent cutover checkpoint. [Build from source](#build-from-source) to run its fixture. To reinstall an earlier release on x86-64 Linux with glibc, download the asset whose name ends in `x86_64-unknown-linux-gnu.tar.gz` from the [release you need](https://github.com/dstoc/shunt/releases). Set `archive` to the path of the downloaded file. Check its SHA-256 against the digest for that named asset in that release’s GitHub metadata. Check that the archive contains only `shunt`.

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

## Run one issue

Run the [local tracer](local-tracer.md) in the same Bash session. Point it at the installed checkpoint binary first.

```bash
export SHUNT_TRACER_BIN="$prefix/bin/shunt"
```

The tracer creates a disposable repository and fresh database, installs a destination policy, and starts the runner. The command claims one issue, verifies its Git checkout, and takes the configured action. The tracer checks the run’s settlement and verified stop, then reads the same agent history after a server restart. The stopped database remains at `$work/shunt.db`.

For a server you start in the foreground, use its printed URL as `--server` for client commands. HTTP 200 from `/readyz` confirms a read from the live store at that instant. Press Ctrl-C and wait for the server to exit before backing up its database. Keep the repository available to the runner and retain the owner key, runner key, and server seed privately across restarts.

If your database uses an older schema, start this checkpoint with a fresh database. Keep the matching earlier binary for older databases and backups. Before 1.0, Shunt does not provide schema migrations.

## Inspect client settings

Run `shunt config` to see the API origin the CLI will use. `--server` takes precedence over `SHUNT_SERVER`, which takes precedence over the default. The command also reports whether the client has `SHUNT_API_KEY` set. Use `shunt config --json` to include its recognized kind. Both forms omit the bearer value.

The report shows which client key variables are set. It prints only key names and presence. An invalid origin produces an error without printing the supplied value. This command reads local settings and makes no server request.

## Back up the stopped server

After a successful exit, create and verify an offline backup at a fresh path. Verify a backup before upgrading.

```bash
bundle="$work/backup"
"$prefix/bin/shunt" backup create "$work/shunt.db" "$bundle"
"$prefix/bin/shunt" backup verify "$bundle"
```

Keep the repository and credentials separately when backing up or moving the installation. See [offline database maintenance](offline-backup.md) for restore and reactivation.

## Build from source

Use a source build to install from a specific commit or on a host without a compatible release archive. Run these commands from the Shunt checkout.

```bash
example=$(mktemp -d)
prefix="$example/install"
cargo install --locked --path . --root "$prefix"
```

Cargo uses the release profile and the pinned native Rust toolchain. Then [run one issue](#run-one-issue) with the installed binary.
