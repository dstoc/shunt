"""Run the test peer through Shunt's real server, runner, executor, and inspection CLI."""
import contextlib
import ctypes
import json
import os
from pathlib import Path
import selectors
import signal
import subprocess
import sys
import tempfile
import time
import urllib.request
import uuid


BIN = Path(sys.argv[1]).resolve()
DRIVER = Path(sys.argv[2]).resolve()
ENV = {"PATH": "/usr/bin:/bin"}
INSTANCE = "work"
PROJECT = "default"
PROJECT_REF = f"{INSTANCE}/{PROJECT}"
SEED = "ab" * 32
RUNNER = "sk-shn-" + "67" * 32


def run(args, credentials=None, **kwargs):
    return subprocess.run(args, env={**ENV, **(credentials or {})}, capture_output=True,
                          timeout=15, check=True, **kwargs).stdout


@contextlib.contextmanager
def child(args, credentials, **kwargs):
    proc = subprocess.Popen([BIN, *args], env={**ENV, **credentials}, start_new_session=True, **kwargs)
    try:
        yield proc
    finally:
        # The unreaped leader owns this private group. Shunt and the fixed
        # peer inherit it for every descendant in this rehearsal.
        os.killpg(proc.pid, signal.SIGKILL)
        proc.wait(timeout=5)


@contextlib.contextmanager
def owned_children():
    # The executor can outlive its runner. Adopt each orphan in this
    # single-threaded harness so waitpid can prove the tree is gone.
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.prctl(36, 1, 0, 0, 0) != 0:  # Linux PR_SET_CHILD_SUBREAPER
        raise OSError(ctypes.get_errno(), "enable fixture child subreaper")
    try:
        yield
    finally:
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            try:
                pid, _ = os.waitpid(-1, os.WNOHANG)
            except ChildProcessError:
                break  # All direct and adopted children have been reaped.
            if pid:
                continue
            time.sleep(.01)
        else:
            raise TimeoutError("failed to reap the fixture's process tree")


class InjectedFailure(AssertionError):
    pass


class Deployment:
    def __init__(self, origin, owner):
        self.origin = origin
        self.instance = f"{origin}/instances/{INSTANCE}"
        self.owner = owner

    def owner_cli(self, *args):
        return json.loads(run([BIN, *args], {"SHUNT_SERVER": self.origin, "SHUNT_API_KEY": self.owner}))

    def request(self, url, method, body=None):
        request = urllib.request.Request(
            url, method=method,
            data=json.dumps(body).encode() if body is not None else None,
            headers={"Authorization": "Bearer " + self.owner, "Content-Type": "application/json"},
        )
        with urllib.request.urlopen(request, timeout=5) as response:
            return json.load(response)

    def policy(self, revision, source):
        self.request(f"{self.instance}/v1/policy", "PUT",
                     {"base_revision": revision, "source": source})

    def context(self, name, position, payload):
        self.request(f"{self.instance}/v1/projects/{PROJECT}/context/items/{uuid.uuid4()}", "PUT",
                     {"base_revision": 0, "item": {
                         "scope": {"scope": "project", "project_id": PROJECT},
                         "name": name, "position": position, "payload": payload,
                     }})

    def runner_scope(self):
        pickup = self.owner_cli("--project", PROJECT_REF, "project", "show")
        workflow = pickup["default_workflow_id"]
        graph = self.owner_cli("--instance", INSTANCE, "workflow", "definition", "show", workflow)
        return f"{PROJECT_REF}/{workflow}/{graph['initial_state_id']}"


