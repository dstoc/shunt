use super::*;
use shunt::workflow::WorkflowStateId;

#[test]
fn real_runner_selects_second_issue_and_releases_exact_claim() {
    let fixture = Fixture::new();
    let (server, url) = fixture.server("state agent fixture");
    let first = cli(&url, &["create", "--task", "first candidate"])["issue_id"]
        .as_str()
        .unwrap()
        .to_string();
    let second = cli(&url, &["create", "--task", "second candidate"])["issue_id"]
        .as_str()
        .unwrap()
        .to_string();
    let view = cli(&url, &["show", &first]);
    assert_eq!(view["status"], "ready");
    assert_eq!(view["hold_reason"], "missing_policy");
    assert!(
        http()
            .get(format!("{url}/readyz"))
            .send()
            .unwrap()
            .status()
            .is_success()
    );

    let install = |base, source| {
        http()
            .put(format!("{url}/v1/policy"))
            .bearer_auth(USER)
            .json(&json!({"base_revision":base,"source":source}))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
    };
    let source = "package shunt.routing\ndestination := {\"kind\": \"agent\"}";
    let both_routes_published = || {
        wait_until(|| {
            [&first, &second]
                .iter()
                .all(|issue| cli(&url, &["show", issue])["hold_reason"].is_null())
        });
    };
    install(1, source);
    both_routes_published();
    let harness = r#"
import json, os, pathlib, subprocess, sys, time, uuid
root = pathlib.Path(sys.argv[1])
assert pathlib.Path("fixture").read_text() == "committed fixture\n"
launch = json.load(sys.stdin)
assert launch["launch"]["guidance"] == "state agent fixture"
assert launch["launch"]["workflow_revision"] == 2
assert all(k not in os.environ for k in ("SHUNT_USER_KEY", "SHUNT_RUNNER_KEY", "SHUNT_EXTERNAL_KEY", "SHUNT_SERVER_SEED"))
def signal(name, message):
    temp = root/(name + ".tmp")
    temp.write_text(message)
    temp.rename(root/name)
def wait(name):
    end = time.monotonic() + 10
    while not (root/name).exists():
        assert time.monotonic() < end
        time.sleep(.02)
def agent(*args):
    return json.loads(subprocess.check_output([os.environ["SHUNT_AGENT_CLI"], "agent", *args], timeout=5))
def denied_inspection(claim, **env):
    result = subprocess.run(
        [os.environ["SHUNT_AGENT_CLI"], "agent", "inspect", claim],
        env=dict(os.environ, **env), capture_output=True, timeout=5,
    )
    assert result.returncode and b"HTTP 403" in result.stderr and not result.stdout
signal("agent-run", json.dumps([os.environ["SHUNT_AGENT_RUN"], launch["activity_cutoff"]]))
wait("select")
queue = agent("queue")
assert len(queue) == 2 and all("task" not in candidate for candidate in queue)
stale = queue[1]
signal("old-route", stale["decision"])
wait("refresh")
rejected = subprocess.run([os.environ["SHUNT_AGENT_CLI"], "agent", "claim", "--candidate", json.dumps(stale)], capture_output=True, timeout=5)
assert rejected.returncode and b"HTTP 409" in rejected.stderr
c = agent("queue")[1]
assert c["decision"] != stale["decision"]
args = ("claim", "--candidate", json.dumps(c), "--request-id", "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee")
claim = agent(*args)
assert claim == agent(*args)
before = agent("inspect", claim)
assert before["issue_id"] == c["issue"] and before["version"] == c["version"]
assert before["state_entry_version"] == c["entry"]
denied_inspection(queue[0]["issue"])
denied_inspection(claim, SHUNT_AGENT_EXECUTION=str(uuid.uuid4()))
signal("agent-claim", claim)
wait("transition")
observation = agent("inspect", claim)
assert observation["issue_id"] == before["issue_id"]
assert observation["state_entry_version"] == before["state_entry_version"]
assert observation["version"] == before["version"] + 1
instruction = json.loads(observation["task"])
assert instruction["action"] in observation["available_actions"]
args = ("take", claim, instruction["action"], "--base-version", str(observation["version"]))
receipt = agent(*args)
assert receipt == agent(*args)
denied_inspection(claim)
print(instruction["message"])
"#;
    let runner = Process(
        runner_command(&url)
            .args(["--", "/usr/bin/python3", "-c", harness])
            .arg(fixture.root.path())
            .spawn()
            .unwrap(),
    );
    let path = fixture.root.path().join("agent-run");
    wait_until(|| path.exists());
    let (run, cutoff): (String, i64) = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let history = |url: &str| -> Value {
        let out = command()
            .env("SHUNT_USER_KEY", USER)
            .args(["--server", url, "agent", "history", &run])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };
    assert_eq!(history(&url)["claims"], json!([]));
    assert_eq!(history(&url)["activity_cutoff"], cutoff);
    assert_eq!(history(&url)["stop_pending"], true);
    fs::write(fixture.root.path().join("select"), "").unwrap();
    wait_until(|| fixture.root.path().join("old-route").exists());
    install(2, source);
    both_routes_published();
    fs::write(fixture.root.path().join("refresh"), "").unwrap();
    let path = fixture.root.path().join("agent-claim");
    wait_until(|| path.exists());
    let claim = fs::read_to_string(&path).unwrap();
    let claimed = cli(&url, &["show", &second]);
    assert_eq!(claimed["claim"]["id"], claim);
    let task_result = format!("result-{}", Uuid::new_v4());
    let task = json!({"action":"complete","message":task_result}).to_string();
    let edited = command()
        .env("SHUNT_USER_KEY", USER)
        .args(["--server", &url, "issue", "edit", &second, "--task", &task])
        .args(["--base-version", &claimed["version"].to_string()])
        .output()
        .unwrap();
    assert!(
        edited.status.success(),
        "{}",
        String::from_utf8_lossy(&edited.stderr)
    );
    install(3, "");
    fs::write(fixture.root.path().join("transition"), "").unwrap();
    wait_until(|| {
        let view = history(&url);
        view["settlement"]["outcome"] == "progress" && view["stop_pending"] == false
    });
    assert_eq!(
        cli(&url, &["show", &first])["workflow_state"],
        WorkflowStateId::IMPLEMENT.as_str()
    );
    assert_eq!(
        cli(&url, &["show", &second])["workflow_state"],
        WorkflowStateId::DONE.as_str()
    );
    drop(runner);
    let recorded = history(&url);
    assert_eq!(recorded["claims"].as_array().unwrap().len(), 1);
    assert_eq!(recorded["claims"][0]["outcome"], "transitioned");
    assert!(
        recorded["logs"][0]["text"]
            .as_str()
            .unwrap()
            .contains(&task_result)
    );
    drop(server);
    let db = Connection::open(&fixture.db).unwrap();
    let (registration, admission): (i64, i64) = db
        .query_row(
            "SELECT min(sequence),max(sequence) FROM activity
         WHERE run_id=? AND kind IN ('agent_registered','agent_started')",
            [&run],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!(registration <= cutoff && cutoff < admission);
    for issue in [&first, &second] {
        for kind in ["route_entered", "route_exited"] {
            let events: i64 = db
                .query_row(
                    "SELECT count(*) FROM activity WHERE issue_id=? AND kind=?",
                    [issue.as_str(), kind],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(events, 2, "{kind}");
        }
    }
    drop(db);

    let (_server, url) = fixture.server("");
    assert_eq!(history(&url), recorded);
    http()
        .put(format!("{url}/v1/policy"))
        .bearer_auth(USER)
        .json(&json!({"base_revision":4,"source":source}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    let next = blockers::Agent::start(&url);
    let next_claim = next.claim(&url, &first);
    let inspect = |claim: &str, key| {
        http()
            .get(format!(
                "{url}/v1/agents/{}/claims/{claim}/workflow",
                next.id()
            ))
            .bearer_auth(key)
            .query(&[("execution_id", next.execution)])
            .send()
            .unwrap()
    };
    assert_eq!(
        inspect(&next_claim, next.key())
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap()["task"],
        "first candidate"
    );
    assert_eq!(inspect(&claim, next.key()).status(), 403);
    assert_eq!(inspect(&next_claim, EXTERNAL).status(), 403);
    assert_eq!(
        http()
            .get(format!("{url}/v1/issues/{first}"))
            .bearer_auth(next.key())
            .send()
            .unwrap()
            .status(),
        403
    );
    quarantine::post(
        &format!("{url}/v1/issues/{first}/claims/{next_claim}/revoke"),
        USER,
        json!(null),
    )
    .error_for_status()
    .unwrap();
    assert_eq!(inspect(&next_claim, next.key()).status(), 403);
}

#[test]
fn actor_action_fences_route_and_workflow_revision_even_at_unchanged_issue_version() {
    let fixture = Fixture::new();
    let (_server, url) = fixture.server("");
    let issue = cli(&url, &["create", "--task", "actor route fixture"])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let workflow = format!("{url}/v1/issues/{issue}/workflow");
    let policy = |base_revision, actor| {
        let source = format!(
            "package shunt.routing\ndestination := {{\"kind\":\"external_actor\",\"actor\":\"{actor}\"}}"
        );
        http()
            .put(format!("{url}/v1/policy"))
            .bearer_auth(USER)
            .json(&json!({"base_revision":base_revision,"source":source}))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
    };
    let inspect = || {
        http()
            .get(&workflow)
            .bearer_auth(EXTERNAL)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap()
    };
    let take = |key: &str, view: &Value, revision: &Value| {
        http()
            .post(format!("{workflow}/complete"))
            .bearer_auth(key)
            .json(
                &json!({"base_version":view["version"],"workflow_revision":revision,
                "route_decision":view["route_decision"]}),
            )
            .send()
            .unwrap()
            .status()
            .as_u16()
    };
    policy(1, "tracer");
    wait_until(|| inspect()["route_decision"].is_string());
    let before = inspect();
    let mut queue = sse_stream(&format!("{url}/v1/activity?snapshot=true"), EXTERNAL, WAIT);
    assert_eq!(frame(&mut queue)["issues"][0]["issue_id"], issue);
    let event = |reader: &mut BufReader<reqwest::blocking::Response>| loop {
        let packet = frame(reader);
        if packet.get("event").is_some() {
            break packet["event"].clone();
        }
    };
    policy(2, "another");
    let exited = event(&mut queue);
    assert_eq!(exited["membership"], "exited");
    assert_eq!(exited["issue_id"], issue);
    assert_eq!(inspect()["version"], before["version"]);
    assert!(inspect()["route_decision"].is_null());
    assert_eq!(take(EXTERNAL, &before, &before["workflow_revision"]), 409);
    policy(3, "tracer");
    let entered = event(&mut queue);
    assert_eq!(entered["membership"], "entered");
    assert_eq!(entered["issue_id"], issue);
    let current = inspect();
    assert_eq!(current["version"], before["version"]);
    assert_ne!(current["route_decision"], before["route_decision"]);
    assert_eq!(take(EXTERNAL, &before, &before["workflow_revision"]), 409);
    assert_eq!(take(EXTERNAL, &current, &json!(3)), 409);
    assert_eq!(take(USER, &current, &current["workflow_revision"]), 403);
    let output = command()
        .env("SHUNT_EXTERNAL_KEY", EXTERNAL)
        .args([
            "--server",
            &url,
            "workflow",
            "take",
            &issue,
            "complete",
            "--base-version",
            &current["version"].to_string(),
            "--workflow-revision",
            &current["workflow_revision"].to_string(),
            "--route-decision",
            current["route_decision"].as_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(inspect()["workflow_state"], WorkflowStateId::DONE.as_str());
    assert_eq!(event(&mut queue)["membership"], "exited");
}
