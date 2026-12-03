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

## Run one issue

Use the same Bash terminal where you set `example` and `prefix`. Shell variables are local to that session. This example uses Git, OpenSSL, and jq, and creates a disposable Git repository and database. The Linux runner needs `/proc` and [pidfd support](local-tracer.md#run-the-local-tracer).

- `--repository` is the absolute path to the work Git repository. Keep Git on the server's and runner's `PATH`. The runner needs access to that path for each fresh checkout.
- `--revision` selects a branch, `HEAD`, or a full commit ID. The server resolves a named ref at startup and uses that exact commit for new runs.
- `--guidance` is optional baseline text for the launch inputs. Pass the text itself as a quoted argument.

Generate three separate values for this fixture. The server uses `SHUNT_SERVER_SEED`, a 32-byte random value in hex, to derive per-run credentials. `SHUNT_USER_KEY` authenticates the owner CLI, and `SHUNT_RUNNER_KEY` authenticates the runner. For an instance you keep, retain all three values privately across restarts. SQLite retains the issues and run results. Store the keys and seed separately from the database.

`shunt runner -- TRUSTED_COMMAND` runs the configured local command in each fresh checkout. Use an absolute executable path. This example gives the runner one fixed command that checks a committed file and prints a marker. This release has no built-in Codex execution.

```bash
bin="$prefix/bin/shunt"
repo="$example/repo"
state="$example/state"
seed=$(openssl rand -hex 32)
user_key=$(openssl rand -hex 32)
runner_key=$(openssl rand -hex 32)

(
    set -euo pipefail
    set -m
    umask 077
    unset SHUNT_EXTERNAL_KEY
    server_pid= runner_pid=
    cleanup() {
        for pid in "$runner_pid" "$server_pid"; do
            [[ -z $pid ]] && continue
            /bin/kill -TERM -- "-$pid" 2>/dev/null || true
            wait "$pid" 2>/dev/null || true
        done
    }
    trap cleanup EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM

    mkdir -p "$state"
    git init -q -b main "$repo"
    printf '%s\n' 'shunt-fixture' > "$repo/fixture.txt"
    git -C "$repo" add fixture.txt
    git -C "$repo" -c user.name=Fixture -c user.email=fixture@example.invalid \
        -c commit.gpgsign=false commit -qm fixture

    SHUNT_SERVER_SEED="$seed" SHUNT_USER_KEY="$user_key" SHUNT_RUNNER_KEY="$runner_key" \
        "$bin" serve --database "$state/shunt.sqlite" --repository "$repo" \
        --revision main --guidance 'Use the fixture checkout.' --listen 127.0.0.1:0 \
        > "$example/address" &
    server_pid=$!
    url=
    for ((i=0; i<100; i++)); do
        [[ -s "$example/address" ]] && read -r url < "$example/address" && break
        sleep 0.05
    done
    [[ $url == http://127.0.0.1:* ]] || { echo 'Shunt did not announce its URL' >&2; exit 1; }

    SHUNT_RUNNER_KEY="$runner_key" "$bin" --server "$url" runner -- /bin/sh -ec \
        'test "$(cat fixture.txt)" = shunt-fixture; echo checkout-ok' &
    runner_pid=$!
    issue() { SHUNT_USER_KEY="$user_key" "$bin" --server "$url" issue "$@"; }
    id=$(issue create --task 'Verify the fixture checkout' | jq -er .issue_id)
    for ((i=0; i<100; i++)); do
        issue show "$id" > "$example/result.json"
        jq -e '.run.phase == "settled" and .run.stop_pending == false' "$example/result.json" >/dev/null && break
        sleep 0.1
    done
    jq -e '.run | select(.phase == "settled" and .stop_pending == false and
        .result.process.code == 0 and .logs[0].text == "checkout-ok\n") |
        {result, logs}' "$example/result.json"
    kill -TERM "$server_pid"
    wait "$server_pid"
    server_pid=
)
```

Expect process exit code 0 and the log `checkout-ok`. The workflow outcome is `stalled` because the command leaves the issue in its starting state. The example stops the server and runner and leaves the result in `$example/result.json`.

For a server you start in the foreground, use its printed URL as `--server` for client commands. HTTP 200 from `/readyz` confirms a read from the live store at that instant. See [probe behavior](local-tracer.md#check-the-server). Press Ctrl-C and wait for the server to exit before backing up its database.

## Inspect client settings

Run `shunt config` to see the API origin the CLI will use. `--server` takes precedence over `SHUNT_SERVER`, which takes precedence over the default. Use `shunt config --json` for machine-readable output.

The report shows which client key variables are set. It prints only key names and presence. An invalid origin produces an error without printing the supplied value. This command reads local settings and makes no server request.

## Back up the stopped server

After a successful exit, create and verify an offline backup at a fresh path. Verify a backup before upgrading.

```bash
bundle="$example/backup"
"$prefix/bin/shunt" backup create "$state/shunt.sqlite" "$bundle"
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
