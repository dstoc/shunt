use super::*;
use shunt::workflow::WorkflowStateId;

#[test]
fn real_runner_selects_second_issue_and_releases_exact_claim() {
    let fixture = Fixture::new();
    let (server, url) = fixture.server("state agent fixture");
    declare_fixture_repository(&url, &fixture.repo, "main", "source");
    let first = cli(&url, &["create", "--title", "first candidate"])["issue_id"]
        .as_str()
        .unwrap()
        .to_string();
    let second = cli(&url, &["create", "--title", "second candidate"])["issue_id"]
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
assert pathlib.Path("source/fixture").read_text() == "committed fixture\n"
launch = json.load(sys.stdin)
assert launch["launch"]["guidance"] == "state agent fixture"
assert launch["launch"]["workflow_revision"] == 2
assert launch["launch"]["model"] == "local-command"
assert launch["launch"]["harness"] == "fixture-python"
assert launch["launch"]["runner_name"] == "fixture runner"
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
    return json.loads(subprocess.check_output([os.environ["SHUNT_AGENT_CLI"], "issue", *args], timeout=5))
def denied_inspection(issue, **env):
    result = subprocess.run(
        [os.environ["SHUNT_AGENT_CLI"], "issue", "actions", issue],
        env=dict(os.environ, **env), capture_output=True, timeout=5,
    )
    assert result.returncode and b"HTTP 403" in result.stderr and not result.stdout
signal("agent-run", json.dumps([os.environ["SHUNT_AGENT_RUN"], launch["activity_cutoff"]]))
wait("select")
queue = agent("queue")
assert len(queue) == 2 and all(set(c) == {"issue", "number", "version"} for c in queue)
queue_help = subprocess.check_output([os.environ["SHUNT_AGENT_CLI"], "issue", "queue", "--help"], text=True, timeout=5)
assert "type IssueQueue = Array<Candidate>;" in queue_help
assert all(f"\n  {field}:" in queue_help for field in queue[0])
c = queue[1]
signal("candidate-read", c["issue"])
wait("rerouted")
request = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee"
args = ("claim", "--candidate", json.dumps(c), "--request-id", request)
def denied_claim(*args):
    rejected = subprocess.run([os.environ["SHUNT_AGENT_CLI"], "issue", *args], capture_output=True, timeout=5)
    assert rejected.returncode and b"HTTP 409" in rejected.stderr and not rejected.stdout
denied_claim(*args)
assert all(row["issue"] != c["issue"] for row in agent("queue"))
signal("reroute-refused", "")
wait("route-restored")
assert c == agent("queue")[1]
stale = dict(c, version=c["version"] + 1)
denied_claim("claim", "--candidate", json.dumps(stale), "--request-id", request)
claim = agent(*args)
assert claim == agent(*args)
denied_claim("claim", "--candidate", json.dumps(queue[0]), "--request-id", request)
help_text = subprocess.check_output([os.environ["SHUNT_AGENT_CLI"], "issue", "claim", "--help"], text=True, timeout=5)
assert all(f"{field}:" in help_text for field in c)
assert isinstance(claim, str) and "type ClaimId = string;" in help_text
before = agent("actions", c["issue"])
assert "route_decision" not in before
assert before["issue_id"] == c["issue"] and before["version"] == c["version"]
assert before["state_entry_version"] == 1
denied_inspection(queue[0]["issue"])
denied_inspection(c["issue"], SHUNT_AGENT_EXECUTION=str(uuid.uuid4()))
env = dict(os.environ)
del env["SHUNT_AGENT_EXECUTION"]
partial = subprocess.run(
    [os.environ["SHUNT_AGENT_CLI"], "issue", "actions", c["issue"]],
    env=env, capture_output=True, timeout=5,
)
assert partial.returncode and b"configure SHUNT_AGENT_EXECUTION" in partial.stderr and not partial.stdout
signal("agent-claim", claim)
wait("transition")
observation = agent("actions", c["issue"])
assert observation["issue_id"] == before["issue_id"]
assert observation["state_entry_version"] == before["state_entry_version"]
assert observation["version"] == before["version"] + 1
instruction = json.loads(observation["task"])
assert instruction["action"] in observation["available_actions"]
args = ("transition", c["issue"], instruction["action"], "--base-version", str(observation["version"]),
        "--workflow-revision", str(observation["workflow_revision"]))
receipt = agent(*args)
assert receipt == agent(*args)
transition_help = subprocess.check_output([os.environ["SHUNT_AGENT_CLI"], "issue", "transition", "--help"], text=True, timeout=5)
assert all(f"\n  {field}:" in transition_help for field in receipt)
denied_inspection(c["issue"])
print(instruction["message"])
"#;
    let declaration = fixture.root.path().join("provenance-runner.json");
    let mut capabilities =
        serde_json::to_value(shunt::runner_declaration::Declaration::local_command()).unwrap();
    capabilities["groups"][0]["pairs"][0]["harness"] = json!("fixture-python");
    fs::write(&declaration, serde_json::to_vec(&capabilities).unwrap()).unwrap();
    let runner = Process(
        runner_command(&url)
            .arg("--declaration")
            .arg(declaration)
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
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", url)
            .args(["agent", "history", &run])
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
    wait_until(|| fixture.root.path().join("candidate-read").exists());
    install(
        2,
        r#"package shunt.routing
destination := {"kind":"external_actor","actor":"tracer"} if input.issue.task == "second candidate"
destination := {"kind":"agent"} if input.issue.task != "second candidate""#,
    );
    both_routes_published();
    fs::write(fixture.root.path().join("rerouted"), "").unwrap();
    wait_until(|| fixture.root.path().join("reroute-refused").exists());
    install(3, source);
    both_routes_published();
    fs::write(fixture.root.path().join("route-restored"), "").unwrap();
    let path = fixture.root.path().join("agent-claim");
    wait_until(|| path.exists());
    let claim = fs::read_to_string(&path).unwrap();
    let claimed = cli(&url, &["show", &second]);
    assert_eq!(claimed["claim"]["id"], claim);
    let task_result = format!("result-{}", Uuid::new_v4());
    let task = json!({"action":"complete","message":task_result}).to_string();
    let edited = command()
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", &url)
        .args(["issue", "edit", &second, "--task", &task])
        .args(["--base-version", &claimed["version"].to_string()])
        .output()
        .unwrap();
    assert!(
        edited.status.success(),
        "{}",
        String::from_utf8_lossy(&edited.stderr)
    );
    install(4, "");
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
    assert_eq!(recorded["harness"], "fixture-python");
    assert_eq!(recorded["runner_name"], "fixture runner");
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
            assert_eq!(events, 3, "{kind}");
        }
    }
    // The public API has no rename command. Changing the registry label in
    // this offline fixture proves historical reads do not join the live name.
    assert_eq!(
        db.execute(
            "UPDATE runners SET name='later runner name' WHERE id=?1",
            [recorded["runner"].as_str().unwrap()]
        )
        .unwrap(),
        1
    );
    drop(db);

    let (_server, url) = fixture.server("");
    assert_eq!(history(&url), recorded);
    let runner_list: Value = http()
        .get(format!("{url}/v1/runners"))
        .bearer_auth(USER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(runner_list[0]["name"], "later runner name");
    http()
        .put(format!("{url}/v1/policy"))
        .bearer_auth(USER)
        .json(&json!({"base_revision":5,"source":source}))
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
    let issue = cli(&url, &["create", "--title", "actor route fixture"])["issue_id"]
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
            .post(format!(
                "{url}/v1/integration/issues/{issue}/transition/complete"
            ))
            .bearer_auth(key)
            .json(&json!({"base_version":view["version"],"workflow_revision":revision}))
            .send()
            .unwrap()
            .status()
            .as_u16()
    };
    let transition = |key: &str, observed: &Value| {
        command()
            .env("SHUNT_API_KEY", key)
            .env("SHUNT_SERVER", &url)
            .args([
                "issue",
                "transition",
                &issue,
                "complete",
                "--base-version",
                &observed["version"].to_string(),
                "--workflow-revision",
                &observed["workflow_revision"].to_string(),
            ])
            .output()
            .unwrap()
    };
    let denied = |output: std::process::Output, message: &str| {
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(message),
            "{output:?}"
        );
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
    assert_eq!(inspect().get("route_decision"), Some(&Value::Null));
    assert_eq!(take(EXTERNAL, &before, &before["workflow_revision"]), 409);
    denied(transition(EXTERNAL, &before), "HTTP 409");
    policy(3, "tracer");
    let entered = event(&mut queue);
    assert_eq!(entered["membership"], "entered");
    assert_eq!(entered["issue_id"], issue);
    let current = inspect();
    assert_eq!(current["version"], before["version"]);
    assert_ne!(current["route_decision"], before["route_decision"]);
    assert_eq!(take(EXTERNAL, &current, &json!(3)), 409);
    assert_eq!(take(USER, &current, &current["workflow_revision"]), 403);
    let owner_url = format!("{workflow}/complete");
    let body = json!({
        "base_version": current["version"],
        "workflow_revision": current["workflow_revision"],
    });
    assert_eq!(
        quarantine::post(&owner_url, EXTERNAL, body.clone()).status(),
        403
    );
    let mut retired_body = body;
    retired_body["route_decision"] = current["route_decision"].clone();
    assert_eq!(
        quarantine::post(&owner_url, EXTERNAL, retired_body.clone()).status(),
        422
    );
    assert_eq!(
        quarantine::post(
            &format!("{url}/v1/integration/issues/{issue}/transition/complete"),
            EXTERNAL,
            retired_body,
        )
        .status(),
        422
    );
    assert_eq!(inspect(), current);
    denied(transition("sk-she-unconfigured", &current), "HTTP 403");
    let mut stale_workflow = current.clone();
    stale_workflow["workflow_revision"] = json!(3);
    denied(transition(EXTERNAL, &stale_workflow), "HTTP 409");
    let output = transition(EXTERNAL, &before);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let transitioned: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(transitioned.get("route_decision").is_none());
    let accepted = inspect();
    assert_eq!(accepted["workflow_state"], WorkflowStateId::DONE.as_str());
    assert_eq!(
        accepted["version"],
        current["version"].as_i64().unwrap() + 1
    );
    denied(transition(EXTERNAL, &before), "HTTP 409");
    assert_eq!(inspect(), accepted);
    assert_eq!(event(&mut queue)["membership"], "exited");
}

