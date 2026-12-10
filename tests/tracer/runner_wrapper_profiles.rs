use super::deployment::{NamedInstance, success};
use super::*;
use rustix::process::{Pid, Signal, kill_process_group};
use std::os::unix::process::CommandExt;

struct Daemon(Process);

impl Drop for Daemon {
    fn drop(&mut self) {
        // The unreaped child pins the dedicated group even in a failed test.
        let _ = kill_process_group(Pid::from_child(&self.0.0), Signal::KILL);
    }
}

const WRAPPER: &str = r#"
import json, os, pathlib, sys
record, *command = sys.argv[1:]
assert command[1:3] == ["execute", "--"]
assert command[-1] == "wrapped profile argument"
assert os.environ["SHUNT_API_KEY"].startswith("sk-shr-")
assert "SHUNT_FIXTURE_PARENT_SECRET" not in os.environ
assert os.environ["HTTP_PROXY"] == "http://127.0.0.1:9"
assert os.environ["https_proxy"] == "http://127.0.0.1:9"
assert os.environ["NO_PROXY"] == "127.0.0.1"
assert all("sk-sh" not in arg for arg in command)
payload = sys.stdin.buffer.read()
assert "run_key" not in json.loads(payload)
assert b"sk-sh" not in payload
# Model the executor-side filesystem becoming available after runner startup.
pathlib.Path(os.environ["SHUNT_EXECUTOR_WORKSPACE_PARENT"]).mkdir(exist_ok=True)
target = pathlib.Path(record)
temp = target.with_suffix(".tmp")
temp.write_text(json.dumps({k: os.environ[k] for k in (
    "SHUNT_PROJECT", "SHUNT_WORKFLOW", "SHUNT_STATE"
)}))
temp.rename(target)
# Keep the exact private control stdout and restore the non-secret stdin.
read, write = os.pipe()
with os.fdopen(write, "wb") as handoff:
    handoff.write(payload)
