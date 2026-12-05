use super::activity::stop_activity_server;
use super::blockers::{assert_no_available_work, issue_activity, run_executor};
use super::declarations::{agent_history, connect_work, install_routing_policy, register};
use super::quarantine::{post, stop};
use super::restore::restore_copy;
use super::*;
use shunt::runner_declaration::{Declaration, EnabledAgent};

fn owner(url: &str, args: &[&str]) -> Value {
    let output = command()
        .env("SHUNT_USER_KEY", USER)
        .args(["--server", url])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

const HARNESS: &str = r#"
import json, os, pathlib, subprocess, sys, time
root = pathlib.Path(sys.argv[1])
inputs = json.load(sys.stdin)
project = inputs["context"]["project_id"]
expected = {"default": "committed fixture", "ops": "ops committed fixture"}
assert pathlib.Path("fixture").read_text().strip() == expected[project]
def agent(*args):
    return json.loads(subprocess.check_output([os.environ["SHUNT_AGENT_CLI"], "agent", *args], timeout=5))
queue = agent("queue")
assert queue and [item["number"] for item in queue] == sorted(item["number"] for item in queue)
claim = agent("claim", "--candidate", json.dumps(queue[0]))
observed = agent("inspect", claim)
task = observed["task"]
record = root / task
temp = root / (task + ".tmp")
temp.write_text(json.dumps({
    "run": os.environ["SHUNT_AGENT_RUN"], "claim": claim,
    "execution": os.environ["SHUNT_AGENT_EXECUTION"], "project": project,
    "issue": observed["issue_id"], "commit": inputs["launch"]["repository"]["commit"],
}))
temp.rename(record)
if task == "ops-restart":
    deadline = time.monotonic() + 12
    while not (root / "resume").exists():
        assert time.monotonic() < deadline, "restart gate deadline"
        time.sleep(.02)
    assert agent("inspect", claim)["issue_id"] == observed["issue_id"]
agent("take", claim, "complete", "--base-version", str(observed["version"]),
      "--workflow-revision", str(observed["workflow_revision"]))
print(project + ":" + expected[project])
"#;

#[test]
fn one_local_slot_runs_two_explicit_projects_and_restores_exact_stop_hold() {
    let mut fixture = Fixture::new();
    let other = Fixture::new();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .current_dir(&other.repo)
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    git(&["checkout", "-b", "ops-work"]);
    fs::write(other.repo.join("fixture"), "ops committed fixture\n").unwrap();
    git(&["add", "fixture"]);
    git(&["commit", "-m", "ops fixture"]);
    let ops_commit = git(&["rev-parse", "ops-work"]);
    assert_ne!(ops_commit, fixture.revision);

    let harness = fixture.root.path().join("trial.py");
    fs::write(&harness, HARNESS).unwrap();
    let (server, url) = fixture.server("");
    let socket = url.strip_prefix("http://").unwrap().to_owned();
    let project = owner(&url, &["project", "show"]);
    let workflow = project["default_workflow_id"].as_str().unwrap();
    let revision = shunt::workflow::WORKFLOW_REVISION.to_string();
    owner(
        &url,
        &[
            "project",
            "create",
            "ops",
            "--name",
            "Ops",
            "--workflow-id",
            workflow,
            "--workflow-revision",
            &revision,
        ],
    );
    let state = WorkflowStateId::IMPLEMENT.as_str();
    let default_scope = format!("default/{workflow}/{state}");
    let sibling_scope = format!("ops/{workflow}/{state}");
    let declaration = serde_json::to_value(
        Declaration::local_command().with_enabled_agents(Some(
            [&default_scope, &sibling_scope]
                .into_iter()
                .map(|scope| scope.parse::<EnabledAgent>().unwrap())
                .collect(),
        )),
    )
    .unwrap();
    let create = |url: &str, project, task| {
        owner(
            url,
            &["--project", project, "issue", "create", "--task", task],
        )["issue_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let sibling = create(&url, "ops", "ops-restart");
    let actor = create(&url, "ops", "actor-observation");
    install_routing_policy(
        &url,
        r#"package shunt.routing
destination := {"kind":"agent"} if input.issue.task != "actor-observation"
destination := {"kind":"any_actor"} if input.issue.task == "actor-observation"
"#,
    );
    assert_no_available_work(&url);
    let connect = |url: &str| {
        BufReader::new(
            connect_work(url, RUNNER, &declaration, WAIT)
                .error_for_status()
                .unwrap(),
        )
    };
    let mut pending_stream = connect(&url);
    let available = frame(&mut pending_stream);
    assert_eq!(available["project_id"], "ops");
    let pending: Value = register(&url, Uuid::new_v4(), &available)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let pending_run = pending["run_id"].as_str().unwrap();
    let pending_key = pending["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    assert_eq!(
        owner(&url, &["--project", "ops", "project", "show"])["agent_pickup_supported"],
        true
    );
    let refused = |message: &str, hold_reason: &str| {
        let rejected = post(
            &format!("{url}/v1/runs/{pending_run}/start"),
            pending_key,
            json!({"execution_id": execution}),
        );
        assert_eq!(rejected.status(), 409);
        assert_eq!(rejected.text().unwrap(), message);
        let issue = cli(&url, &["show", "ops/1"]);
        assert_eq!(issue["status"], "repository_unavailable");
        assert_eq!(issue["hold_reason"], hold_reason);
        let record = agent_history(&url, pending_run);
        assert_eq!(record["project_id"], "ops");
        assert_eq!(record["phase"], "assigned");
        for key in ["admitted_at", "repository", "repository_context"] {
            assert!(record[key].is_null(), "{key}");
        }
    };
    refused(
        "launch requires one project-scoped local repository with an explicit reference",
        "repository_declaration_required",
    );
    let item = Uuid::new_v4();
    let set_repo = |base, reference| {
        let response = http().put(format!("{url}/v1/projects/ops/context/items/{item}"))
            .bearer_auth(USER).json(&json!({"base_revision":base,"item":{
                "scope":{"scope":"project","project_id":"ops"},"position":0,"name":"ops-repo",
                "payload":{"kind":"repository","source":other.repo,"reference":reference,"checkout_dir":"ops"}
            }})).send().unwrap();
        let status = response.status();
        let body = response.text().unwrap();
        assert!(status.is_success(), "{status}: {body}");
        serde_json::from_str::<Value>(&body).unwrap()
    };
    set_repo(0, "unresolvable-fixture-ref");
    refused(
        "declared local repository or reference is unavailable",
        "repository_unavailable",
    );
    let repo = set_repo(1, "ops-work");
    assert!(cli(&url, &["show", "ops/1"])["hold_reason"].is_null());
    post(
        &format!("{url}/v1/agents/{pending_run}/cancel"),
        USER,
        Value::Null,
    )
    .error_for_status()
    .unwrap();

    drop(pending_stream);
    // The sibling route is now published. An omitted declaration still
    // cannot receive or register a fresh sibling offer.
    assert_no_available_work(&url);
    let implicit = declarations::availability_stream(&url, WAIT);
    let mut forged = available;
    forged["generation"] = json!(declarations::generation(implicit.get_ref()));
    assert_eq!(register(&url, Uuid::new_v4(), &forged).status(), 409);
    drop(implicit);
    let default = create(&url, "default", "default-complete");
    let default_later = create(&url, "default", "default-fifo");
    wait_until(|| {
        [&default, &default_later]
            .into_iter()
            .all(|issue| cli(&url, &["show", issue])["hold_reason"].is_null())
    });
    // Reuse the old sibling tuple under the current generation after its
    // canceled reservation has rotated priority back to default.
    let mut probe = connect(&url);
    let offer = frame(&mut probe);
    assert_eq!(offer["project_id"], "default");
    forged["generation"] = offer["generation"].clone();
    let stale = register(&url, Uuid::new_v4(), &forged);
    assert_eq!(stale.status(), 409);
    assert_eq!(
        stale.text().unwrap(),
        "another project now has the next pickup offer"
    );
    assert_eq!(frame(&mut probe)["project_id"], "default");
    drop(probe);
    let runner = Process(
        runner_command(&url)
            .args([
                "--enable-agent",
                &default_scope,
                "--enable-agent",
                &sibling_scope,
                "--",
                "/usr/bin/python3",
            ])
            .arg(&harness)
            .arg(fixture.root.path())
            .spawn()
            .unwrap(),
    );
    let stamp = |task| -> Value {
        let path = fixture.root.path().join(task);
        wait_until(|| path.exists());
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    };
    let read_run = |value: &Value| value["run"].as_str().unwrap().to_owned();
    let default_stamp = stamp("default-complete");
    let sibling_stamp = stamp("ops-restart");
    assert!(
        !fixture.root.path().join("default-fifo").exists(),
        "sibling was bypassed by default backlog"
    );
    assert_eq!(default_stamp["issue"], default);
    assert_eq!(default_stamp["project"], "default");
    assert_eq!(default_stamp["commit"], fixture.revision);
    assert_eq!(sibling_stamp["issue"], sibling);
    assert_eq!(sibling_stamp["project"], "ops");
    assert_eq!(sibling_stamp["commit"], ops_commit);
    let default_run = read_run(&default_stamp);
    let sibling_run = read_run(&sibling_stamp);
    assert!(
        !agent_history(&url, &default_run)["stop_pending"]
            .as_bool()
            .unwrap()
    );
    let active = agent_history(&url, &sibling_run);
    assert_eq!(active["claims"][0]["id"], sibling_stamp["claim"]);
    assert!(active["claims"][0]["outcome"].is_null());
    assert_eq!(
        active["repository_context"]["source"]["item_id"],
        repo["item_id"]
    );
    assert_eq!(
        active["repository_context"]["source"]["revision"],
        repo["revision"]
    );
    stop_activity_server(server);
    let (server, url) = fixture.server_at("", &socket);
    assert_eq!(agent_history(&url, &sibling_run), active);
    fs::write(fixture.root.path().join("resume"), "").unwrap();
    wait_until(|| agent_history(&url, &sibling_run)["stop_pending"] == false);
    let settled = agent_history(&url, &sibling_run);
    assert_eq!(settled["claims"][0]["id"], sibling_stamp["claim"]);
    assert_eq!(settled["claims"][0]["outcome"], "transitioned");
    assert_eq!(settled["settlement"]["process"]["revision"], ops_commit);
    let default_later_stamp = stamp("default-fifo");
    let default_later_run = read_run(&default_later_stamp);
    assert_eq!(default_later_stamp["issue"], default_later);
    wait_until(|| agent_history(&url, &default_later_run)["stop_pending"] == false);
    drop(runner);

    // Run a real executor with the same runner identity, then deliberately
    // retain its stop acknowledgement until the restored server is online.
    let barrier_issue = create(&url, "ops", "ops-barrier");
    let mut stream = connect(&url);
    let offer = frame(&mut stream);
    assert_eq!(offer["project_id"], "ops");
    let barrier: Value = register(&url, Uuid::new_v4(), &offer)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let barrier_run = barrier["run_id"].as_str().unwrap();
    let mut executor = run_executor(
        &url,
        &barrier,
        r#"exec /usr/bin/python3 "$1" "$2""#,
        &[&harness, fixture.root.path()],
    );
    let exact = executor.execution_id();
    assert!(executor.wait_for_exit().success());
    assert_eq!(stamp("ops-barrier")["issue"], barrier_issue);
    let barrier_history = agent_history(&url, barrier_run);
    assert_eq!(barrier_history["project_id"], "ops");
    assert_eq!(barrier_history["claims"][0]["outcome"], "transitioned");
    assert_eq!(barrier_history["stop_pending"], true);
    let next_default = create(&url, "default", "after-stop");
    wait_until(|| {
        issue_activity(&url, &next_default, 0)
            .iter()
            .any(|event| event["kind"] == "route_entered")
    });
    let mut default_offer = offer;
    default_offer["project_id"] = json!("default");
    let refused_pickup = register(&url, Uuid::new_v4(), &default_offer);
    assert_eq!(refused_pickup.status(), 409);
    assert!(
        refused_pickup
            .text()
            .unwrap()
            .contains("runner slot is occupied")
    );
    assert_no_available_work(&url);
    drop(stream);
    let restored = restore_copy(&fixture, server);
    assert!(
        command()
            .args(["backup", "verify"])
            .arg(fixture.root.path().join("bundle"))
            .status()
            .unwrap()
            .success()
    );
    fixture.db = restored.join("shunt.sqlite");
    let (server, url) = fixture.server("");
    assert_eq!(agent_history(&url, &sibling_run), settled);
    assert_eq!(agent_history(&url, barrier_run), barrier_history);
    stop(&url, barrier_run, &Uuid::new_v4().to_string());
    assert_eq!(agent_history(&url, barrier_run)["stop_pending"], true);
    assert_no_available_work(&url);
    stop(&url, barrier_run, &exact);
    assert_eq!(agent_history(&url, barrier_run)["stop_pending"], false);
    assert_no_available_work(&url);
    let manifest: Value =
        serde_json::from_slice(&fs::read(restored.join("restore-manifest.json")).unwrap()).unwrap();
    post(
        &format!("{url}/v1/restore"),
        USER,
        json!({
            "restore_id":manifest["restore"]["restore_id"], "original_fenced":true
        }),
    )
    .error_for_status()
    .unwrap();
    let mut stream = connect(&url);
    assert_eq!(frame(&mut stream)["project_id"], "default");
    drop(stream);
    stop_activity_server(server);

    let db = Connection::open(&fixture.db).unwrap();
    let lifecycle = |run: &str| {
        db.prepare("SELECT kind FROM activity WHERE run_id=? AND kind IN
            ('agent_registered','agent_started','issue_claimed','run_finished','local_stop_verified','agent_cancelled')
            ORDER BY sequence").unwrap().query_map([run], |row| row.get::<_,String>(0))
            .unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap()
    };
    for run in [&default_run, &sibling_run, &default_later_run, barrier_run] {
        assert_eq!(
            lifecycle(run),
            [
                "agent_registered",
                "agent_started",
                "issue_claimed",
                "run_finished",
                "local_stop_verified"
            ]
        );
    }
    assert_eq!(
        lifecycle(pending_run),
        ["agent_registered", "agent_cancelled"]
    );
    let actor_activity: i64 = db
        .query_row(
            "SELECT count(*) FROM activity WHERE issue_id=? AND route_actor IS NOT NULL",
            [&actor],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(actor_activity, 0);
    let held: (String, Option<String>) = db
        .query_row(
            "SELECT outcome,target FROM agent_routes WHERE issue_id=? AND project_id='ops'",
            [&actor],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(held, ("actor_pickup_unsupported".into(), None));
    let default_stopped_before_sibling: bool = db.query_row(
        "SELECT stopped.sequence < registered.sequence FROM activity stopped, activity registered
         WHERE stopped.kind='local_stop_verified' AND stopped.run_id=?1
           AND registered.kind='agent_registered' AND registered.run_id=?2",
        [&default_run, &sibling_run],
        |row| row.get(0),
    ).unwrap();
    assert!(default_stopped_before_sibling);
    let sibling_stopped_before_next_default: bool = db.query_row(
        "SELECT stopped.sequence < registered.sequence FROM activity stopped, activity registered
         WHERE stopped.kind='local_stop_verified' AND stopped.run_id=?1
           AND registered.kind='agent_registered' AND registered.run_id=?2",
        [&sibling_run, &default_later_run],
        |row| row.get(0),
    ).unwrap();
    assert!(sibling_stopped_before_next_default);
}
