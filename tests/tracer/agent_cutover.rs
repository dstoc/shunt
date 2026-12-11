use super::*;
use shunt::workflow::WorkflowStateId;

fn owner_issue_mutation(instance: &deployment::NamedInstance, args: &[&str]) {
    let output = instance
        .cli()
        .args(["--project", "work/default", "issue"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty());
}

#[test]
fn real_runner_selects_second_issue_and_releases_exact_claim() {
    let root = TempDir::new().unwrap();
    let (server, instance) = deployment::NamedInstance::start(root.path(), "work");
    register_fixture_runner_as(&instance.origin, &instance.owner, RUNNER).unwrap();
    let actor = activation::named_actor(&instance, root.path());
    let repo = root.path().join("repo");
    fixture_repository(&repo);
    instance.declare_repo(&repo, "main", "source");
    instance.write_prompt(Uuid::new_v4(), 0, "state agent fixture");
    let first = instance.issue(&["create", "--title", "first candidate"])["issue_id"]
        .as_str()
        .unwrap()
        .to_string();
    let second = instance.issue(&["create", "--title", "second candidate"])["issue_id"]
        .as_str()
        .unwrap()
        .to_string();
    let view = instance.issue(&["show", &first]);
    assert_eq!(view["status"], "ready");
    assert_eq!(view["hold_reason"], "missing_policy");
    assert!(
        http()
            .get(format!("{}/readyz", instance.origin))
            .send()
            .unwrap()
            .status()
            .is_success()
    );

    let source = "package shunt.routing\ndestination := {\"kind\":\"agent\",\"pairs\":[{\"model\":\"local-command\",\"effort\":\"fixed\"}]}";
    let both_routes_published = |second_kind: &str| {
        wait_until_named("both issue destinations published", || {
            instance.issue(&["show", &first])["route"]["kind"] == "agent"
                && instance.issue(&["show", &second])["route"]["kind"] == second_kind
        });
    };
    instance.set_policy(1, source);
    both_routes_published("agent");
    let expected_briefing = shunt::context::briefing::RunBriefing::render(
        shunt::context::briefing::CURRENT_REVISION,
        "default",
        "66978f1f-b3c7-4f83-8af8-a5a69c2b8b0d",
        "Starter",
        "b27b9e16-41d0-486a-90cf-b0681f9a0056",
        "Implement",
    )
    .unwrap();
    let harness = r#"
import json, os, pathlib, subprocess, sys, time, uuid
root = pathlib.Path(sys.argv[1])
expected_briefing = sys.argv[2]
assert pathlib.Path("source/fixture").read_text() == "committed fixture\n"
launch = json.load(sys.stdin)
assert "guidance" not in launch["launch"]
assert launch["launch"]["briefing_revision"] == 2
assert launch["context"]["instructions"] == expected_briefing + "\n\nstate agent fixture"
assert launch["context"]["prompts"][0]["source"] == {
    "builtin": "run_briefing",
    "revision": 2,
    "scope": {"scope": "global"},
    "position": 0,
}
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
assert len(queue) == 2 and all(set(c) == {"issue", "number", "version", "title"} for c in queue)
assert [c["title"] for c in queue] == ["first candidate", "second candidate"]
# Read both candidates before selecting and claiming one.
for candidate in queue:
    issue = candidate["issue"]
    assert agent("show", issue)["title"] == candidate["title"]
    assert agent("comments", issue)["items"] == []
queue_help = subprocess.check_output([os.environ["SHUNT_AGENT_CLI"], "issue", "queue", "--help"], text=True, timeout=5)
assert "type IssueQueue = Array<Candidate>;" in queue_help
assert all(f"\n  {field}:" in queue_help or f"\n  {field}?:" in queue_help for field in queue[0])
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
assert all(f"{field}:" in help_text or f"{field}?:" in help_text for field in c)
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
    let profile = RunnerFixtureProfile {
        name: "provenance",
        slots: 1,
        harness: "fixture-python",
        scopes: &["work/default"],
        pairs: &[("local-command", "fixed")],
        command: &[
            "/usr/bin/python3",
            "-c",
            harness,
            root.path().to_str().unwrap(),
            expected_briefing.body(),
        ],
    };
    let runner = Process(
        runner_config_command(root.path(), &instance.origin, 1, &[profile])
            .spawn()
            .unwrap(),
    );
    let path = root.path().join("agent-run");
    wait_until(|| path.exists());
    let (run, cutoff): (String, i64) = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let history = |instance: &deployment::NamedInstance| {
        deployment::success(instance.instance_cli().args(["agent", "history", &run]))
    };
    assert_eq!(history(&instance)["claims"], json!([]));
    assert_eq!(history(&instance)["activity_cutoff"], cutoff);
    assert_eq!(history(&instance)["stop_pending"], true);
    fs::write(root.path().join("select"), "").unwrap();
    wait_until(|| root.path().join("candidate-read").exists());
    instance.set_policy(
        2,
        r#"package shunt.routing
destination := {"kind":"external_actor","actor":"tracer"} if input.issue.task == "second candidate"
destination := {"kind":"agent","pairs":[{"model":"local-command","effort":"fixed"}]} if input.issue.task != "second candidate""#,
    );
    both_routes_published("external_actor");
    fs::write(root.path().join("rerouted"), "").unwrap();
    wait_until(|| root.path().join("reroute-refused").exists());
    instance.set_policy(3, source);
    both_routes_published("agent");
    fs::write(root.path().join("route-restored"), "").unwrap();
    let path = root.path().join("agent-claim");
    wait_until(|| path.exists());
    let claim = fs::read_to_string(&path).unwrap();
    let claimed = instance.issue(&["show", &second]);
    assert_eq!(claimed["claim"]["id"], claim);
    let task_result = format!("result-{}", Uuid::new_v4());
    let task = json!({"action":"complete","message":task_result}).to_string();
    owner_issue_mutation(
        &instance,
        &[
            "edit",
            &second,
            "--title",
            &task,
            "--base-version",
            &claimed["version"].to_string(),
        ],
    );
    instance.set_policy(4, "");
    fs::write(root.path().join("transition"), "").unwrap();
    wait_until(|| {
        let view = history(&instance);
        view["settlement"]["outcome"] == "progress" && view["stop_pending"] == false
    });
    assert_eq!(
        instance.issue(&["show", &first])["workflow_state"],
        WorkflowStateId::IMPLEMENT.as_str()
    );
    assert_eq!(
        instance.issue(&["show", &second])["workflow_state"],
        WorkflowStateId::DONE.as_str()
    );
    drop(runner);
    let recorded = history(&instance);
    assert_eq!(recorded["harness"], "fixture-python");
    assert_eq!(recorded["profile"], "provenance");
    assert_eq!(recorded["runner_name"], "fixture runner");
    assert_eq!(recorded["claims"].as_array().unwrap().len(), 1);
    assert_eq!(recorded["claims"][0]["outcome"], "transitioned");
    assert!(
        recorded["logs"][0]["text"]
            .as_str()
            .unwrap()
            .contains(&task_result)
    );
    restore::stop_server(server);
    let db = Connection::open(instance.database()).unwrap();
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
    let registry = Connection::open(root.path().join("deployment/registry.sqlite3")).unwrap();
    assert_eq!(
        registry
            .execute(
                "UPDATE deployment_runners SET name='later runner name' WHERE id=?1",
                [recorded["runner"].as_str().unwrap()]
            )
            .unwrap(),
        1
    );
    drop(registry);
    drop(db);

    let (_server, instance) = instance.reopen();
    assert_eq!(history(&instance), recorded);
    let runner_list: Value = http()
        .get(format!("{}/v1/runners", instance.origin))
        .bearer_auth(&instance.owner)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(runner_list[0]["name"], "later runner name");
    instance.set_policy(5, source);
    let origin = &instance.origin;
    let next = blockers::Agent::admit(origin, instance.launch_default_agent());
    let next_claim = next.claim(origin, &first);
    let inspect = |endpoint: &str, claim: &str, key: &str| {
        http()
            .get(format!(
                "{endpoint}/v1/agents/{}/claims/{claim}/workflow",
                next.id()
            ))
            .bearer_auth(key)
            .query(&[("execution_id", next.execution)])
            .send()
            .unwrap()
    };
    assert_eq!(
        inspect(origin, &next_claim, next.key())
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap()["task"],
        "first candidate"
    );
    assert_eq!(inspect(origin, &claim, next.key()).status(), 403);
    assert_eq!(inspect(&instance.url, &next_claim, &actor).status(), 403);
    assert_eq!(
        http()
            .get(format!(
                "{}/v1/projects/default/issues/{first}",
                instance.url
            ))
            .bearer_auth(next.key())
            .send()
            .unwrap()
            .status(),
        403
    );
    quarantine::post(
        &format!(
            "{}/v1/projects/default/issues/{first}/claims/{next_claim}/revoke",
            instance.url
        ),
        &instance.owner,
        json!(null),
    )
    .error_for_status()
    .unwrap();
    assert_eq!(inspect(origin, &next_claim, next.key()).status(), 403);
}

#[test]
fn actor_action_fences_route_and_workflow_revision_even_at_unchanged_issue_version() {
    let root = TempDir::new().unwrap();
    let (_server, instance) = deployment::NamedInstance::start(root.path(), "work");
    let actor = activation::named_actor(&instance, root.path());
    let issue = blockers::named_new_issue(&instance, "actor route fixture");
    let url = &instance.url;
    let workflow = format!("{url}/v1/issues/{issue}/workflow");
    let policy = |base_revision, actor| {
        let source = format!(
            "package shunt.routing\ndestination := {{\"kind\":\"external_actor\",\"actor\":\"{actor}\"}}"
        );
        instance.set_policy(base_revision, &source);
    };
    let inspect = || {
        http()
            .get(&workflow)
            .bearer_auth(&actor)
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
        instance
            .cli()
            .env("SHUNT_API_KEY", key)
            .args([
                "--project",
                "work/default",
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
    let mut queue = sse_stream(&format!("{url}/v1/activity?snapshot=true"), &actor, WAIT);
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
    assert_eq!(take(&actor, &before, &before["workflow_revision"]), 409);
    denied(transition(&actor, &before), "HTTP 403");
    policy(3, "tracer");
    let entered = event(&mut queue);
    assert_eq!(entered["membership"], "entered");
    assert_eq!(entered["issue_id"], issue);
    let current = inspect();
    assert_eq!(current["version"], before["version"]);
    assert_ne!(current["route_decision"], before["route_decision"]);
    assert_eq!(take(&actor, &current, &json!(3)), 409);
    assert_eq!(
        take(&instance.owner, &current, &current["workflow_revision"]),
        403
    );
    let owner_url = format!("{workflow}/complete");
    let body = json!({
        "base_version": current["version"],
        "workflow_revision": current["workflow_revision"],
    });
    assert_eq!(
        quarantine::post(&owner_url, &actor, body.clone()).status(),
        403
    );
    let mut retired_body = body;
    retired_body["route_decision"] = current["route_decision"].clone();
    assert_eq!(
        quarantine::post(&owner_url, &actor, retired_body.clone()).status(),
        422
    );
    assert_eq!(
        quarantine::post(
            &format!("{url}/v1/integration/issues/{issue}/transition/complete"),
            &actor,
            retired_body,
        )
        .status(),
        422
    );
    assert_eq!(inspect(), current);
    denied(transition("sk-she-unconfigured", &current), "HTTP 403");
    let mut stale_workflow = current.clone();
    stale_workflow["workflow_revision"] = json!(3);
    denied(transition(&actor, &stale_workflow), "HTTP 409");
    let output = transition(&actor, &before);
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
    denied(transition(&actor, &before), "HTTP 403");
    assert_eq!(take(&actor, &before, &before["workflow_revision"]), 409);
    assert_eq!(inspect(), accepted);
    assert_eq!(event(&mut queue)["membership"], "exited");
}

#[test]
fn harness_exit_settles_three_live_claims_once() {
    use super::blockers::{named_activity, named_new_issue, run_executor};
    use super::quarantine::{post, stop};

    let root = TempDir::new().unwrap();
    let (_server, instance) = deployment::NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let origin = &instance.origin;
    let issues = ["first", "second", "third"].map(|task| named_new_issue(&instance, task));
    let show = |issue: &str| instance.issue(&["show", issue]);
    wait_until_named("all issues routed before connecting the runner", || {
        issues
            .iter()
            .all(|issue| show(issue)["route"]["kind"] == "agent")
    });

    let (_stream, offer) = instance.launch_default_agent();
    let run = offer["run_id"].as_str().unwrap();
    let key = offer["run_key"].as_str().unwrap();
    let picked = root.path().join("picked");
    let release = root.path().join("release");
    let mut executor = run_executor(
        origin,
        &offer,
        r#"
        cat >/dev/null
        queue=$("$SHUNT_AGENT_CLI" issue queue)
        test "$(printf '%s' "$queue" | jq 'length')" = 3
        candidates=$(printf '%s' "$queue" | jq -ce '.[]')
        while IFS= read -r candidate; do
            "$SHUNT_AGENT_CLI" issue claim --candidate "$candidate" >/dev/null
        done <<EOF
$candidates
EOF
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

    let before = instance.history(run);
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
    let settled = instance.history(run);
    let receipt = &settled["settlement"];
    assert_eq!(receipt["outcome"], "stalled");
    assert_eq!(receipt["process"]["status"], "exited");
    assert_eq!(receipt["process"]["code"], 7);
    let replay: Value = post(
        &format!("{origin}/v1/runs/{run}/finish"),
        key,
        json!({"execution_id":execution,"report":{"process":receipt["process"],"usage":null,"log_status":"complete"}}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    assert_eq!(replay, *receipt);
    assert_eq!(instance.history(run), settled);

    let claims = settled["claims"].as_array().unwrap();
    assert_eq!(claims.len(), 3);
    for (issue, id) in issues.iter().zip(claim_ids) {
        let claim = claims.iter().find(|claim| claim["id"] == id).unwrap();
        assert_eq!(claim["issue_id"], *issue);
        assert_eq!(claim["outcome"], "stalled");
        let view = show(issue);
        assert_eq!(view["strikes"], 1);
        assert!(view["claim"].is_null());
        let stalled: Vec<_> = named_activity(&instance, issue, 0)
            .into_iter()
            .filter(|event| event["kind"] == "claim_stalled")
            .collect();
        assert_eq!(stalled.len(), 1);
        assert_eq!(stalled[0]["claim_id"], id);
        assert_eq!(stalled[0]["run_id"], run);
    }
    stop(origin, run, &execution);
}

#[test]
fn repeated_executor_stalls_park_only_outstanding_claims_and_resume_one_issue() {
    use super::activity::{queue_frame, watch_frames};
    use super::blockers::{
        Agent, assert_no_offer, named_activity, named_new_issue, run_executor, set,
    };
    use super::quarantine::{post, stop};
    use reqwest::Method;

    let root = TempDir::new().unwrap();
    let (server, instance) = deployment::NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let actor = activation::named_actor(&instance, root.path());
    let origin = &instance.origin;
    let first = named_new_issue(&instance, "first stalled claim");
    let second = named_new_issue(&instance, "second stalled claim");
    let show = |issue: &str| instance.issue(&["show", issue]);
    let issue_path = |issue: &str| format!("{}/v1/projects/default/issues/{issue}", instance.url);
    let mut last = None;

    for strike in 1..=3 {
        let peer = (strike == 3).then(|| named_new_issue(&instance, "explicitly revoked claim"));
        let expected = if peer.is_some() { "3" } else { "2" };
        let mut targets = vec![first.as_str(), second.as_str()];
        targets.extend(peer.as_deref());
        wait_until_named("remaining issues routed before the next run", || {
            targets
                .iter()
                .all(|issue| show(issue)["route"]["kind"] == "agent")
        });

        let (stream, offer) = instance.launch_default_agent();
        let run = offer["run_id"].as_str().unwrap();
        let key = offer["run_key"].as_str().unwrap();
        let picked = root.path().join(format!("picked-{strike}.json"));
        let release = root.path().join(format!("release-{strike}"));
        let mut executor = run_executor(
            origin,
            &offer,
            r#"
            cat >/dev/null
            queue=$("$SHUNT_AGENT_CLI" issue queue)
            test "$(printf '%s' "$queue" | jq 'length')" = "$3"
            candidates=$(printf '%s' "$queue" | jq -ce '.[]')
            while IFS= read -r candidate; do
                "$SHUNT_AGENT_CLI" issue claim --candidate "$candidate" >/dev/null
            done <<EOF
$candidates
EOF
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
                assert_eq!(
                    set(
                        &instance.url,
                        Method::PUT,
                        dependent,
                        prerequisite,
                        &instance.owner
                    ),
                    204
                );
                assert_eq!(show(dependent)["status"], "claimed");
            }
            let claim = show(peer)["claim"]["id"].as_str().unwrap().to_owned();
            assert_eq!(
                post(
                    &format!("{}/claims/{claim}/revoke", issue_path(peer)),
                    &instance.owner,
                    json!(null)
                )
                .status(),
                204
            );
            assert_eq!(show(peer)["status"], "blocked");
        }

        fs::write(release, "").unwrap();
        assert!(executor.wait_for_exit().success());
        let history = instance.history(run);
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
            "process":history["settlement"]["process"], "usage":null, "log_status":"complete"
        }});
        let replay: Value = post(&format!("{origin}/v1/runs/{run}/finish"), key, finish)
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
                    &format!("{}/resume", issue_path(&second)),
                    &instance.owner,
                    json!({"base_version":blocked["version"]}),
                )
                .status(),
                409
            );
            assert_eq!(
                set(
                    &instance.url,
                    Method::DELETE,
                    &second,
                    &peer,
                    &instance.owner
                ),
                204
            );
            last = Some((
                run.to_owned(),
                key.to_owned(),
                history,
                candidates[0].clone(),
                peer,
            ));
        }
        stop(origin, run, &execution);
        drop(stream);
    }

    let (_run, retired_key, mut history, stale, peer) = last.unwrap();
    history["stop_pending"] = json!(false);
    for issue in [&first, &second] {
        let current = show(issue);
        assert_eq!(current["status"], "parked");
        assert_eq!(current["hold_reason"], "retry_parked");
    }
    assert_no_offer(instance.availability(RUNNER, Duration::from_millis(250)));
    let inspect = |issue: &str| -> Value {
        http()
            .get(format!("{}/v1/issues/{issue}/workflow", instance.url))
            .bearer_auth(&actor)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    instance.set_policy(
        2,
        r#"package shunt.routing
destination := {"kind":"external_actor","actor":"tracer"}"#,
    );
    let sentinel = named_new_issue(&instance, "eligible actor queue control");
    wait_until(|| inspect(&sentinel)["route_decision"].is_string());
    let mut watcher = instance.cli();
    watcher
        .env("SHUNT_API_KEY", &actor)
        .env("SHUNT_PROJECT", "work/default")
        .args(["issue", "watch", "--queue", "--snapshot"]);
    let (watch, frames) = watch_frames(watcher);
    let snapshot = queue_frame(&frames);
    let issues = snapshot["issues"].as_array().unwrap();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0]["issue_id"], sentinel);
    drop(watch);

    let parked_workflow = inspect(&first);
    assert!(parked_workflow["route_decision"].is_null());
    assert_eq!(parked_workflow["available_actions"], json!([]));
    instance.set_policy(
        3,
        &format!(
            r#"package shunt.routing
default destination := {{"kind":"agent","pairs":[{{"model":"local-command","effort":"fixed"}}]}}
destination := {{"kind":"external_actor","actor":"tracer"}} if input.issue.id == "{sentinel}""#
        ),
    );
    let version = show(&first)["version"].as_i64().unwrap();
    let resume = |issue: &str, key: &str, observed| {
        post(
            &format!("{}/resume", issue_path(issue)),
            key,
            json!({"base_version":observed}),
        )
        .status()
    };
    for key in [RUNNER, &actor, &retired_key] {
        assert_eq!(resume(&first, key, version), 403);
    }
    assert_eq!(resume(&first, &instance.owner, version - 1), 409);
    assert_eq!(
        resume(
            &peer,
            &instance.owner,
            show(&peer)["version"].as_i64().unwrap()
        ),
        409
    );
    owner_issue_mutation(
        &instance,
        &["resume", &first, "--base-version", &version.to_string()],
    );
    assert_eq!(resume(&first, &instance.owner, version), 409);
    assert_eq!(show(&first)["version"], version + 1);
    assert_eq!(show(&first)["strikes"], 0);
    assert_eq!(show(&second)["status"], "parked");

    let next = Agent::admit(origin, instance.launch_default_agent());
    assert_eq!(next.pickup(origin, next.request(stale)).status(), 409);
    assert_eq!(next.queue(origin).len(), 1);
    let claim = next.claim(origin, &first);
    assert_eq!(
        post(
            &format!("{}/claims/{claim}/revoke", issue_path(&first)),
            &instance.owner,
            json!(null)
        )
        .status(),
        204
    );
    assert_eq!(next.finish(origin, 0)["outcome"], "completed");
    next.stop(origin);
    assert_eq!(show(&first)["strikes"], 0);
    assert_eq!(
        named_activity(&instance, &first, 0)
            .iter()
            .filter(|event| event["kind"] == "claim_stalled")
            .count(),
        3
    );

    assert_eq!(instance.issue(&["show", &second])["status"], "parked");
    assert_eq!(instance.issue(&["show", &first])["strikes"], 0);
    restore::stop_server(server);
    let db = Connection::open(instance.database()).unwrap();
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