def attempt(case, code, root, revision, deployment, scope, policy_revision):
    ready = root / (case + ".ready")
    issue = deployment.owner_cli("--project", PROJECT_REF, "issue", "create", "--title",
                                 "No-op protocol rehearsal.")["issue_id"]
    source = f'package shunt.routing\ndestination := {{"kind":"agent"}} if {{ input.issue.id == "{issue}" }}'
    deployment.policy(policy_revision, source)
    args = ["runner", "--enable-agent", scope, "--", DRIVER, "--fixture-command", case, ready, issue]
    registered = ready.with_suffix(".agent")
    run_id = None
    with child(args, {"SHUNT_SERVER": deployment.origin, "SHUNT_API_KEY": RUNNER}) as runner:
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            assert os.waitid(os.P_PID, runner.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT) is None
            if case == "early-assertion" and ready.exists():
                raise InjectedFailure("synthetic peer reached the live turn")
            if run_id is None and registered.exists():
                run_id = registered.read_text()
                deployment.policy(policy_revision + 1, "")
                ready.with_suffix(".go").touch()
            if run_id is not None:
                attempt = deployment.owner_cli("--instance", INSTANCE, "agent", "history", run_id)
                if attempt["settlement"] is not None and not attempt["stop_pending"]:
                    break
            time.sleep(.05)
        else:
            raise TimeoutError(f"{case}: run did not settle and release its reservation")
    assert len(attempt["claims"]) == 1
    assert attempt["claims"][0]["issue_id"] == issue and attempt["claims"][0]["outcome"] == "stalled"
    receipt = attempt["settlement"]
    logs = "".join(chunk["text"] for chunk in attempt["logs"])
    assert receipt["process"] == {"status": "exited", "code": code, "checkouts": [{"checkout_dir": "source", "commit": revision}]}, logs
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
        assert usage is None
    print(f"{case}: {receipt['process']['code']}, {receipt['outcome']}, stop confirmed", flush=True)


def main(root, early_failure=False):
    repo = root / "repo"
    run(["git", "init", "-b", "main", repo])
    sentinel = repo / "sentinel.txt"
    sentinel.write_text("committed fixture\n")
    run(["git", "add", "sentinel.txt"], cwd=repo)
    run(["git", "-c", "user.name=Fixture", "-c", "user.email=test@example.invalid",
         "commit", "-m", "fixture"], cwd=repo)
    revision = run(["git", "rev-parse", "HEAD"], cwd=repo).decode().strip()
    sentinel.write_text("uncommitted source\n")
    directory = root / "deployment"
    directory.mkdir(mode=0o700)
    key_path = root / "owner.key"
    owner = json.loads(run([BIN, "member", "key", "--key-file", key_path]))
    run([BIN, "instance", "init", "--deployment", directory, "--user", "operator",
         "--fingerprint", owner["fingerprint"], "--initial-instance", INSTANCE], {"SHUNT_SERVER_SEED": SEED})
    args = ["serve", "--deployment", directory, "--listen", "127.0.0.1:0"]
    with child(args, {"SHUNT_SERVER_SEED": SEED}, stdout=subprocess.PIPE) as server:
        with selectors.DefaultSelector() as ready:
            ready.register(server.stdout, selectors.EVENT_READ)
            deadline = time.monotonic() + 15
            address = bytearray()
            while not address.endswith(b"\n"):
                assert ready.select(max(0, deadline - time.monotonic())), "server readiness timeout"
                chunk = os.read(server.stdout.fileno(), 128)
                assert chunk and len(address) + len(chunk) <= 128, "invalid server address"
                address.extend(chunk)
        url = address.decode().strip()
        assert url.startswith("http://127.0.0.1:")
        deployment = Deployment(url, key_path.read_text().strip())
        deployment.request(f"{url}/v1/runners", "POST", {"name": "rehearsal runner", "bearer": RUNNER})
        deployment.context("fixture", 0, {
            "kind": "repository", "source": str(repo), "reference": revision, "checkout_dir": "source",
        })
        deployment.context("guidance", 1, {"kind": "prompt", "body": "Synthetic guidance"})
        scope = deployment.runner_scope()
        if early_failure:
            attempt("early-assertion", 70, root, revision, deployment, scope, 1)
            raise AssertionError("missed the live peer")
        policy_revision = 1
        for case, code in [("completed", 0), ("failed", 1), ("interrupted", 130), ("unsupported", 2),
                           ("drop", 70), ("stale", 0), ("stale-only", 70), ("request", 70),
                           ("wrong-id", 70), ("oversize", 70), ("hang", 70), ("rpc-error", 70),
                           ("partial", 70), ("flood", 70)]:
            attempt(case, code, root, revision, deployment, scope, policy_revision)
            policy_revision += 2
    assert sentinel.read_text() == "uncommitted source\n"


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        try:
            with owned_children():
                main(Path(directory), early_failure=True)
        except InjectedFailure:
            try:
                os.waitpid(-1, os.WNOHANG)
            except ChildProcessError:
                print("early assertion: fixture process tree reaped", flush=True)
            else:
                raise AssertionError("fixture child survived or was left unreaped")
        else:
            raise AssertionError("early failure injection did not run")
    with tempfile.TemporaryDirectory() as directory, owned_children():
        main(Path(directory))
