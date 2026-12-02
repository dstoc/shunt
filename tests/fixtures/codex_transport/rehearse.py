"""Run the test peer through Shunt's real server, runner, executor, and inspection CLI."""
import contextlib
import json
from pathlib import Path
import selectors
import subprocess
import sys
import tempfile
import time


BIN = Path(sys.argv[1]).resolve()
DRIVER = Path(sys.argv[2]).resolve()
ENV = {"PATH": "/usr/bin:/bin"}
USER = {"SHUNT_USER_KEY": "synthetic-protocol-test-user"}
RUNNER = {"SHUNT_RUNNER_KEY": "synthetic-protocol-test-runner"}


def run(args, **kwargs):
    return subprocess.run(args, env=ENV, capture_output=True, timeout=15, check=True, **kwargs).stdout


@contextlib.contextmanager
def child(args, credentials, **kwargs):
    proc = subprocess.Popen([BIN, *args], env={**ENV, **credentials}, **kwargs)
    try:
        yield proc
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=15)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)
            raise


def cli(url, *args):
    return json.loads(subprocess.run([BIN, "--server", url, "issue", *args], env={**ENV, **USER},
                                     capture_output=True, check=True, timeout=15).stdout)


def attempt(case, code, root, revision, url):
    report = root / (case + "-usage.json")  # private to this one attempt
    issue = cli(url, "create", "--task", "No-op protocol rehearsal.")["issue_id"]
    args = ["--server", url, "runner", "--usage-file", report, "--",
            DRIVER, "--fixture-command", case, report]
    with child(args, RUNNER) as runner:
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            assert runner.poll() is None
            attempt = cli(url, "show", issue)["run"]
            if attempt and attempt["phase"] == "settled" and not attempt["stop_pending"]:
                break
            time.sleep(.05)
        else:
            raise TimeoutError(f"{case}: run did not settle and release its reservation")
    receipt = attempt["result"]
    logs = "".join(chunk["text"] for chunk in attempt["logs"])
    assert receipt["process"] == {"status": "exited", "code": code, "revision": revision}, logs
    assert receipt["outcome"] == "stalled"
    marker = {
        "unsupported": "unsupported model/effort", "stale": "completed",
        "drop": "transport failure (peer disconnected)",
        "request": "transport failure (unexpected peer frame)",
        "wrong-id": "transport failure (wrong reply id)",
        "oversize": "transport failure (record too large)",
        "hang": "transport failure (session deadline)",
        "rpc-error": "transport failure (peer rejected request)",
        "partial": "transport failure (incomplete record)",
        "flood": "transport failure (record budget exhausted)",
        "stale-only": "transport failure (peer disconnected)",
    }.get(case, case)
    assert "fixture: " + marker in logs, logs
    if case == "failed":
        assert "fixture diagnostic: synthetic failure" in logs
    usage = receipt["usage"]
    if case in {"completed", "failed", "stale"}:
        assert usage["requested_model"] == "local-command" and usage["requested_effort"] == "fixed"
        assert usage["reported_model"] == "fixture-model" and usage["reported_effort"] is None
        assert usage["effort_applied"] is None and usage["scope"] == "thread-total"
        assert usage["input_tokens"] == 17 and usage["output_tokens"] == 5
        assert usage["cache_read_tokens"] == 3 and usage["cache_write_tokens"] is None
        assert usage["raw"]["tokenUsage"]["last"]["inputTokens"] == 6
    else:
        assert usage is None and not report.exists()
    print(f"{case}: {receipt['process']['code']}, {receipt['outcome']}, stop confirmed", flush=True)


def main(root):
    repo = root / "repo"
    run(["git", "init", "-b", "main", repo])
    sentinel = repo / "sentinel.txt"
    sentinel.write_text("committed fixture\n")
    run(["git", "add", "sentinel.txt"], cwd=repo)
    run(["git", "-c", "user.name=Fixture", "-c", "user.email=test@example.invalid",
         "commit", "-m", "fixture"], cwd=repo)
    revision = run(["git", "rev-parse", "HEAD"], cwd=repo).decode().strip()
    sentinel.write_text("uncommitted source\n")
    args = ["serve", "--database", root / "db", "--listen", "127.0.0.1:0",
            "--repository", repo, "--revision", "main", "--guidance", "Synthetic guidance"]
    with child(args, {**USER, **RUNNER, "SHUNT_SERVER_SEED": "ab" * 32}, stdout=subprocess.PIPE) as server:
        with selectors.DefaultSelector() as ready:
            ready.register(server.stdout, selectors.EVENT_READ)
            assert ready.select(15), "server readiness timeout"
        url = server.stdout.readline().decode().strip()
        assert url.startswith("http://127.0.0.1:")
        for case, code in [("completed", 0), ("failed", 1), ("interrupted", 130), ("unsupported", 2),
                           ("drop", 70), ("stale", 0), ("stale-only", 70), ("request", 70),
                           ("wrong-id", 70), ("oversize", 70), ("hang", 70), ("rpc-error", 70),
                           ("partial", 70), ("flood", 70)]:
            attempt(case, code, root, revision, url)
    assert sentinel.read_text() == "uncommitted source\n"


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        main(Path(directory))