#[test]
fn harness_exit_settles_three_live_claims_once() {
    use super::blockers::{issue_activity, new_issue, run_executor};
    use super::declarations::{agent_history, install_agent_policy, launch_fixture};
    use super::quarantine::{post, stop};

    let fixture = Fixture::new();
    let (_server, url) = fixture.server("");
    install_agent_policy(&url);
    let issues = ["first", "second", "third"].map(|task| new_issue(&url, task));
    let show = |issue: &str| cli(&url, &["show", issue]);
    wait_until(|| {
        issues
            .iter()
            .all(|issue| show(issue)["hold_reason"].is_null())
    });

    let (_stream, offer) = launch_fixture(&url);
    let run = offer["run_id"].as_str().unwrap();
    let key = offer["run_key"].as_str().unwrap();
    let picked = fixture.root.path().join("picked");
    let release = fixture.root.path().join("release");
    let mut executor = run_executor(
        &url,
        &offer,
        r#"
        cat >/dev/null
        queue=$("$SHUNT_AGENT_CLI" issue queue)
        test "$(printf '%s' "$queue" | jq 'length')" = 3
        for candidate in $(printf '%s' "$queue" | jq -c '.[]'); do
            "$SHUNT_AGENT_CLI" issue claim --candidate "$candidate" >/dev/null
        done
        touch "$1"
        for attempt in $(seq 1 200); do
            if test -f "$2"; then exit 7; fi
            sleep 0.05
        done
        exit 9
        "#,
        &[&picked, &release],
    );
    let execution = executor.execution_id();
    wait_until(|| picked.is_file());

    let before = agent_history(&url, run);
    assert!(before["settlement"].is_null());
    let live = before["claims"].as_array().unwrap();
    assert_eq!(live.len(), 3);
    let claim_ids = issues.each_ref().map(|issue| {
        let view = show(issue);
        assert_eq!(view["status"], "claimed");
        assert_eq!(view["strikes"], 0);
        let claim = live
            .iter()
            .find(|claim| claim["issue_id"] == *issue)
            .unwrap();
        assert!(claim["outcome"].is_null());
        assert_eq!(view["claim"]["id"], claim["id"]);
        claim["id"].clone()
    });

    fs::write(release, "").unwrap();
    assert!(executor.wait_for_exit().success());
    let settled = agent_history(&url, run);
    let receipt = &settled["settlement"];
    assert_eq!(receipt["outcome"], "stalled");
    assert_eq!(receipt["process"]["status"], "exited");
    assert_eq!(receipt["process"]["code"], 7);
    let replay: Value = post(
        &format!("{url}/v1/runs/{run}/finish"),
        key,
        json!({"execution_id":execution,"report":{"process":receipt["process"],"usage":null}}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    assert_eq!(replay, *receipt);
    assert_eq!(agent_history(&url, run), settled);

    let claims = settled["claims"].as_array().unwrap();
    assert_eq!(claims.len(), 3);
    for (issue, id) in issues.iter().zip(claim_ids) {
        let claim = claims.iter().find(|claim| claim["id"] == id).unwrap();
        assert_eq!(claim["issue_id"], *issue);
        assert_eq!(claim["outcome"], "stalled");
        let view = show(issue);
        assert_eq!(view["strikes"], 1);
        assert!(view["claim"].is_null());
        let stalled: Vec<_> = issue_activity(&url, issue, 0)
            .into_iter()
            .filter(|event| event["kind"] == "claim_stalled")
            .collect();
        assert_eq!(stalled.len(), 1);
        assert_eq!(stalled[0]["claim_id"], id);
        assert_eq!(stalled[0]["run_id"], run);
    }
    stop(&url, run, &execution);
}

#[test]
fn repeated_executor_stalls_park_only_outstanding_claims_and_resume_one_issue() {
    use super::activity::{actor_queue, queue_frame};
    use super::blockers::{
        Agent, assert_no_available_work, issue_activity, new_issue, run_executor, set,
    };
    use super::declarations::{agent_history, install_agent_policy, launch_fixture};
    use super::quarantine::{post, stop};
    use reqwest::Method;

    let mut fixture = Fixture::new();
    let (server, url) = fixture.server("");
    install_agent_policy(&url);
    let first = new_issue(&url, "first stalled claim");
    let second = new_issue(&url, "second stalled claim");
    let show = |issue: &str| cli(&url, &["show", issue]);
    let mut last = None;

    for strike in 1..=3 {
        let peer = (strike == 3).then(|| new_issue(&url, "explicitly revoked claim"));
        let expected = if peer.is_some() { "3" } else { "2" };
        let mut targets = vec![first.as_str(), second.as_str()];
        targets.extend(peer.as_deref());
        wait_until(|| {
            targets
                .iter()
                .all(|issue| show(issue)["hold_reason"].is_null())
        });

        let (stream, offer) = launch_fixture(&url);
        let run = offer["run_id"].as_str().unwrap();
        let key = offer["run_key"].as_str().unwrap();
        let picked = fixture.root.path().join(format!("picked-{strike}.json"));
        let release = fixture.root.path().join(format!("release-{strike}"));
        let mut executor = run_executor(
            &url,
            &offer,
            r#"
            cat >/dev/null
            queue=$("$SHUNT_AGENT_CLI" issue queue)
            test "$(printf '%s' "$queue" | jq 'length')" = "$3"
            for candidate in $(printf '%s' "$queue" | jq -c '.[]'); do
                "$SHUNT_AGENT_CLI" issue claim --candidate "$candidate" >/dev/null
            done
            printf '%s' "$queue" > "$1.tmp"
            mv "$1.tmp" "$1"
            for attempt in $(seq 1 200); do
                if test -f "$2"; then
                    if test "$3" = 3; then kill -TERM "$$"; fi
                    exit 7
                fi
                sleep 0.05
            done
            exit 9
            "#,
            &[&picked, &release, Path::new(expected)],
        );
        let execution = executor.execution_id();
        wait_until(|| picked.is_file());
        let candidates: Value = serde_json::from_slice(&fs::read(&picked).unwrap()).unwrap();

        if let Some(peer) = &peer {
            for (dependent, prerequisite) in [(peer, &first), (&second, peer)] {
                assert_eq!(set(&url, Method::PUT, dependent, prerequisite, USER), 204);
                assert_eq!(show(dependent)["status"], "claimed");
            }
            let claim = show(peer)["claim"]["id"].as_str().unwrap().to_owned();
            assert_eq!(
                post(
                    &format!("{url}/v1/issues/{peer}/claims/{claim}/revoke"),
                    USER,
                    json!(null)
                )
                .status(),
                204
            );
            assert_eq!(show(peer)["status"], "blocked");
        }

        fs::write(release, "").unwrap();
        assert!(executor.wait_for_exit().success());
        let history = agent_history(&url, run);
        assert_eq!(history["settlement"]["outcome"], "stalled");
        if peer.is_some() {
            assert_eq!(history["settlement"]["process"]["status"], "interrupted");
        } else {
            assert_eq!(history["settlement"]["process"]["code"], 7);
        }
        let claims = history["claims"].as_array().unwrap();
        assert_eq!(claims.len(), targets.len());
        let outcome = |issue: &str| {
            &claims
                .iter()
                .find(|claim| claim["issue_id"] == issue)
                .unwrap()["outcome"]
        };
        for issue in [&first, &second] {
            assert_eq!(outcome(issue), "stalled");
        }
        if let Some(peer) = &peer {
            assert_eq!(outcome(peer), "revoked");
            assert_eq!(show(peer)["strikes"], 0);
        }
        let finish = json!({"execution_id":execution,"report":{
            "process":history["settlement"]["process"], "usage":null
        }});
        let replay: Value = post(&format!("{url}/v1/runs/{run}/finish"), key, finish)
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(replay, history["settlement"]);
        for issue in [&first, &second] {
            let current = show(issue);
            assert_eq!(current["strikes"], strike);
            assert!(current["claim"].is_null());
        }
        assert_eq!(history["stop_pending"], true);
        if let Some(peer) = peer {
            let blocked = show(&second);
            assert_eq!(blocked["status"], "blocked");
            assert_eq!(
                post(
                    &format!("{url}/v1/issues/{second}/resume"),
                    USER,
                    json!({"base_version":blocked["version"]}),
                )
                .status(),
                409
            );
            assert_eq!(set(&url, Method::DELETE, &second, &peer, USER), 204);
            last = Some((
                run.to_owned(),
                key.to_owned(),
                history,
                candidates[0].clone(),
                peer,
            ));
        }
        stop(&url, run, &execution);
        drop(stream);
    }

    let (run, retired_key, mut history, stale, peer) = last.unwrap();
    history["stop_pending"] = json!(false);
    for issue in [&first, &second] {
        let current = show(issue);
        assert_eq!(current["status"], "parked");
        assert_eq!(current["hold_reason"], "retry_parked");
    }
    assert_no_available_work(&url);
    let replace_policy = |base, source: &str| {
        http()
            .put(format!("{url}/v1/policy"))
            .bearer_auth(USER)
            .json(&json!({"base_revision":base,"source":source}))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
    };
    let inspect = |issue: &str| -> Value {
        http()
            .get(format!("{url}/v1/issues/{issue}/workflow"))
            .bearer_auth(EXTERNAL)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    replace_policy(
        2,
        r#"package shunt.routing
destination := {"kind":"external_actor","actor":"tracer"}"#,
    );
    let sentinel = new_issue(&url, "eligible actor queue control");
    wait_until(|| inspect(&sentinel)["route_decision"].is_string());
    let (watch, frames) = actor_queue(&url, &["--snapshot"]);
    let snapshot = queue_frame(&frames);
    let issues = snapshot["issues"].as_array().unwrap();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0]["issue_id"], sentinel);
    drop(watch);

    let parked_workflow = inspect(&first);
    assert!(parked_workflow["route_decision"].is_null());
    assert_eq!(parked_workflow["available_actions"], json!([]));
    replace_policy(
        3,
        &format!(
            r#"package shunt.routing
default destination := {{"kind":"agent"}}
destination := {{"kind":"external_actor","actor":"tracer"}} if input.issue.id == "{sentinel}""#
        ),
    );
    let version = show(&first)["version"].as_i64().unwrap();
    let resume = |issue: &str, key: &str, observed| {
        post(
            &format!("{url}/v1/issues/{issue}/resume"),
            key,
            json!({"base_version":observed}),
        )
        .status()
    };
    for key in [RUNNER, EXTERNAL, &retired_key] {
        assert_eq!(resume(&first, key, version), 403);
    }
    assert_eq!(resume(&first, USER, version - 1), 409);
    assert_eq!(
        resume(&peer, USER, show(&peer)["version"].as_i64().unwrap()),
        409
    );
    let resumed = command()
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", &url)
        .args([
            "issue",
            "resume",
            &first,
            "--base-version",
            &version.to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    assert_eq!(resume(&first, USER, version), 409);
    assert_eq!(show(&first)["version"], version + 1);
    assert_eq!(show(&first)["strikes"], 0);
    assert_eq!(show(&second)["status"], "parked");

    let next = Agent::start(&url);
    assert_eq!(next.pickup(&url, next.request(stale)).status(), 409);
    assert_eq!(next.queue(&url).len(), 1);
    let claim = next.claim(&url, &first);
    assert_eq!(
        post(
            &format!("{url}/v1/issues/{first}/claims/{claim}/revoke"),
            USER,
            json!(null)
        )
        .status(),
        204
    );
    assert_eq!(next.finish(&url, 0)["outcome"], "completed");
    next.stop(&url);
    assert_eq!(show(&first)["strikes"], 0);
    assert_eq!(
        issue_activity(&url, &first, 0)
            .iter()
            .filter(|event| event["kind"] == "claim_stalled")
            .count(),
        3
    );

    fixture.db = super::restore::restore_copy(&fixture, server).join("shunt.sqlite");
    let (server, restored) = fixture.server("");
    assert_eq!(agent_history(&restored, &run), history);
    assert_eq!(cli(&restored, &["show", &second])["status"], "parked");
    assert_eq!(cli(&restored, &["show", &first])["strikes"], 0);
    assert_no_available_work(&restored);
    super::restore::stop_server(server);
    let db = rusqlite::Connection::open(&fixture.db).unwrap();
    let mut query = db
        .prepare(
            "SELECT issue_id,issue_version,actor FROM activity
        WHERE issue_id IN (?1,?2) AND kind='issue_retry_resumed' ORDER BY sequence",
        )
        .unwrap();
    let renewed = query
        .query_map(rusqlite::params![first, second], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(renewed, [(first, version + 1, "user".to_owned())]);
}
