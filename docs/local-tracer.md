# Run the local tracer

Create an issue, execute a command in a fresh Git checkout, and read its result after a server restart. This tracer runs on loopback with one runner, one slot, and a fixed model and effort. Use a trusted local command. A live executor retries reports across server outages. A surviving runner stops and reaps the children it adopted after its executor exits. It checks ownership through Linux process file descriptors (pidfds) and verifies that it has no children left before it launches another executor. This proof applies to that daemon's own execution tree. The server keeps the runner slot reserved until it accepts the supervising daemon’s matching stop acknowledgement.

Run the blocks in order in one fresh Bash shell from the Shunt repository root. Run the daemon on Linux with procfs mounted at `/proc` and kernel support for `pidfd_open`, `pidfd_send_signal`, and `waitid(P_PIDFD)`. Start it under a separate init process and with no inherited children. The daemon refuses to run as PID 1. You also need the pinned Rust toolchain, Git, OpenSSL and jq. The fixture uses a temporary directory and an automatically assigned port.

## Build and prepare the fixture

```bash
set -euo pipefail
# Give each background job its own process group, including its children.
set -m
runner_pid=
server_pid=
cleanup() {
    local pid
    for pid in "$runner_pid" "$server_pid"; do
        if [[ -n $pid ]]; then
            /bin/kill -TERM -- "-$pid" 2>/dev/null || kill "$pid" 2>/dev/null || true
            wait "$pid" 2>/dev/null || true
        fi
    done
}
trap cleanup EXIT

cargo build --locked --target-dir target
bin="$PWD/target/debug/shunt"
work=$(mktemp -d)
echo "Fixture directory: $work"
git init -q -b main "$work/repo"
echo shunt-fixture > "$work/repo/fixture.txt"
git -C "$work/repo" add fixture.txt
git -C "$work/repo" -c user.name=Fixture -c user.email=fixture@example.invalid \
    -c commit.gpgsign=false commit -qm fixture
```

Generate disposable values for this session. The CLI uses the user key to create and read issues. The runner uses its own key to connect. The server uses the seed to derive each executor's run key. Keep the same values across the restart.

```bash
user_key=$(openssl rand -hex 32)
runner_key=$(openssl rand -hex 32)
seed=$(openssl rand -hex 32)
start_server() {
    SHUNT_USER_KEY="$user_key" SHUNT_RUNNER_KEY="$runner_key" SHUNT_SERVER_SEED="$seed" \
        "$bin" serve --listen "$1" --database "$work/shunt.db" \
        --repository "$work/repo" --revision main > "$work/address" &
    server_pid=$!
    for ((i=0; i<100; i++)); do
        if read -r url < "$work/address" && [[ $url == http://* ]]; then return 0; fi
        sleep 0.05
    done
    return 1
}
touch "$work/address"
start_server 127.0.0.1:0
```

## Run one issue

The runner starts a separate executor. The command checks the committed file and prints a marker. Each call to the shell function below starts a new CLI process.

```bash
SHUNT_RUNNER_KEY="$runner_key" "$bin" --server "$url" runner -- /bin/sh -ec \
    'test "$(cat fixture.txt)" = shunt-fixture; echo checkout-ok' &
runner_pid=$!
issue() { SHUNT_USER_KEY="$user_key" "$bin" --server "$url" issue "$@"; }
id=$(issue create --task 'Verify the fixture checkout' | jq -er .issue_id)
for ((i=0; i<100; i++)); do
    issue show "$id" > "$work/result.json"
    jq -e '.run.phase == "settled" and .run.stop_pending == false' "$work/result.json" >/dev/null && break
    sleep 0.1
done
jq -e --arg rev "$(git -C "$work/repo" rev-parse HEAD)" '
    .workflow_state == "implement" and .status == "idle" and .run.phase == "settled" and
    .run.result.outcome == "stalled" and .run.result.process.code == 0 and
    .run.result.process.revision == $rev and .run.logs[0].text == "checkout-ok\n"
' "$work/result.json"
```

Expect `true`. The issue stays in `implement`. Its status is `idle` because its one attempt has settled. The command exits with code zero. The run records `stalled` because it made no workflow progress.

## Reopen the result

```bash
kill "$runner_pid" "$server_pid"
wait "$runner_pid" "$server_pid" 2>/dev/null || true
runner_pid=
server_pid=
listen=${url#http://}
: > "$work/address"
start_server "$listen"
issue show "$id" > "$work/reopened.json"
cmp "$work/result.json" "$work/reopened.json"
kill "$server_pid"
wait "$server_pid" 2>/dev/null || true
server_pid=
```

A silent, successful `cmp` confirms the new server returned the same record. The temporary directory contains the fixture and database for inspection. If the named-ref source is missing at startup, the server still serves settled history. A new issue shows `repository_unavailable` with a hold reason. Restore the source and restart the server to resolve the branch again.

## Recover a local attempt

An assignment must start within five minutes of its committed claim. On expiry the server closes that attempt with `run.recovery` set to `launch_timeout`. It holds the runner for five minutes before assigning a fresh attempt. `previous_attempts` preserves the earlier ID and frozen launch inputs.

After admission, the daemon checks its supervised executor and renews ownership every 20 seconds using its runner credential and the execution ID received on a private pipe. A renewal has no activity event. If the daemon reports that executor's exit without an accepted finish, or an admitted owner goes five minutes without renewing, Shunt records `interrupted` once. The interrupted run has a null result and keeps the prior strike count. Its key loses authority. Only an executor finish accepted before interruption creates a receipt or contributes usage.

On server restart, an admitted owner gets one persisted five-minute window to renew or deliver a retained report. Another restart keeps the same deadline until the matching live owner renews. A settled run stays closed. The one-shot tracer leaves an interrupted issue idle so an ambiguous command does not run again.

Check `run.stop_pending` and `hold_reason` with `issue show`. A surviving daemon stops and reaps its managed descendants before sending the matching stop acknowledgement. If stop arrives ahead of an in-flight start, the daemon retains and resends its proof until admission or assignment expiry resolves the race. Even an ordinary finish leaves the slot reserved while that proof is outstanding. A replacement daemon prints the held run ID. It has no process handle for the prior daemon's execution tree and cannot certify that tree's stop. This slice leaves such capacity held for operator investigation. It has no administrative release command.

Shunt upgrades the tracer's version-one SQLite database when it opens it. Finish live work and stop the old runner before upgrading. Historical receipts and logs remain available. A migrated admitted attempt requires local stop evidence.
