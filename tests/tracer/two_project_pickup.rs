use super::activity::stop_activity_server;
use super::blockers::{assert_no_available_work, assert_no_offer, issue_activity, run_executor};
use super::declarations::{agent_history, connect_work, install_routing_policy, register};
use super::quarantine::{post, stop};
use super::restore::restore_copy;
use super::*;
use shunt::runner_declaration::{Declaration, EnabledAgent};

fn owner(url: &str, args: &[&str]) -> Value {
    let output = command()
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", url)
        .env("SHUNT_PROJECT", "default")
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
assert (pathlib.Path(inputs["launch"]["repositories"][0]["checkout_dir"]) / "fixture").read_text().strip() == expected[project]
def agent(*args):
    return json.loads(subprocess.check_output([os.environ["SHUNT_AGENT_CLI"], "issue", *args], timeout=5))
queue = agent("queue")
assert queue and [item["number"] for item in queue] == sorted(item["number"] for item in queue)
claim = agent("claim", "--candidate", json.dumps(queue[0]))
observed = agent("actions", queue[0]["issue"])
task = observed["task"]
record = root / task
temp = root / (task + ".tmp")
temp.write_text(json.dumps({
    "run": os.environ["SHUNT_AGENT_RUN"], "claim": claim,
    "execution": os.environ["SHUNT_AGENT_EXECUTION"], "project": project,
    "issue": observed["issue_id"], "commit": inputs["launch"]["repositories"][0]["repository"]["commit"],
    "workflow_revision": observed["workflow_revision"], "actions": observed["available_actions"],
}))
temp.rename(record)
if task == "ops-restart":
    deadline = time.monotonic() + 12
    while not (root / "resume").exists():
        assert time.monotonic() < deadline, "restart gate deadline"
        time.sleep(.02)
    assert agent("actions", queue[0]["issue"])["issue_id"] == observed["issue_id"]
assert "deliver" in observed["available_actions"] and "complete" not in observed["available_actions"]
agent("transition", queue[0]["issue"], "deliver", "--base-version", str(observed["version"]),
      "--workflow-revision", str(observed["workflow_revision"]))
pathlib.Path(os.environ["SHUNT_USAGE_FILE"]).write_text(json.dumps({"input_tokens": 17, "fixture_project": project}))
print(project + ":" + expected[project])
"#;

fn allow_sibling_fixed_pair(url: &str) {
    let project = owner(url, &["--project", "ops", "project", "show"]);
    let project_id = project["project_id"].as_str().unwrap();
    let workflow = project["default_workflow_id"].as_str().unwrap();
    let definition = owner(url, &["workflow", "definition", "show", workflow]);
    let state = definition["initial_state_id"].as_str().unwrap();
    assert_eq!(state, WorkflowStateId::IMPLEMENT.as_str());
    let path = format!("{url}/v1/projects/{project_id}/states/{state}/agent-pairs");
    let view: Value = http()
        .get(&path)
        .bearer_auth(USER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(view, json!({"revision":0,"pairs":null}));
    let response: Value = http()
        .put(&path)
        .bearer_auth(USER)
        .json(&json!({"base_revision":0,"pairs":[shunt::protocol::FIXED_CHOICE]}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(
        response,
        json!({"revision":1,"pairs":[shunt::protocol::FIXED_CHOICE]})
    );
}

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
    allow_sibling_fixed_pair(&url);
    let state = WorkflowStateId::IMPLEMENT.as_str();
    let primary_context = Uuid::new_v4();
    http().put(format!("{url}/v1/projects/default/context/items/{primary_context}"))
        .bearer_auth(USER)
        .json(&json!({"base_revision":0,"item":{
            "scope":{"scope":"project","project_id":"default"},"position":0,"name":"primary-repo",
            "payload":{"kind":"repository","source":fixture.repo,"reference":"main","checkout_dir":"primary"}
        }})).send().unwrap().error_for_status().unwrap();
    assert_eq!(
        owner(&url, &["project", "agent-pairs", state]),
        json!({"revision":1,"pairs":[shunt::protocol::FIXED_CHOICE]})
    );
    let workflow_path = format!("{url}/v1/workflows/{workflow}");
    let mut graph = owner(&url, &["workflow", "definition", "show", workflow]);
    graph["transitions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|edge| edge["action"] == "complete")
        .unwrap()["action"] = json!("deliver");
    let edited: Value = http()
        .put(&workflow_path)
        .bearer_auth(USER)
        .json(&graph)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_ne!(edited["revision"], graph["revision"]);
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
            &["--project", project, "issue", "create", "--title", task],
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
    set_repo(0, Value::Null);
    assert_no_available_work(&url);
    let connect = |url: &str| {
        BufReader::new(
            connect_work(url, RUNNER, &declaration, WAIT)
                .error_for_status()
                .unwrap(),
        )
    };
    let explicit_no_work = |url: &str| {
        assert_no_offer(BufReader::new(
            connect_work(url, RUNNER, &declaration, Duration::from_millis(250))
                .error_for_status()
                .unwrap(),
        ));
    };
    explicit_no_work(&url);
    let default = create(&url, "default", "default-complete");
    let default_later = create(&url, "default", "default-fifo");
    let mut pending_stream = connect(&url);
    let default_offer = frame(&mut pending_stream);
    assert_eq!(default_offer["project_id"], "default");
    let mut forged = default_offer.clone();
    forged["project_id"] = json!("ops");
    let denied = register(&url, Uuid::new_v4(), &forged);
    assert_eq!(denied.status(), 409);
    assert_eq!(
        denied.text().unwrap(),
        "launch repositories require absolute local paths and explicit references"
    );

    assert_eq!(frame(&mut pending_stream)["project_id"], "default");
    // Isolate the sibling attempt. Only its metadata changes after reservation.
    owner(&url, &["project", "pause", "--base-revision", "1"]);
    drop(pending_stream);
    set_repo(1, json!("ops-work"));
    let mut pending_stream = connect(&url);
    let available = frame(&mut pending_stream);
    assert_eq!(available["project_id"], "ops");
    let pending_request = Uuid::new_v4();
    let pending: Value = register(&url, pending_request, &available)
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
        assert!(record["admitted_at"].is_null());
        assert_eq!(record["repositories"], json!([]));
    };
    set_repo(2, Value::Null);
    assert_eq!(
        register(&url, pending_request, &available)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        pending
    );
    refused(
        "launch repositories require absolute local paths and explicit references",
        "repository_declaration_invalid",
    );
    set_repo(3, json!("unresolvable-fixture-ref"));
    refused(
        "declared local repository or reference is unavailable",
        "repository_unavailable",
    );
    let repo = set_repo(4, json!("ops-work"));
    assert!(cli(&url, &["show", "ops/1"])["hold_reason"].is_null());
    post(
        &format!("{url}/v1/agents/{pending_run}/cancel"),
        USER,
        Value::Null,
    )
    .error_for_status()
    .unwrap();

    drop(pending_stream);
    // The sibling route is now published. A runner without an explicit sibling
    // agent tuple still cannot receive or register a fresh sibling offer.
    assert_no_available_work(&url);
    let implicit = declarations::availability_stream(&url, WAIT);
    let mut forged = available;
    forged["generation"] = json!(declarations::generation(implicit.get_ref()));
    assert_eq!(register(&url, Uuid::new_v4(), &forged).status(), 409);
    drop(implicit);
    owner(&url, &["project", "resume", "--base-revision", "2"]);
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
    for stamp in [&default_stamp, &sibling_stamp] {
        assert_eq!(stamp["workflow_revision"], edited["revision"]);
        assert_eq!(stamp["actions"], json!(["deliver"]));
    }
    assert_eq!(
        agent_history(&url, &default_run)["repositories"][0]["source"]["item_id"],
        primary_context.to_string()
    );
    let active = agent_history(&url, &sibling_run);
    assert_eq!(active["claims"][0]["id"], sibling_stamp["claim"]);
    assert!(active["claims"][0]["outcome"].is_null());
    assert_eq!(
        active["repositories"][0]["source"]["item_id"],
        repo["item_id"]
    );
    assert_eq!(
        active["repositories"][0]["source"]["revision"],
        repo["revision"]
    );
    let control = |url, project, action, revision| {
        owner(
            url,
            &[
                "--project",
                project,
                "project",
                action,
                "--base-revision",
                revision,
            ],
        )
    };
    assert_eq!(control(&url, "ops", "pause", "1")["paused"], true);
    let refused = http()
        .put(format!("{url}/v1/projects/ops/archive"))
        .bearer_auth(USER)
        .json(&json!({"base_revision":1,"archived":true}))
        .send()
        .unwrap();
    assert_eq!(refused.status(), 409);
    assert!(refused.text().unwrap().contains("live claim"));
    stop_activity_server(server);
    let (server, url) = fixture.server_at("", &socket);
    assert_eq!(agent_history(&url, &sibling_run), active);
    fs::write(fixture.root.path().join("resume"), "").unwrap();
    wait_until(|| agent_history(&url, &sibling_run)["stop_pending"] == false);
    let settled = agent_history(&url, &sibling_run);
    assert_eq!(settled["claims"][0]["id"], sibling_stamp["claim"]);
    assert_eq!(settled["claims"][0]["outcome"], "transitioned");
    assert_eq!(
        settled["settlement"]["process"]["checkouts"][0]["commit"],
        ops_commit
    );
    let run_report = |project: &str, issue: &str, run: &str, key: &str, suffix: &str| {
        http()
            .get(format!(
                "{url}/v1/projects/{project}/issues/{issue}/runs/{run}{suffix}"
            ))
            .bearer_auth(key)
            .send()
            .unwrap()
    };
    let sibling_history: Value = run_report("ops", &sibling, &sibling_run, USER, "")
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(sibling_history, json!({"issue_id":sibling,"run":settled}));
    let sibling_usage: Value = run_report("ops", &sibling, &sibling_run, USER, "/usage")
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(sibling_usage["usage"], settled["settlement"]["usage"]);
    assert_eq!(
        sibling_usage["usage"]["raw"],
        json!({"input_tokens":17,"fixture_project":"ops"})
    );
    let default_usage: Value = run_report("default", &default, &default_run, USER, "/usage")
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(
        default_usage["usage"]["raw"],
        json!({"input_tokens":17,"fixture_project":"default"})
    );
    for (project, issue, run) in [
        ("default", sibling.as_str(), sibling_run.as_str()),
        ("ops", default.as_str(), default_run.as_str()),
        ("default", default.as_str(), sibling_run.as_str()),
        ("ops", sibling.as_str(), default_run.as_str()),
        ("unknown-project", sibling.as_str(), sibling_run.as_str()),
    ] {
        for suffix in ["", "/usage"] {
            assert_eq!(run_report(project, issue, run, USER, suffix).status(), 404);
        }
    }
    for key in [RUNNER, EXTERNAL] {
        for project in ["ops", "unknown-project"] {
            for suffix in ["", "/usage"] {
                assert_eq!(
                    run_report(project, &sibling, &sibling_run, key, suffix).status(),
                    403
                );
            }
        }
    }
    for verb in ["show", "usage"] {
        let observe = |ambient: &str, reference: &str| {
            command()
                .env("SHUNT_API_KEY", USER)
                .env("SHUNT_SERVER", &url)
                .env("SHUNT_PROJECT", ambient)
                .args(["issue", verb, reference, "--run", &sibling_run])
                .output()
                .unwrap()
        };
        let expected = owner(&url, &["issue", verb, &sibling, "--run", &sibling_run]);
        assert_eq!(expected["issue_id"], sibling);
        if verb == "show" {
            assert_eq!(expected["run"], settled);
        } else {
            assert_eq!(expected["run_id"], sibling_run);
            assert_eq!(expected["usage_scope"], "agent_run");
            assert_eq!(expected, sibling_usage);
        }
        for (ambient, reference) in [("default", "ops/1"), ("ops", "1")] {
            let output = observe(ambient, reference);
            assert!(output.status.success(), "{output:?}");
            assert_eq!(
                serde_json::from_slice::<Value>(&output.stdout).unwrap(),
                expected
            );
        }
        let wrong_issue = observe("ops", "default/1");
        assert!(!wrong_issue.status.success() && wrong_issue.stdout.is_empty());
        assert!(String::from_utf8_lossy(&wrong_issue.stderr).contains("HTTP 404"));
    }
    let default_later_stamp = stamp("default-fifo");
    let default_later_run = read_run(&default_later_stamp);
    assert_eq!(default_later_stamp["issue"], default_later);
    wait_until(|| agent_history(&url, &default_later_run)["stop_pending"] == false);
    drop(runner);
    let default_usage = owner(
        &url,
        &[
            "usage",
            "export",
            "--since",
            "0",
            "--until",
            "9223372036854775807",
        ],
    );
    let sibling_usage = owner(
        &url,
        &[
            "--project",
            "ops",
            "usage",
            "export",
            "--since",
            "1",
            "--until",
            "9223372036854775807",
        ],
    );
    let run_ids = |page: &Value| {
        assert!(page["next_cursor"].is_null());
        page["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["run_id"].as_str().unwrap().to_owned())
            .collect::<std::collections::BTreeSet<_>>()
    };
    let configured_runs = run_ids(&default_usage);
    let sibling_runs = run_ids(&sibling_usage);
    assert!(configured_runs.contains(&default_run) && configured_runs.contains(&default_later_run));
    assert!(sibling_runs.contains(&sibling_run));
    assert!(configured_runs.is_disjoint(&sibling_runs));
    let archived = control(&url, "ops", "archive", "1");
    assert_eq!(archived["archived"], true);
    assert_eq!(cli(&url, &["show", "ops/1"])["issue_id"], sibling);
    let denied = post(
        &format!("{url}/v1/projects/ops/issues"),
        USER,
        json!({"title":"archived write","request_id":Uuid::new_v4()}),
    );
    assert_eq!(denied.status(), 409);
    assert!(denied.text().unwrap().contains("project is archived"));
    let opened = control(&url, "ops", "unarchive", "2");
    assert_eq!(opened["paused"], true);
    assert_eq!(opened["archived"], false);

    // Run a real executor with the same runner identity, then deliberately
    // retain its stop acknowledgement until the restored server is online.
    let barrier_issue = create(&url, "ops", "ops-barrier");
    explicit_no_work(&url);
    control(&url, "ops", "resume", "2");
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
    let pause = owner(&url, &["project", "pause", "--base-revision", "3"]);
    assert_eq!(pause["revision"], 4);
    let archived_primary = owner(&url, &["project", "archive", "--base-revision", "1"]);
    assert_eq!(archived_primary["archived"], true);
    assert_eq!(agent_history(&url, barrier_run), barrier_history);
    let restored = restore_copy(&fixture, server);
    assert!(
        command()
            .args(["backup", "verify"])
            .arg(fixture.root.path().join("bundle"))
            .status()
            .unwrap()
            .success()
    );
    let invalid_bundle = fixture.root.path().join("missing-claim-bundle");
    fs::create_dir(&invalid_bundle).unwrap();
    let image = invalid_bundle.join("shunt.sqlite");
    fs::copy(fixture.root.path().join("bundle/shunt.sqlite"), &image).unwrap();
    {
        let db = Connection::open(&image).unwrap();
        assert_eq!(
            db.execute(
                "DELETE FROM activity WHERE kind='issue_claimed' AND run_id=?",
                [barrier_run],
            )
            .unwrap(),
            1
        );
    }
    let image_bytes = fs::read(&image).unwrap();
    let mut invalid_manifest: Value = serde_json::from_slice(
        &fs::read(fixture.root.path().join("bundle/manifest.json")).unwrap(),
    )
    .unwrap();
    invalid_manifest["bytes"] = json!(image_bytes.len());
    invalid_manifest["sha256"] = json!(hex::encode(ring::digest::digest(
        &ring::digest::SHA256,
        &image_bytes
    )));
    fs::write(
        invalid_bundle.join("manifest.json"),
        invalid_manifest.to_string(),
    )
    .unwrap();
    let invalid_restore = fixture.root.path().join("rejected-restore");
    for (action, paths) in [
        ("verify", vec![&invalid_bundle]),
        ("restore", vec![&invalid_bundle, &invalid_restore]),
    ] {
        let rejected = command()
            .args(["backup", action])
            .args(paths)
            .output()
            .unwrap();
        assert!(!rejected.status.success() && rejected.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&rejected.stderr)
                .contains("inconsistent sibling run lifecycle")
        );
    }
    assert!(!invalid_restore.exists());
    assert_eq!(fs::read(image).unwrap(), image_bytes);
    fixture.db = restored.join("shunt.sqlite");
    let (server, url) = fixture.server("");
    assert_eq!(owner(&url, &["project", "show"]), archived_primary);
    assert_eq!(
        owner(&url, &["--project", "ops", "project", "show"])["archived"],
        false
    );
    assert_eq!(
        cli(&url, &["show", &next_default])["issue_id"],
        next_default
    );
    let unrelated = http()
        .get(format!("{url}/v1/issues/{sibling}"))
        .bearer_auth(USER)
        .send()
        .unwrap();
    assert_eq!(unrelated.status(), 404);
    assert_eq!(cli(&url, &["show", "ops/1"])["issue_id"], sibling);
    let pair_path = format!("{url}/v1/projects/ops/states/{state}/agent-pairs");
    let restored_setting: Value = http()
        .get(&pair_path)
        .bearer_auth(USER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(
        restored_setting,
        json!({"revision":1,"pairs":[shunt::protocol::FIXED_CHOICE]})
    );
    assert_eq!(
        http()
            .put(&pair_path)
            .bearer_auth(USER)
            .json(&json!({"base_revision":1,"pairs":[]}))
            .send()
            .unwrap()
            .status(),
        409
    );
    assert_eq!(agent_history(&url, &sibling_run), settled);
    assert_eq!(agent_history(&url, barrier_run), barrier_history);
    stop(&url, barrier_run, &Uuid::new_v4().to_string());
    assert_eq!(agent_history(&url, barrier_run)["stop_pending"], true);
    explicit_no_work(&url);
    stop(&url, barrier_run, &exact);
    assert_eq!(agent_history(&url, barrier_run)["stop_pending"], false);
    explicit_no_work(&url);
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
    explicit_no_work(&url);
    let restored_opened = owner(&url, &["project", "unarchive", "--base-revision", "2"]);
    assert_eq!(restored_opened["paused"], true);
    assert_eq!(restored_opened["revision"], 4);
    explicit_no_work(&url);
    owner(&url, &["project", "resume", "--base-revision", "4"]);
    let mut stream = connect(&url);
    assert_eq!(frame(&mut stream)["project_id"], "default");
    drop(stream);
    stop_activity_server(server);

    let db = Connection::open(&fixture.db).unwrap();
    let default_result: (String, String) = db
        .query_row(
            "SELECT a.action,c.outcome FROM claims c JOIN activity a ON a.claim_id=c.id
         WHERE c.id=?1 AND c.run_id=?2 AND c.issue_id=?3 AND a.kind='issue_transitioned'",
            rusqlite::params![
                default_stamp["claim"].as_str().unwrap(),
                default_run,
                default
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(default_result, ("deliver".into(), "transitioned".into()));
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
            "SELECT count(*) FROM actor_route_activity WHERE issue_id=?",
            [&actor],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(actor_activity, 0);
    // An external projection may be cleared by restore. It must not
    // become an agent destination or gain an audience without a grant.
    assert!(!db.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_routes WHERE issue_id=? AND (outcome<>'any_actor' OR target IS NOT NULL))",
        [&actor], |row| row.get::<_,bool>(0),
    ).unwrap());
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

#[test]
fn owner_uploads_file_evidence_by_qualified_issue_number() {
    let mut fixture = Fixture::new();
    let (server, url) = fixture.server("");
    let project = owner(&url, &["project", "show"]);
    let workflow = project["default_workflow_id"].as_str().unwrap();
    let state = WorkflowStateId::IMPLEMENT.as_str();
    owner(
        &url,
        &[
            "project",
            "create",
            "ops",
            "--name",
            "Ops Team",
            "--workflow-id",
            workflow,
            "--workflow-revision",
            &shunt::workflow::WORKFLOW_REVISION.to_string(),
        ],
    );
    allow_sibling_fixed_pair(&url);
    http().put(format!("{url}/v1/projects/ops/context/items/{}", Uuid::new_v4()))
        .bearer_auth(USER)
        .json(&json!({"base_revision":0,"item":{
            "scope":{"scope":"project","project_id":"ops"},"position":0,"name":"repo",
            "payload":{"kind":"repository","source":fixture.repo,"reference":"HEAD","checkout_dir":"ops"}
        }})).send().unwrap().error_for_status().unwrap();
    let mut graph = owner(&url, &["workflow", "definition", "show", workflow]);
    graph["transitions"][0]["requirements"] = json!([{"kind":"file","name":"proof"}]);
    let edited: Value = http()
        .put(format!("{url}/v1/workflows/{workflow}"))
        .bearer_auth(USER)
        .json(&graph)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let default = default_issue_cli(&url, &["create", "--title", "default issue 1"]);
    let sibling = owner(
        &url,
        &[
            "--project",
            "ops",
            "issue",
            "create",
            "--title",
            "ops issue 1",
        ],
    );
    let issue = sibling["issue_id"].as_str().unwrap();
    declarations::install_agent_policy(&url);
    let declaration =
        serde_json::to_value(Declaration::local_command().with_enabled_agents(Some(vec![
            format!("ops/{workflow}/{state}").parse().unwrap(),
        ])))
        .unwrap();
    let mut work = BufReader::new(
        connect_work(&url, RUNNER, &declaration, WAIT)
            .error_for_status()
            .unwrap(),
    );
    let offer = frame(&mut work);
    assert_eq!(offer["project_id"], "ops");
    let run: Value = register(&url, Uuid::new_v4(), &offer)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let id = run["run_id"].as_str().unwrap();
    let key = run["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    post(
        &format!("{url}/v1/runs/{id}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    let claim = declarations::claim_fixture(&url, id, key, execution);
    let claim_path = format!("{url}/v1/agents/{id}/claims/{claim}");
    let inspect = || -> Value {
        http()
            .get(format!("{claim_path}/workflow"))
            .bearer_auth(key)
            .query(&[("execution_id", execution)])
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    let before = inspect();
    assert_eq!(before["issue_id"], issue);
    assert_eq!(before["artifact_gates"]["complete"][0]["status"], "missing");

    let file = fixture.root.path().join("evidence");
    let bytes = b"\x00immutable sibling evidence\xff";
    fs::write(&file, bytes).unwrap();
    let upload = |url: &str, base: &str, request: &str| {
        command()
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", url)
            .args([
                "artifact",
                "attach",
                "ops/1",
                "proof",
                "--file",
                file.to_str().unwrap(),
                "--base-version",
                base,
                "--request-id",
                request,
            ])
            .output()
            .unwrap()
    };
    let success = |output: std::process::Output| -> Value {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let request = Uuid::new_v4().to_string();
    let receipt = success(upload(&url, "1", &request));
    assert_eq!(receipt["issue_version"], 2);
    assert_eq!(success(upload(&url, "1", &request)), receipt);

    let hash = hex::encode(ring::digest::digest(&ring::digest::SHA256, bytes));
    let attempt = |suffix: &str, key, name, base, request_id: &str| {
        http()
            .post(format!("{url}/v1/{suffix}/artifacts"))
            .bearer_auth(key)
            .query(&[
                ("name", name),
                ("base_version", base),
                ("request_id", request_id),
                ("sha256", &hash),
            ])
            .body(bytes.as_slice())
            .send()
            .unwrap()
    };
    let target = format!("projects/ops/issues/{issue}");
    for other_key in [EXTERNAL, RUNNER, key] {
        assert_eq!(
            attempt(&target, other_key, "proof", "1", &request).status(),
            403
        );
    }
    let wrong = attempt(
        &format!("projects/default/issues/{issue}"),
        USER,
        "proof",
        "1",
        &request,
    );
    let missing = attempt(
        &format!("projects/ops/issues/{}", Uuid::nil()),
        USER,
        "proof",
        "1",
        &request,
    );
    assert_eq!(wrong.status(), 404);
    assert_eq!(missing.status(), wrong.status());
    assert_eq!(missing.bytes().unwrap(), wrong.bytes().unwrap());
    assert_eq!(
        attempt(&format!("issues/{issue}"), USER, "proof", "1", &request).status(),
        404
    );
    assert_eq!(
        attempt(&target, USER, "different", "1", &request).status(),
        409
    );
    assert_eq!(
        attempt(&target, USER, "proof", "1", &Uuid::new_v4().to_string()).status(),
        409
    );
    assert_eq!(
        cli(&url, &["show", "default/1"])["issue_id"],
        default["issue_id"]
    );
    assert_eq!(cli(&url, &["show", "default/1"])["version"], 1);

    let observed = inspect();
    assert_eq!(observed["version"], receipt["issue_version"]);
    assert_eq!(
        observed["state_entry_version"],
        before["state_entry_version"]
    );
    assert_eq!(observed["workflow_state"], before["workflow_state"]);
    let gate = &observed["artifact_gates"]["complete"][0];
    assert_eq!(gate["status"], "satisfied");
    assert_eq!(gate["version_id"], receipt["version_id"]);
    post(
        &format!("{claim_path}/action"),
        key,
        json!({"execution_id":execution,"action":"complete","body":{
            "base_version":receipt["issue_version"],"workflow_revision":edited["revision"],
            "evidence_versions":[receipt["version_id"]]
        }}),
    )
    .error_for_status()
    .unwrap();
    let completed = cli(&url, &["show", "ops/1"]);
    assert_eq!(
        completed["transition_evidence"]["artifacts"][0]["version_id"],
        receipt["version_id"]
    );
    post(
        &format!("{url}/v1/runs/{id}/finish"),
        key,
        json!({"execution_id":execution,
        "report":{"process":{"status":"exited","code":0,"checkouts":[{"checkout_dir":"ops","commit":fixture.revision}]}}}),
    )
    .error_for_status()
    .unwrap();
    stop(&url, id, &execution.to_string());
    drop(work);
    owner(
        &url,
        &[
            "--project",
            "ops",
            "project",
            "pause",
            "--base-revision",
            "1",
        ],
    );
    owner(
        &url,
        &[
            "--project",
            "ops",
            "project",
            "archive",
            "--base-revision",
            "1",
        ],
    );
    assert_eq!(success(upload(&url, "1", &request)), receipt);
    let denied = attempt(&target, USER, "proof", "3", &Uuid::new_v4().to_string());
    assert_eq!(denied.status(), 409);
    assert!(denied.text().unwrap().contains("project is archived"));
    assert_eq!(cli(&url, &["show", "ops/1"])["version"], 3);
    owner(
        &url,
        &[
            "--project",
            "ops",
            "project",
            "unarchive",
            "--base-revision",
            "2",
        ],
    );

    fixture.db = restore_copy(&fixture, server).join("shunt.sqlite");
    let (restored, url) = fixture.server("");
    assert_eq!(success(upload(&url, "1", &request)), receipt);
    let replacement = b"replacement evidence";
    fs::write(&file, replacement).unwrap();
    let held = success(upload(&url, "3", &Uuid::new_v4().to_string()));
    assert_eq!(held["issue_version"], 4);
    assert_ne!(held["version_id"], receipt["version_id"]);
    assert_eq!(
        cli(&url, &["show", "ops/1"])["transition_evidence"],
        completed["transition_evidence"]
    );

    let pinned = completed["transition_evidence"]["artifacts"][0]["version_id"]
        .as_str()
        .unwrap();
    let download = |key, reference, version, out: &Path| {
        command()
            .env("SHUNT_API_KEY", key)
            .env("SHUNT_SERVER", &url)
            .env("SHUNT_PROJECT", "default")
            .args([
                "artifact",
                "get",
                reference,
                "proof",
                "--version",
                version,
                "--out",
            ])
            .arg(out)
            .output()
            .unwrap()
    };
    let saved = fixture.root.path().join("saved-evidence");
    let output = download(USER, "ops/1", "1", &saved);
    assert!(output.status.success(), "{:?}", output.stderr);
    assert_eq!(fs::read(&saved).unwrap(), bytes);
    let latest = held["version"].to_string();
    let saved_latest = fixture.root.path().join("saved-replacement");
    let output = download(USER, "ops/1", &latest, &saved_latest);
    assert!(output.status.success(), "{:?}", output.stderr);
    assert_eq!(fs::read(&saved_latest).unwrap(), replacement);
    assert!(!download(USER, "ops/1", &latest, &saved).status.success());
    assert_eq!(fs::read(&saved).unwrap(), bytes);

    let unknown = Uuid::new_v4().to_string();
    let default_id = default["issue_id"].as_str().unwrap();
    for (project, requested_issue, version, key, status) in [
        ("default", issue, pinned, USER, 404),
        ("default", default_id, pinned, USER, 404),
        ("ops", issue, unknown.as_str(), USER, 404),
        ("ops", issue, pinned, EXTERNAL, 403),
        ("ops", issue, pinned, RUNNER, 403),
        ("ops", issue, pinned, key, 403),
    ] {
        let response = http()
            .get(format!(
                "{url}/v1/projects/{project}/issues/{requested_issue}/artifacts/{version}"
            ))
            .bearer_auth(key)
            .send()
            .unwrap();
        assert_eq!(response.status(), status);
        assert!(!response.headers().contains_key("content-disposition"));
    }
    let absent = fixture.root.path().join("absent-evidence");
    for (key, reference, version) in [
        (USER, "default/1", "1"),
        (USER, "ops/1", "3"),
        (EXTERNAL, "ops/1", "1"),
    ] {
        assert!(!download(key, reference, version, &absent).status.success());
        assert!(!absent.exists());
    }
    let configured_bytes = b"evidence for the configured project";
    fs::write(&file, configured_bytes).unwrap();
    let configured = owner(
        &url,
        &[
            "artifact",
            "attach",
            "1",
            "proof",
            "--file",
            file.to_str().unwrap(),
            "--base-version",
            "1",
        ],
    );
    let output = download(USER, "1", &configured["version"].to_string(), &absent);
    assert!(output.status.success(), "{:?}", output.stderr);
    assert_eq!(fs::read(&absent).unwrap(), configured_bytes);

    let file_metadata = |receipt: &Value| {
        json!({
            "version_id":receipt["version_id"],"version":receipt["version"],"issue_version":receipt["issue_version"],
            "kind":"file","content_type":null
        })
    };
    let sibling_names = owner(&url, &["artifact", "list", "ops/1", "--json"]);
    assert_eq!(
        sibling_names,
        json!({"items":[{"name":"proof","version_id":held["version_id"],"version":held["version"],"issue_version":held["issue_version"],"kind":"file","content_type":null}],"next_after":null})
    );
    assert_eq!(
        owner(&url, &["artifact", "list", "1", "--json"]),
        json!({"items":[{"name":"proof","version_id":configured["version_id"],"version":configured["version"],"issue_version":configured["issue_version"],"kind":"file","content_type":null}],"next_after":null})
    );
    let versions = command()
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", &url)
        .env("SHUNT_PROJECT", "ops")
        .args(["artifact", "show", "1", "proof", "--json"])
        .output()
        .unwrap();
    assert!(versions.status.success(), "{versions:?}");
    let history = json!({"name":"proof","current":file_metadata(&held),"history":[file_metadata(&receipt)],"next_before":null});
    assert_eq!(
        serde_json::from_slice::<Value>(&versions.stdout).unwrap(),
        history
    );
    assert_eq!(
        owner(&url, &["artifact", "current", "ops/1", "proof"]),
        file_metadata(&held)
    );
    assert_eq!(
        owner(&url, &["artifact", "current", default_id, "proof"]),
        file_metadata(&configured)
    );

    let exact_query = "?name=proof&version=1";
    let metadata = |project: &str, id: &str, suffix: &str, key: &str| {
        http()
            .get(format!(
                "{url}/v1/projects/{project}/issues/{id}/artifacts{suffix}"
            ))
            .bearer_auth(key)
            .send()
            .unwrap()
    };
    let expected_current = file_metadata(&held);
    let expected_exact = file_metadata(&receipt);
    for (suffix, expected, no_store) in [
        ("/names", &sibling_names, true),
        ("/versions?name=proof", &history, true),
        ("?name=proof", &expected_current, false),
        (exact_query, &expected_exact, false),
    ] {
        let response = metadata("ops", issue, suffix, USER)
            .error_for_status()
            .unwrap();
        if no_store {
            assert_eq!(response.headers()["cache-control"], "no-store");
        }
        assert_eq!(&response.json::<Value>().unwrap(), expected);
        let numbered = metadata("ops", "1", suffix, USER)
            .error_for_status()
            .unwrap();
        if no_store {
            assert_eq!(numbered.headers()["cache-control"], "no-store");
        }
        assert_eq!(&numbered.json::<Value>().unwrap(), expected);
        assert_eq!(metadata("auto", "1", suffix, USER).status(), 404);
        assert_eq!(metadata("ops", "999", suffix, USER).status(), 404);
        let wrong = metadata("default", issue, suffix, USER);
        let missing = metadata("default", &unknown, suffix, USER);
        assert_eq!(wrong.status(), 404);
        assert_eq!(missing.status(), wrong.status());
        assert_eq!(missing.bytes().unwrap(), wrong.bytes().unwrap());
        for denied in [EXTERNAL, RUNNER, key] {
            assert_eq!(metadata("ops", issue, suffix, denied).status(), 403);
        }
    }
    assert_eq!(
        metadata("ops", issue, "/versions?name=proof&before=0", USER).status(),
        422
    );

    let get = |ambient: &str, reference: &str, name: &str, version: Option<&str>, out: &Path| {
        let mut cli = command();
        cli.env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", &url)
            .env("SHUNT_PROJECT", ambient)
            .args(["artifact", "get", reference, name, "--out"])
            .arg(out);
        if let Some(version) = version {
            cli.args(["--version", version]);
        }
        cli.output().unwrap()
    };
    for (ambient, reference, version, expected) in [
        ("default", "ops/1", None, replacement.as_slice()),
        ("default", "1", None, configured_bytes.as_slice()),
        ("ops", "1", Some("1"), bytes.as_slice()),
        ("ops", default_id, None, configured_bytes.as_slice()),
    ] {
        let out = fixture.root.path().join(format!("get-{}", Uuid::new_v4()));
        let result = get(ambient, reference, "proof", version, &out);
        assert!(result.status.success(), "{result:?}");
        assert_eq!(fs::read(out).unwrap(), expected);
    }
    let refused = fixture.root.path().join("refused-get");
    for (reference, name) in [("ops/1", "wrong-name"), ("default/1", "proof")] {
        let result = get("ops", reference, name, Some("2"), &refused);
        assert!(!result.status.success(), "{result:?}");
        assert!(String::from_utf8_lossy(&result.stderr).contains("HTTP 404"));
        assert!(!refused.exists());
    }
    let result = get("default", "ops/1", "proof", Some("1"), &absent);
    assert!(!result.status.success(), "{result:?}");
    assert_eq!(fs::read(&absent).unwrap(), configured_bytes);

    stop_activity_server(restored);
    let db = Connection::open(&fixture.db).unwrap();
    let versions: Vec<i64> = db.prepare(
        "SELECT issue_version FROM activity WHERE issue_id=? AND kind='artifact_published' ORDER BY sequence",
    ).unwrap().query_map([issue], |row| row.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap();
    assert_eq!(versions, [2, 4]);
}

#[test]
fn shared_workflow_edit_changes_claim_actions_in_both_projects() {
    let fixture = Fixture::new();
    let (_server, url) = fixture.server("");
    let default = owner(&url, &["project", "show"]);
    let workflow = default["default_workflow_id"].as_str().unwrap();
    let revision = shunt::workflow::WORKFLOW_REVISION.to_string();
    owner(
        &url,
        &[
            "project",
            "create",
            "ops",
            "--name",
            "Ops Team",
            "--workflow-id",
            workflow,
            "--workflow-revision",
            &revision,
        ],
    );

    allow_sibling_fixed_pair(&url);
    let state = WorkflowStateId::IMPLEMENT.as_str();
    let default_pairs = json!({"revision":1,"pairs":[shunt::protocol::FIXED_CHOICE]});
    let ops_pairs = json!({"revision":2,"pairs":[
        shunt::protocol::FIXED_CHOICE,
        {"model":"namespace/model","effort":"high"},
    ]});
    let read_pairs = |selector| {
        owner(
            &url,
            &["--project", selector, "project", "agent-pairs", state],
        )
    };
    assert_eq!(
        owner(
            &url,
            &[
                "--project",
                "ops",
                "project",
                "set-agent-pairs",
                state,
                "--base-revision",
                "1",
                "--pair",
                "local-command",
                "fixed",
                "--pair",
                "namespace/model",
                "high",
            ],
        ),
        ops_pairs
    );
    assert_eq!(read_pairs("default"), default_pairs);
    assert_eq!(read_pairs("ops"), ops_pairs);
    let projects = [
        ("default", "default", "primary"),
        ("ops", "ops", "operations"),
    ];
    let show = |selector: &str| cli(&url, &["show", &format!("{selector}/1")]);
    let fixtures = projects.map(|(project, selector, checkout_dir)| {
        let item = Uuid::new_v4();
        http().put(format!("{url}/v1/projects/{project}/context/items/{item}"))
            .bearer_auth(USER)
            .json(&json!({"base_revision":0,"item":{
                "scope":{"scope":"project","project_id":project},"position":0,"name":"work",
                "payload":{"kind":"repository","source":fixture.repo,"reference":"HEAD","checkout_dir":checkout_dir}
            }}))
            .send().unwrap().error_for_status().unwrap();
        let created = owner(
            &url, &["--project", selector, "issue", "create", "--title", checkout_dir],
        );
        let issue = show(selector);
        assert_eq!(issue["issue_id"], created["issue_id"]);
        assert_eq!(issue["workflow_revision"], shunt::workflow::WORKFLOW_REVISION);
        (item, issue)
    });

    let issue_ids = fixtures
        .each_ref()
        .map(|(_, issue)| issue["issue_id"].as_str().unwrap().to_owned());
    let workflow_path = format!("{url}/v1/workflows/{workflow}");
    let mut graph: Value = http()
        .get(&workflow_path)
        .bearer_auth(USER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let edge = graph["transitions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|edge| edge["action"] == "complete")
        .unwrap();
    let destination = edge["destination_state_id"].clone();
    edge["action"] = json!("deliver");
    let edited: Value = http()
        .put(&workflow_path)
        .bearer_auth(USER)
        .json(&graph)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_ne!(edited["revision"], graph["revision"]);
    assert_eq!(read_pairs("default"), default_pairs);
    assert_eq!(read_pairs("ops"), ops_pairs);

    declarations::install_agent_policy(&url);
    for ((project, selector, checkout_dir), (item, before)) in projects.into_iter().zip(fixtures) {
        let current = show(selector);
        assert_eq!(current["issue_id"], before["issue_id"]);
        assert_eq!(current["workflow_revision"], edited["revision"]);
        assert_eq!(current["version"], before["version"]);
        assert_eq!(current["workflow_state"], before["workflow_state"]);

        let declaration =
            serde_json::to_value(Declaration::local_command().with_enabled_agents(Some(vec![
                format!("{project}/{workflow}/{state}").parse().unwrap(),
            ])))
            .unwrap();
        let mut work = BufReader::new(
            connect_work(&url, RUNNER, &declaration, WAIT)
                .error_for_status()
                .unwrap(),
        );
        let offer = frame(&mut work);
        assert_eq!(offer["project_id"], project);
        let run: Value = register(&url, Uuid::new_v4(), &offer)
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        let id = run["run_id"].as_str().unwrap();
        let key = run["run_key"].as_str().unwrap();
        let execution = Uuid::new_v4();
        post(
            &format!("{url}/v1/runs/{id}/start"),
            key,
            json!({"execution_id":execution}),
        )
        .error_for_status()
        .unwrap();
        let admitted = agent_history(&url, id);
        assert_eq!(
            admitted["repositories"][0]["source"]["item_id"],
            json!(item)
        );
        assert_eq!(admitted["repositories"][0]["checkout_dir"], checkout_dir);

        let local = before["issue_id"].as_str().unwrap();
        let foreign = issue_ids
            .iter()
            .find(|issue| issue.as_str() != local)
            .unwrap();
        let agent_read = |path: &str| {
            http()
                .get(format!("{url}{path}"))
                .bearer_auth(key)
                .query(&[("run_id", id), ("execution_id", &execution.to_string())])
                .send()
                .unwrap()
        };
        for issue in [foreign.clone(), Uuid::new_v4().to_string()] {
            assert_eq!(
                agent_read(&format!("/v1/issues/{issue}/comments")).status(),
                404
            );
        }
        let list = agent_read("/v1/issues?number=1")
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap();
        assert_eq!(list["items"].as_array().unwrap().len(), 1);
        assert_eq!(list["items"][0]["issue_id"], local);
        assert_eq!(
            agent_read(&format!("/v1/issues/{local}/comments")).status(),
            200
        );
        let claim = declarations::claim_fixture(&url, id, key, execution);
        let path = format!("{url}/v1/agents/{id}/claims/{claim}");
        let view: Value = http()
            .get(format!("{path}/workflow"))
            .bearer_auth(key)
            .query(&[("execution_id", execution)])
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(view["issue_id"], before["issue_id"]);
        assert_eq!(view["workflow_revision"], edited["revision"]);
        assert_eq!(view["available_actions"], json!(["deliver"]));
        post(&format!("{path}/action"), key, json!({
            "execution_id":execution, "action":"deliver",
            "body":{"base_version":view["version"],"workflow_revision":view["workflow_revision"]}
        })).error_for_status().unwrap();
        assert_eq!(show(selector)["workflow_state"], destination);

        post(
            &format!("{url}/v1/runs/{id}/finish"),
            key,
            json!({
                "execution_id":execution,
                "report":{"process":{"status":"exited","code":0,"checkouts":[{"checkout_dir":checkout_dir,"commit":fixture.revision}]}}
            }),
        )
        .error_for_status()
        .unwrap();
        stop(&url, id, &execution.to_string());
    }
}

#[test]
fn owner_moves_a_claimed_issue_by_qualified_reference_and_shell_project() {
    let fixture = Fixture::new();
    let (_server, url) = fixture.server("");
    let project = owner(&url, &["project", "show"]);
    let workflow = project["default_workflow_id"].as_str().unwrap();
    let mut definition = owner(&url, &["workflow", "definition", "show", workflow]);
    let active = WorkflowStateId::IMPLEMENT.as_str();
    let destination = Uuid::new_v4().to_string();
    definition["states"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":destination,"name":"Check","position":2,"category":"active"}));
    let revision: Value = http()
        .put(format!("{url}/v1/workflows/{workflow}"))
        .bearer_auth(USER)
        .json(&definition)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let revision = revision["revision"].as_i64().unwrap();
    owner(
        &url,
        &[
            "project",
            "create",
            "ops",
            "--name",
            "Ops Team",
            "--workflow-id",
            workflow,
            "--workflow-revision",
            &revision.to_string(),
        ],
    );
    allow_sibling_fixed_pair(&url);
    let context = format!("{url}/v1/projects/ops/context/items/{}", Uuid::new_v4());
    http().put(context).bearer_auth(USER)
        .json(&json!({"base_revision":0,"item":{
            "scope":{"scope":"project","project_id":"ops"},"position":0,"name":"repo",
            "payload":{"kind":"repository","source":fixture.repo,"reference":"HEAD","checkout_dir":"ops"}
        }})).send().unwrap().error_for_status().unwrap();
    for project in ["default", "ops"] {
        owner(
            &url,
            &["--project", project, "issue", "create", "--title", project],
        );
    }
    declarations::install_agent_policy(&url);
    let declaration =
        serde_json::to_value(Declaration::local_command().with_enabled_agents(Some(vec![
            format!("ops/{workflow}/{active}").parse().unwrap(),
        ])))
        .unwrap();
    let mut work = BufReader::new(
        connect_work(&url, RUNNER, &declaration, WAIT)
            .error_for_status()
            .unwrap(),
    );
    let offer = frame(&mut work);
    assert_eq!(offer["project_id"], "ops");
    let run: Value = register(&url, Uuid::new_v4(), &offer)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let id = run["run_id"].as_str().unwrap();
    let key = run["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    post(
        &format!("{url}/v1/runs/{id}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    let claim = declarations::claim_fixture(&url, id, key, execution);

    let show = |reference: &str| cli(&url, &["show", reference]);
    let before = show("ops/1");
    let default = show("default/1");
    assert_ne!(before["issue_id"], default["issue_id"]);
    assert_eq!(before["claim"]["id"], claim);
    let issue = before["issue_id"].as_str().unwrap();
    let base = before["version"].as_i64().unwrap();
    let issue_path = format!("/v1/projects/ops/issues/{issue}");
    let qualified = format!("{url}{issue_path}/move");
    let move_body = |base, revision| json!({"state":destination,"base_version":base,"workflow_revision":revision});
    for denied in [EXTERNAL, RUNNER, key] {
        assert_eq!(
            post(&qualified, denied, move_body(base, revision)).status(),
            403
        );
    }
    let wrong = format!("{url}/v1/projects/default/issues/{issue}/move");
    assert_eq!(post(&wrong, USER, move_body(base, revision)).status(), 404);
    let legacy = format!("{url}/v1/issues/{issue}/move");
    assert_eq!(post(&legacy, USER, move_body(base, revision)).status(), 404);
    let unscoped_number = format!("{url}/v1/issues/1/move");
    assert_eq!(
        post(&unscoped_number, USER, move_body(base, revision)).status(),
        400
    );
    for (base, revision, stale_field) in [
        (base - 1, revision, "base_version"),
        (base, revision - 1, "workflow_revision"),
    ] {
        let response = post(&qualified, USER, move_body(base, revision));
        assert_eq!(response.status(), 409);
        assert_eq!(
            response.text().unwrap(),
            format!("stale {stale_field}. Fetch the current issue with GET {issue_path}")
        );
    }
    assert_eq!(show("ops/1"), before);

    let move_cli = |ambient: &str, reference: &str, state: &str, version: i64| {
        command()
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", &url)
            .env("SHUNT_PROJECT", ambient)
            .args([
                "issue",
                "move",
                reference,
                "--state",
                state,
                "--base-version",
                &version.to_string(),
                "--workflow-revision",
                &revision.to_string(),
            ])
            .output()
            .unwrap()
    };
    for (reference, hint) in [
        (
            "ops/1",
            "Fetch the current issue with GET /v1/projects/ops/issues/1".to_owned(),
        ),
        (issue, format!("Inspect with `shunt issue show {issue}`")),
    ] {
        let output = move_cli("default", reference, &destination, base - 1);
        assert!(!output.status.success(), "{output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(&hint), "{stderr}");
    }
    let output = move_cli("default", "ops/1", &destination, base);
    assert!(output.status.success(), "{output:?}");
    let moved = show("ops/1");
    assert_eq!(moved["version"], base + 1);
    assert_eq!(moved["state_entry_version"], base + 1);
    assert_eq!(moved["workflow_state"], destination);
    assert_eq!(moved["strikes"], before["strikes"]);
    assert_eq!(moved["blockers"], before["blockers"]);
    assert!(moved["claim"].is_null());
    let history = agent_history(&url, id);
    assert_eq!(history["claims"][0]["id"], claim);
    assert_eq!(history["claims"][0]["outcome"], "revoked");
    assert_eq!(history["stop_pending"], true);
    assert!(history["settlement"].is_null());

    let output = move_cli("ops", "1", active, base + 1);
    assert!(output.status.success(), "{output:?}");
    let returned = show("ops/1");
    assert_eq!(returned["workflow_state"], active);
    assert_eq!(returned["state_entry_version"], base + 2);
    assert!(returned["claim"].is_null());
    assert_eq!(agent_history(&url, id), history);
    assert_eq!(show("default/1"), default);
}
