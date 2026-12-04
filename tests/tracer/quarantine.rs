use super::blockers::{issue_activity, new_issue, run_executor, set};
use super::*;

fn invoke(url: &str, credential: &str, key: &str, args: &[&str]) -> std::process::Output {
    command()
        .env(credential, key)
        .args(["--server", url])
        .args(args)
        .output()
        .unwrap()
}
fn ok(output: std::process::Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    if output.stdout.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&output.stdout).unwrap()
    }
}
pub(super) fn run_cli(url: &str, key: &str, args: &[&str]) -> Value {
    let mut full = vec!["run"];
    full.extend_from_slice(args);
    ok(invoke(url, "SHUNT_RUN_KEY", key, &full))
}
pub(super) fn post(url: &str, key: &str, body: Value) -> reqwest::blocking::Response {
    http()
        .post(url)
        .bearer_auth(key)
        .json(&body)
        .send()
        .unwrap()
}
pub(super) fn stop(url: &str, run: &str, execution: &str) {
    post(
        &format!("{url}/v1/runs/{run}/ownership"),
        RUNNER,
        json!({"execution_id":execution,"observation":"stopped"}),
    )
    .error_for_status()
    .unwrap();
}

fn admit_agent(url: &str) -> (BufReader<reqwest::blocking::Response>, Value, Uuid) {
    super::declarations::install_agent_policy(url);
    let (stream, agent) = super::declarations::launch_fixture(url);
    let run = agent["run_id"].as_str().unwrap();
    let key = agent["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    post(
        &format!("{url}/v1/runs/{run}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    (stream, agent, execution)
}

fn queue(url: &str, agent: &Value, execution: Uuid) -> Vec<Value> {
    let run = agent["run_id"].as_str().unwrap();
    http()
        .get(format!("{url}/v1/agents/{run}/queue"))
        .bearer_auth(agent["run_key"].as_str().unwrap())
        .query(&[("execution_id", execution)])
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap()
}

fn claim_issue(url: &str, agent: &Value, execution: Uuid, issue: &str) -> String {
    let candidate = queue(url, agent, execution)
        .into_iter()
        .find(|candidate| candidate["issue"] == issue)
        .expect("issue is available to this agent");
    let run = agent["run_id"].as_str().unwrap();
    let claim: String = post(
        &format!("{url}/v1/agents/{run}/claims"),
        agent["run_key"].as_str().unwrap(),
        json!({"execution_id":execution,"request":Uuid::new_v4(),"candidate":candidate}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    format!("{url}/v1/agents/{run}/claims/{claim}")
}

#[test]
fn confirmed_handoff_survives_both_finish_reject_orders_with_scoped_replay() {
    for reject_first in [true, false] {
        let f = Fixture::new();
        let (server, url) = f.server("");
        let parent = new_issue(&url, "parent");
        let (_stream, a) = assignment(&url);
        let run = a["run_id"].as_str().unwrap();
        let key = a["run_key"].as_str().unwrap();
        let release = f.root.path().join("release");
        let started = f.root.path().join("started");
        let script = "cat >/dev/null; cp \"$3\" \"$SHUNT_USAGE_FILE\"; echo first-handoff-stdout; echo first-handoff-stderr >&2; touch \"$1\"; for i in $(seq 1 400); do if test -f \"$2\"; then exit 7; fi; sleep 0.05; done; exit 98";
        let raw = json!({"input_tokens":0,"output_tokens":"unknown","scope":"per_attempt"});
        let usage_file = f.root.path().join("usage.json");
        fs::write(&usage_file, raw.to_string()).unwrap();
        let mut harness = run_executor(&url, &a, script, &[&started, &release, &usage_file]);
        let execution_id = harness.execution_id();
        let owner = execution_id.as_str();
        wait_until(|| started.exists());
        let req = Uuid::new_v4().to_string();
        let propose = [
            "propose",
            run,
            "--execution-id",
            owner,
            "--request-id",
            &req,
            "--task",
            "review me",
            "--blocks-parent",
        ];
        let child = run_cli(&url, key, &propose)["issue_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(run_cli(&url, key, &propose)["issue_id"], child);
        let proposed = cli(&url, &["show", &child]);
        assert_eq!(proposed["status"], "quarantined");
        assert!(proposed["workflow_state"].is_null());
        assert!(proposed["run"].is_null());
        assert_eq!(proposed["proposal"]["creator_run"], run);
        let child_events = issue_activity(&url, &child, 0);
        assert_eq!(child_events.len(), 1);
        assert_eq!(child_events[0]["actor"], "run");
        assert!(child_events[0]["run_id"].is_null());
        assert!(!child_events[0].to_string().contains(&parent));
        let parent_events = issue_activity(&url, &parent, 0);
        let link = parent_events.last().unwrap();
        assert_eq!(link["kind"], "blocking_relations_added");
        assert_eq!(link["sequence"], child_events[0]["sequence"]);
        assert_eq!(link["actor"], run);
        assert_eq!(link["run_id"], run);
        let inspected = run_cli(&url, key, &["inspect", run]);
        let base = inspected["version"].to_string();
        assert_eq!(
            inspected["effective_blockers"],
            json!([{"issue_id":child,"canonical_issue_id":child}])
        );
        let handoff = [
            "handoff",
            run,
            "--execution-id",
            owner,
            "--base-version",
            &base,
        ];
        let confirmed = run_cli(&url, key, &handoff);
        assert_eq!(confirmed["blockers"], inspected["effective_blockers"]);
        let cursor = issue_activity(&url, &parent, 0).last().unwrap()["sequence"]
            .as_i64()
            .unwrap();
        assert_eq!(run_cli(&url, key, &handoff), confirmed);
        let before = cli(&url, &["show", &parent]);
        let reject = || {
            ok(invoke(
                &url,
                "SHUNT_USER_KEY",
                USER,
                &["issue", "reject", &child, "--base-version", "1"],
            ));
            assert_eq!(cli(&url, &["show", &child])["status"], "rejected");
        };
        if reject_first {
            reject();
            let live = cli(&url, &["show", &parent]);
            assert_eq!(live["status"], "running");
            assert_eq!(live["blockers"][0]["withdrawn"], true);
            assert_eq!(run_cli(&url, key, &handoff), confirmed);
        }
        fs::write(&release, "go").unwrap();
        assert!(harness.wait_for_exit().success());
        if !reject_first {
            let blocked = cli(&url, &["show", &parent]);
            assert_eq!(blocked["status"], "blocked");
            reject();
        }
        let settled = cli(&url, &["show", &parent]);
        assert_eq!(
            settled["version"].as_i64(),
            Some(before["version"].as_i64().unwrap() + 2)
        );
        assert_eq!(
            settled["state_entry_version"],
            before["state_entry_version"]
        );
        assert_eq!(settled["run"]["result"]["outcome"], "progress");
        assert_eq!(settled["run"]["result"]["process"]["code"], 7);
        assert_eq!(settled["strikes"], 0);
        assert_eq!(settled["run"]["stop_pending"], true);
        assert_eq!(settled["run"]["handoff"], confirmed);
        assert!(
            !invoke(
                &url,
                "SHUNT_RUN_KEY",
                key,
                &[
                    "run",
                    "handoff",
                    run,
                    "--execution-id",
                    owner,
                    "--base-version",
                    &base
                ]
            )
            .status
            .success()
        );
        drop(server);
        let (_server, url) = f.server("");
        let replay = issue_activity(&url, &parent, cursor);
        let kinds: Vec<_> = replay
            .iter()
            .map(|event| event["kind"].as_str().unwrap())
            .collect();
        let expected = if reject_first {
            [
                "blocker_resolution_changed",
                "log_appended",
                "log_appended",
                "run_finished",
            ]
        } else {
            [
                "log_appended",
                "log_appended",
                "run_finished",
                "blocker_resolution_changed",
            ]
        };
        assert_eq!(kinds, expected);
        let (review, finish) = if reject_first {
            (&replay[0], &replay[3])
        } else {
            (&replay[3], &replay[2])
        };
        assert_eq!(review["kind"], "blocker_resolution_changed");
        assert_eq!(review["membership"], "updated");
        assert_eq!(review["actor"], "user");
        assert!(review["run_id"].is_null());
        assert!(!review.to_string().contains(&child));
        assert_eq!(finish["kind"], "run_finished");
        assert_eq!(finish["actor"], run);
        let child_event = issue_activity(&url, &child, cursor).pop().unwrap();
        assert_eq!(child_event["kind"], "proposal_rejected");
        assert_eq!(child_event["sequence"], review["sequence"]);
        assert!(child_event["workflow_state"].is_null());
        let mut stream = assignments(&url);
        stop(&url, run, &Uuid::new_v4().to_string());
        assert_eq!(cli(&url, &["show", &parent])["run"]["stop_pending"], true);
        stop(&url, run, owner);
        let next = frame(&mut stream);
        assert_ne!(next["run_id"], run);
        let fresh = cli(&url, &["show", &parent]);
        assert_eq!(fresh["run"]["id"], next["run_id"]);
        assert_eq!(
            fresh["previous_attempts"][0]["result"],
            settled["run"]["result"]
        );
        assert_eq!(fresh["previous_attempts"][0]["handoff"], confirmed);
        assert!(!fresh.to_string().contains("first-handoff-stdout"));
        let current = cli(
            &url,
            &["show", &parent, "--run", next["run_id"].as_str().unwrap()],
        );
        assert_eq!(current["run"], fresh["run"]);
        assert_eq!(
            cli(&url, &["usage", &parent, "--run", run]),
            json!({"issue_id": parent, "run_id": run, "phase": "settled", "usage": fresh["previous_attempts"][0]["result"]["usage"]})
        );
        assert_eq!(settled["run"]["result"]["usage"]["raw"], raw);
        let pending = next["run_id"].as_str().unwrap();
        assert_eq!(
            cli(&url, &["usage", &parent, "--run", pending]),
            json!({"issue_id": parent, "run_id": pending, "phase": "assigned", "usage": null})
        );
        let selected = cli(&url, &["show", &parent, "--run", run]);
        assert_eq!(selected["issue_id"], parent);
        let mut expected = settled["run"].clone();
        expected["stop_pending"] = json!(false);
        assert_eq!(selected["run"], expected);
        assert_eq!(
            selected["run"]["logs"],
            json!([
                {"sequence":1,"stream":"stdout","text":"first-handoff-stdout\n","truncated":false},
                {"sequence":2,"stream":"stderr","text":"first-handoff-stderr\n","truncated":false}
            ])
        );
        let wrong_issue = invoke(
            &url,
            "SHUNT_USER_KEY",
            USER,
            &["issue", "show", &child, "--run", run],
        );
        assert!(!wrong_issue.status.success());
        assert!(wrong_issue.stdout.is_empty());
        for (issue, credential, status) in [
            (&child, USER, 404),
            (&parent, EXTERNAL, 403),
            (&parent, RUNNER, 403),
            (&parent, key, 403),
            (&parent, next["run_key"].as_str().unwrap(), 403),
        ] {
            let usage_response = http()
                .get(format!("{url}/v1/issues/{issue}/runs/{run}/usage"))
                .bearer_auth(credential)
                .send()
                .unwrap();
            assert_eq!(usage_response.status().as_u16(), status);
            assert!(!usage_response.text().unwrap().contains("input_tokens"));
            let response = http()
                .get(format!("{url}/v1/issues/{issue}/runs/{run}"))
                .bearer_auth(credential)
                .send()
                .unwrap();
            assert_eq!(response.status().as_u16(), status);
            assert!(!response.text().unwrap().contains("first-handoff-stdout"));
        }
    }
}

#[test]
fn quarantine_guards_authority_workflow_membership_and_terminal_destinations() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let parent = new_issue(&url, "creator");
    let peer = new_issue(&url, "another claim");
    let (_stream, agent, exec) = admit_agent(&url);
    let run = agent["run_id"].as_str().unwrap();
    let key = agent["run_key"].as_str().unwrap();
    let endpoint = claim_issue(&url, &agent, exec, &parent);
    let other_claim = claim_issue(&url, &agent, exec, &peer);
    let proposal = format!("{endpoint}/proposals");
    let request = json!({"request_id":Uuid::new_v4(),"execution_id":exec,"task":"terminal proposed child","requested_state":"done"});
    let unrelated = format!("{url}/v1/agents/{run}/claims/{}/proposals", Uuid::new_v4());
    assert_eq!(post(&unrelated, key, request.clone()).status(), 403);
    let mut wrong_execution = request.clone();
    wrong_execution["execution_id"] = json!(Uuid::new_v4());
    assert_eq!(post(&proposal, key, wrong_execution).status(), 403);
    let mut wrong_state = request.clone();
    wrong_state["requested_state"] = json!("unknown");
    assert_eq!(post(&proposal, key, wrong_state).status(), 422);
    for role in [USER, RUNNER, EXTERNAL] {
        assert_eq!(post(&proposal, role, request.clone()).status(), 403);
    }
    let parent_before = cli(&url, &["show", &parent]);
    let child = post(&proposal, key, request.clone())
        .json::<Value>()
        .unwrap()["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        post(&format!("{other_claim}/proposals"), key, request.clone()).status(),
        409
    );
    let mut changed = request.clone();
    changed["requested_state"] = json!("implement");
    assert_eq!(post(&proposal, key, changed).status(), 409);
    let r = format!("{url}/v1/issues/{child}/review");
    let workflow = format!("{url}/v1/issues/{child}/workflow/complete");
    assert_eq!(
        post(
            &workflow,
            EXTERNAL,
            json!({"base_version":1,"workflow_revision":2,"route_decision":Uuid::new_v4()})
        )
        .status(),
        409
    );
    let held = cli(&url, &["show", &child]);
    assert_eq!(held["status"], "quarantined");
    assert!(held["state_entry_version"].is_null());
    assert_eq!(held["proposal"]["requested_state"], "done");
    assert_eq!(
        cli(&url, &["show", &parent])["version"],
        parent_before["version"]
    );
    let mut stream = sse_stream(
        &format!("{url}/v1/issues/{child}/activity?state=done&snapshot=true"),
        EXTERNAL,
        WAIT,
    );
    assert!(frame(&mut stream)["issue"].is_null());
    let blocker = new_issue(&url, "ordinary open issue");
    assert_eq!(set(&url, reqwest::Method::PUT, &child, &blocker, USER), 204);
    assert_eq!(cli(&url, &["show", &child])["status"], "quarantined");
    let approval = json!({"base_version":2,"decision":"approve"});
    for role in [key, RUNNER, EXTERNAL] {
        assert_eq!(post(&r, role, approval.clone()).status(), 403);
    }
    assert_eq!(
        post(&r, USER, json!({"base_version":1,"decision":"approve"})).status(),
        409
    );
    ok(invoke(
        &url,
        "SHUNT_USER_KEY",
        USER,
        &["issue", "approve", &child, "--base-version", "2"],
    ));
    let entered = loop {
        let msg = frame(&mut stream);
        if msg["type"] == "tail" {
            break msg["event"].clone();
        }
    };
    assert_eq!(entered["kind"], "proposal_approved");
    assert_eq!(entered["membership"], "entered");
    assert_eq!(entered["workflow_state"], "done");
    assert_eq!(entered["actor"], "user");
    let final_view = cli(&url, &["show", &child]);
    assert_eq!(final_view["state_entry_version"], 3);
    assert_eq!(final_view["workflow_state"], "done");
    assert_eq!(final_view["proposal"]["reviewer"], "user");
    assert!(final_view["run"].is_null());
    assert_eq!(
        post(&r, USER, json!({"base_version":3,"decision":"reject"})).status(),
        409
    );
    assert_eq!(
        post(&proposal, key, request).json::<Value>().unwrap()["issue_id"],
        child
    );
    let current = cli(&url, &["show", &parent])["version"].clone();
    post(
        &format!("{endpoint}/action"),
        key,
        json!({"execution_id":exec,"action":"complete","body":{"base_version":current}}),
    )
    .error_for_status()
    .unwrap();
    assert_eq!(
        post(
            &proposal,
            key,
            json!({"request_id":Uuid::new_v4(),"execution_id":exec,"task":"released claim"}),
        )
        .status(),
        403
    );
}

#[test]
fn rejecting_a_proposal_withdraws_only_affected_duplicate_routes() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let parent = new_issue(&url, "parent");
    let (_stream, agent, owner) = admit_agent(&url);
    let key = agent["run_key"].as_str().unwrap();
    let route = claim_issue(&url, &agent, owner, &parent);
    let child = post(
        &format!("{route}/proposals"),
        key,
        json!({"execution_id":owner,"request_id":Uuid::new_v4(),"task":"child","blocks_parent":true}),
    )
    .error_for_status()
    .unwrap()
    .json::<Value>()
    .unwrap()["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let open = new_issue(&url, "open canonical");
    let alias = new_issue(&url, "alias");
    let direct = |args: &[&str]| ok(invoke(&url, "SHUNT_USER_KEY", USER, args));
    direct(&["issue", "duplicate", "add", &child, &open]);
    direct(&["issue", "duplicate", "add", &alias, &child]);
    let peer = cli(
        &url,
        &[
            "create",
            "--task",
            "observer",
            "--blocked-by",
            &alias,
            "--blocked-by",
            &child,
        ],
    )["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let before = cli(&url, &["show", &peer]);
    let version = cli(&url, &["show", &child])["version"].to_string();
    direct(&["issue", "reject", &child, "--base-version", &version]);
    let changed = cli(&url, &["show", &peer]);
    assert_eq!(
        changed["version"].as_i64().unwrap(),
        before["version"].as_i64().unwrap() + 1
    );
    assert!(
        changed["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .all(|b| b["withdrawn"] == true
                && b["complete"] == false
                && b["canonical_issue_id"] == open)
    );
    assert_eq!(
        cli(&url, &["show", &parent])["blockers"][0]["withdrawn"],
        true
    );
    assert!(cli(&url, &["show", &open])["workflow_state"] == "implement");
    // This retarget keeps the same root and removes the rejected issue from only the alias route.
    direct(&["issue", "duplicate", "move", &alias, &child, &open]);
    let restored = cli(&url, &["show", &peer]);
    assert_eq!(restored["status"], "blocked");
    assert_eq!(
        restored["version"].as_i64().unwrap(),
        changed["version"].as_i64().unwrap() + 1
    );
    let rows = restored["blockers"].as_array().unwrap();
    assert!(
        rows.iter()
            .any(|b| b["issue_id"] == child && b["withdrawn"] == true)
    );
    assert!(
        rows.iter()
            .any(|b| b["issue_id"] == alias && b.get("withdrawn").is_none())
    );
    let snapshot = frame(&mut sse_stream(
        &format!("{url}/v1/issues/{child}/activity?snapshot=true"),
        EXTERNAL,
        WAIT,
    ));
    assert_eq!(snapshot["issue"]["status"], "rejected");
    assert!(snapshot["issue"]["workflow_state"].is_null());
}

#[test]
fn free_agent_skips_quarantined_child_until_owner_approves_initial_state() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let parent = new_issue(&url, "creator");
    let (_stream, agent, execution) = admit_agent(&url);
    let key = agent["run_key"].as_str().unwrap();
    let route = claim_issue(&url, &agent, execution, &parent);
    let body =
        json!({"execution_id":execution,"request_id":Uuid::new_v4(),"task":"await supervisor"});
    let created = post(&format!("{route}/proposals"), key, body)
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .unwrap();
    let child = created["issue_id"].as_str().unwrap();
    let witness = new_issue(&url, "eligible issue");

    let eligible = queue(&url, &agent, execution);
    assert!(eligible.iter().any(|entry| entry["issue"] == witness));
    assert!(!eligible.iter().any(|entry| entry["issue"] == child));
    let quarantined = cli(&url, &["show", child]);
    assert!(quarantined["claim"].is_null());
    assert_eq!(quarantined["status"], "quarantined");
    assert_eq!(quarantined["version"], 1);
    let mut subscription = sse_stream(
        &format!("{url}/v1/issues/{child}/activity?state=implement&snapshot=true"),
        EXTERNAL,
        WAIT,
    );
    assert!(frame(&mut subscription)["issue"].is_null());
    ok(invoke(
        &url,
        "SHUNT_USER_KEY",
        USER,
        &["issue", "approve", child, "--base-version", "1"],
    ));
    let entry = frame(&mut subscription);
    assert_eq!(entry["event"]["kind"], "proposal_approved");
    assert_eq!(entry["event"]["membership"], "entered");
    let approved = cli(&url, &["show", child]);
    assert_eq!(approved["state_entry_version"], 2);
    assert_eq!(approved["proposal"]["requested_state"], "implement");
    assert_eq!(approved["proposal"]["decision"], "approved");
    claim_issue(&url, &agent, execution, child);
    assert_eq!(cli(&url, &["show", child])["status"], "claimed");
}

#[test]
fn failed_parent_activity_rolls_back_proposal_and_link() {
    use super::declarations::connect_work;

    let f = Fixture::new();
    let (server, _) = f.server("");
    drop(server);
    Connection::open(&f.db)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_parent_event AFTER INSERT ON activity_related
         WHEN NEW.kind='blocking_relations_added' BEGIN SELECT RAISE(ABORT,'fixture'); END;",
        )
        .unwrap();
    let (server, url) = f.server("");
    let parent = new_issue(&url, "creator");
    let (stream, agent, execution) = admit_agent(&url);
    let run = agent["run_id"].as_str().unwrap();
    let key = agent["run_key"].as_str().unwrap();
    let route = claim_issue(&url, &agent, execution, &parent);
    let proposal_path = format!("{}/proposals", route.strip_prefix(&url).unwrap());
    let request_id = Uuid::new_v4();
    let body = json!({"execution_id":execution,"request_id":request_id,
        "task":"transactional proposal","blocks_parent":true});
    let before = cli(&url, &["show", &parent]);
    assert_eq!(
        post(&format!("{url}{proposal_path}"), key, body.clone()).status(),
        500
    );
    assert_eq!(cli(&url, &["show", &parent]), before);
    drop(stream);
    drop(server);
    let db = Connection::open(&f.db).unwrap();
    for sql in [
        "SELECT count(*) FROM issues WHERE task='transactional proposal'",
        "SELECT count(*) FROM proposals",
        "SELECT count(*) FROM issue_blockers",
        "SELECT count(*) FROM activity WHERE kind='issue_proposed'",
    ] {
        assert_eq!(
            db.query_row(sql, [], |row| row.get::<_, i64>(0)).unwrap(),
            0
        );
    }
    db.execute_batch("DROP TRIGGER fail_parent_event").unwrap();
    drop(db);
    let (_server, url) = f.server("");
    let declaration =
        serde_json::to_value(shunt::runner_declaration::Declaration::local_command()).unwrap();
    let _stream = connect_work(&url, RUNNER, &declaration, WAIT)
        .error_for_status()
        .unwrap();
    post(
        &format!("{url}/v1/runs/{run}/ownership"),
        RUNNER,
        json!({"execution_id":execution,"observation":"live"}),
    )
    .error_for_status()
    .unwrap();
    let proposal = format!("{url}{proposal_path}");
    let created: Value = post(&proposal, key, body.clone())
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(post(&proposal, key, body).json::<Value>().unwrap(), created);
    let after = cli(&url, &["show", &parent]);
    assert_eq!(after["blockers"][0]["issue_id"], created["issue_id"]);
    assert_eq!(
        after["version"].as_i64().unwrap(),
        before["version"].as_i64().unwrap() + 1
    );
    let child = created["issue_id"].as_str().unwrap();
    let child_events = issue_activity(&url, child, 0);
    assert_eq!(child_events.len(), 1);
    assert_eq!(child_events[0]["kind"], "issue_proposed");
    assert_eq!(child_events[0]["actor"], "run");
    assert!(child_events[0]["run_id"].is_null());
    let parent_events = issue_activity(&url, &parent, 0);
    let linked = parent_events.last().unwrap();
    assert_eq!(linked["kind"], "blocking_relations_added");
    assert_eq!(linked["sequence"], child_events[0]["sequence"]);
    assert_eq!(linked["run_id"], run);
}