os.dup2(read, 0)
os.close(read)
os.environ["HOME"] = "/fixture-container/home"
os.environ["FIXTURE_CONTAINER_SETTING"] = "set by wrapper"
key_path = target.with_suffix(".run-key")
with os.fdopen(os.open(key_path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as key_file:
    key_file.write(os.environ.pop("SHUNT_API_KEY"))
os.environ["SHUNT_API_KEY_FILE"] = str(key_path)
os.execv(command[0], command)
"#;

const HARNESS: &str = r#"
import json, os, pathlib, sys, time
record, gate, marker = sys.argv[1:]
inputs = json.load(sys.stdin)
assert "run_key" not in inputs
assert os.environ["SHUNT_API_KEY"].startswith("sk-shr-")
assert "SHUNT_FIXTURE_PARENT_SECRET" not in os.environ
assert os.environ["HTTP_PROXY"] == "http://127.0.0.1:9"
assert os.environ["https_proxy"] == "http://127.0.0.1:9"
assert os.environ["NO_PROXY"] == "127.0.0.1"
assert "SHUNT_API_KEY_FILE" not in os.environ
if marker == "wrapped profile argument":
    assert os.environ["HOME"] == "/fixture-container/home"
    assert os.environ["FIXTURE_CONTAINER_SETTING"] == "set by wrapper"
    assert pathlib.Path.cwd().parent == pathlib.Path(os.environ["SHUNT_EXECUTOR_WORKSPACE_PARENT"])
else:
    assert "HOME" not in os.environ
    assert "FIXTURE_CONTAINER_SETTING" not in os.environ
target = pathlib.Path(record)
temp = target.with_suffix(".tmp")
temp.write_text(json.dumps({
    "run": os.environ["SHUNT_AGENT_RUN"],
    "project": inputs["context"]["project_id"],
    "marker": marker,
    "workspace": str(pathlib.Path.cwd()),
}))
temp.rename(target)
deadline = time.monotonic() + 50
while not pathlib.Path(gate).exists():
    assert time.monotonic() < deadline
    time.sleep(.02)
"#;

#[test]
fn one_config_launches_distinct_profiles_and_cancels_only_the_wrapped_run() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.set_policy(
        1,
        "package shunt.routing\ndestination := {\"kind\":\"agent\",\"pairs\":[{\"model\":\"local-command\",\"effort\":\"fixed\"}]}",
    );
    let key = root.path().join("runner.key");
    let runner = success(
        instance
            .cli()
            .args(["runner", "register", "Fixture daemon", "--key-file"])
            .arg(&key),
    );
    let primary = |args: &[&str]| {
        success(
            instance
                .cli()
                .env("SHUNT_PROJECT", "work/default")
                .args(args),
        )
    };
    let secondary =
        |args: &[&str]| success(instance.cli().env("SHUNT_PROJECT", "work/ops").args(args));
    let settings = primary(&["project", "show"]);
    let workflow = settings["default_workflow_id"].as_str().unwrap();
    let rev = shunt::workflow::WORKFLOW_REVISION.to_string();
    let state = WorkflowStateId::IMPLEMENT.as_str();
    primary(&[
        "project",
        "create",
        "work/ops",
        "--name",
        "Ops",
        "--workflow-id",
        workflow,
        "--workflow-revision",
        &rev,
    ]);
    let mut graph = success(instance.instance_cli().args(["workflow", "show", workflow]));
    graph["name"] = json!("Fixture workflow");
    graph["states"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|candidate| candidate["id"] == state)
        .unwrap()["name"] = json!("Fixture state");
    let graph: Value = http()
        .put(format!("{}/v1/workflows/{workflow}", instance.url))
        .bearer_auth(&instance.owner)
        .json(&graph)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let state_name = &graph["states"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == state)
        .unwrap()["name"];

    let wrapper = root.path().join("wrapper fixture.py");
    let harness = root.path().join("harness fixture.py");
    fs::write(&wrapper, WRAPPER).unwrap();
    fs::write(&harness, HARNESS).unwrap();
    let wrapped_env = root.path().join("wrapper-env.json");
    let wrapped = root.path().join("wrapped.json");
    let regular = root.path().join("regular.json");
    let gate = root.path().join("release");
    let config = root.path().join("runner.toml");
    let workspace_parent = root
        .path()
        .canonicalize()
        .unwrap()
        .join("fixture workspaces");
    assert!(!workspace_parent.exists());
    let quoted = |path: &Path| serde_json::to_string(path.to_str().unwrap()).unwrap();
    fs::write(
        &config,
        format!(
            r#"
[server]
url = "{}"
[runner]
key_file = "runner.key"
slots = 2
workspace_parent = "~/fixture workspaces"
[profiles.wrapped]
slots = 1
harness = "wrapped-test"
enabled_agents = ["work/default"]
models = [{{ model = "local-command", effort = "fixed" }}]
executor = ["/usr/bin/python3", {}, {}, {}, "execute", "--"]
command = ["/usr/bin/python3", {}, {}, {}, "wrapped profile argument"]
[profiles.regular]
slots = 1
harness = "regular-test"
enabled_agents = ["work/ops"]
models = [{{ model = "local-command", effort = "fixed" }}]
command = ["/usr/bin/python3", {}, {}, {}, "regular profile argument"]
"#,
            instance.origin,
            quoted(&wrapper),
            quoted(&wrapped_env),
            quoted(Path::new(env!("CARGO_BIN_EXE_shunt"))),
            quoted(&harness),
            quoted(&wrapped),
            quoted(&gate),
            quoted(&harness),
            quoted(&regular),
            quoted(&gate)
        ),
    )
    .unwrap();

    primary(&["issue", "create", "--title", "Wrapped work"]);
    let stdout = root.path().join("runner.stdout");
    let daemon = Daemon(Process(
        command()
            .process_group(0)
            .stdout(fs::File::create(&stdout).unwrap())
            .env("HOME", root.path())
            .env("SHUNT_PROJECT", "incorrect/project")
            .env("SHUNT_WORKFLOW", "incorrect workflow")
            .env("SHUNT_STATE", "incorrect state")
            .env("SHUNT_FIXTURE_PARENT_SECRET", "unused synthetic secret")
            .env("HTTP_PROXY", "http://127.0.0.1:9")
            .env("https_proxy", "http://127.0.0.1:9")
            .env("NO_PROXY", "127.0.0.1")
            .args(["runner", "--config"])
            .arg(&config)
            .spawn()
            .unwrap(),
    ));
    wait_until_named("wrapped profile's launch record", || wrapped.is_file());
    secondary(&["issue", "create", "--title", "Regular work"]);
    wait_until_named("both profiles' launch records", || {
        wrapped.is_file() && regular.is_file()
    });
    let read = |path: &Path| serde_json::from_slice::<Value>(&fs::read(path).unwrap()).unwrap();
    let w = read(&wrapped);
    let r = read(&regular);
    let w_run = w["run"].as_str().unwrap();
    let r_run = r["run"].as_str().unwrap();
    assert_ne!(w_run, r_run);
    let w_workspace = Path::new(w["workspace"].as_str().unwrap());
    let r_workspace = Path::new(r["workspace"].as_str().unwrap());
    assert_ne!(w_workspace, r_workspace);
    assert_eq!(w_workspace.parent(), Some(workspace_parent.as_path()));
    assert_eq!(r_workspace.parent(), Some(workspace_parent.as_path()));
    assert_eq!(w["project"], "default");
    assert_eq!(r["project"], "ops");
    assert_eq!(w["marker"], "wrapped profile argument");
    assert_eq!(r["marker"], "regular profile argument");
    assert_eq!(
        read(&wrapped_env),
        json!({
            "SHUNT_PROJECT":"work/default", "SHUNT_WORKFLOW":graph["name"], "SHUNT_STATE":state_name,
        })
    );
    for (run, profile, harness) in [
        (w_run, "wrapped", "wrapped-test"),
        (r_run, "regular", "regular-test"),
    ] {
        let history = instance.history(run);
        assert_eq!(history["runner"], runner["id"]);
        assert_eq!(history["profile"], profile);
        assert_eq!(history["harness"], harness);
        assert_eq!(history["phase"], "running");
    }
    primary(&["project", "pause", "--base-revision", "1"]);
    secondary(&["project", "pause", "--base-revision", "1"]);
    let cancel = instance
        .instance_cli()
        .args(["agent", "cancel", w_run])
        .output()
        .unwrap();
    assert!(
        cancel.status.success(),
        "{}",
        String::from_utf8_lossy(&cancel.stderr)
    );
    assert!(cancel.stdout.is_empty());
    // Cancellation reaches the local supervisor on its next 20-second heartbeat.
    let deadline = Instant::now() + Duration::from_secs(35);
    loop {
        let history = instance.history(w_run);
        assert_eq!(history["recovery"], "cancelled");
        if history["phase"] == "settled" && history["stop_pending"] == false {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "wrapped process stop was not verified"
        );
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(instance.history(r_run)["phase"], "running");
    fs::write(&gate, "").unwrap();
    wait_until_named("regular process stop", || {
        let history = instance.history(r_run);
        history["phase"] == "settled" && history["stop_pending"] == false
    });
    assert!(!r_workspace.exists());
    let records = || {
        let activity = fs::read_to_string(&stdout).unwrap();
        activity
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect::<Vec<_>>()
    };
    wait_until_named("both runner lifecycle outcomes", || {
        [w_run, r_run].iter().all(|run| {
            records()
                .iter()
                .any(|r| r["event"] == "run_ended" && r["run_id"] == *run)
        })
    });
    let activity = fs::read_to_string(&stdout).unwrap();
    assert!(!activity.contains("sk-sh"));
    assert!(!activity.contains("wrapped profile argument"));
    let records = activity
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(records[0]["event"], "runner_started");
    assert_eq!(records[0]["slots"], 2);
    for (run, profile, outcome) in [
        (w_run, "wrapped", "server_requested"),
        (r_run, "regular", "executor_acknowledged"),
    ] {
        let own = records
            .iter()
            .filter(|r| r["run_id"] == run)
            .collect::<Vec<_>>();
        assert_eq!(own[0]["event"], "run_assigned");
        assert_eq!(own[0]["profile"], profile);
        assert_eq!(own[1]["event"], "execution_announced");
        assert_eq!(own.last().unwrap()["event"], "run_ended");
        assert_eq!(own.last().unwrap()["outcome"], outcome);
    }
    drop(daemon);
    drop(server);
}
