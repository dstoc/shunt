use super::blockers::{issue_activity, new_issue, set};
use super::*;
use shunt::workflow::WorkflowStateId;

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
    wait_until(|| {
        queue(url, agent, execution)
            .iter()
            .any(|row| row["issue"] == issue)
    });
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

#[path = "claim_handoff.rs"]
mod claim_handoff;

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
    let request = json!({"request_id":Uuid::new_v4(),"execution_id":exec,"task":"terminal proposed child","requested_state":WorkflowStateId::DONE.as_str()});
    let unrelated = format!("{url}/v1/agents/{run}/claims/{}/proposals", Uuid::new_v4());
    assert_eq!(post(&unrelated, key, request.clone()).status(), 403);
    let mut wrong_execution = request.clone();
    wrong_execution["execution_id"] = json!(Uuid::new_v4());
    assert_eq!(post(&proposal, key, wrong_execution).status(), 403);
    let mut wrong_state = request.clone();
    wrong_state["requested_state"] = json!(Uuid::new_v4());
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
    changed["requested_state"] = json!(WorkflowStateId::IMPLEMENT.as_str());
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
    assert_eq!(
        held["proposal"]["requested_state"],
        WorkflowStateId::DONE.as_str()
    );
    assert_eq!(
        cli(&url, &["show", &parent])["version"],
        parent_before["version"]
    );
    let mut stream = sse_stream(
        &format!(
            "{url}/v1/issues/{child}/activity?state={}&snapshot=true",
            WorkflowStateId::DONE.as_str()
        ),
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
    assert_eq!(entered["workflow_state"], WorkflowStateId::DONE.as_str());
    assert_eq!(entered["actor"], "user");
    let final_view = cli(&url, &["show", &child]);
    assert_eq!(final_view["state_entry_version"], 3);
    assert_eq!(final_view["workflow_state"], WorkflowStateId::DONE.as_str());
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
        json!({"execution_id":exec,"action":"complete","body":{"base_version":current,"workflow_revision":shunt::workflow::WORKFLOW_REVISION}}),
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
    assert!(cli(&url, &["show", &open])["workflow_state"] == WorkflowStateId::IMPLEMENT.as_str());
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

    wait_until(|| {
        queue(&url, &agent, execution)
            .iter()
            .any(|row| row["issue"] == witness)
    });
    let eligible = queue(&url, &agent, execution);
    assert!(eligible.iter().any(|entry| entry["issue"] == witness));
    assert!(!eligible.iter().any(|entry| entry["issue"] == child));
    let quarantined = cli(&url, &["show", child]);
    assert!(quarantined["claim"].is_null());
    assert_eq!(quarantined["status"], "quarantined");
    assert_eq!(quarantined["version"], 1);
    let mut subscription = sse_stream(
        &format!(
            "{url}/v1/issues/{child}/activity?state={}&snapshot=true",
            WorkflowStateId::IMPLEMENT.as_str()
        ),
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
    assert_eq!(
        approved["proposal"]["requested_state"],
        WorkflowStateId::IMPLEMENT.as_str()
    );
    assert_eq!(approved["proposal"]["decision"], "approved");
    claim_issue(&url, &agent, execution, child);
    assert_eq!(cli(&url, &["show", child])["status"], "claimed");
}

#[test]
fn proposal_uses_the_claimed_issues_workflow_for_default_and_named_destinations() {
    const BUILD: &str = "10000000-0000-4000-8000-000000000002";
    const SHIPPED: &str = "10000000-0000-4000-8000-000000000003";
    let f = Fixture::new();
    let definition = f.root.path().join("proposal-workflow.json");
    fs::write(
        &definition,
        json!({
            "id": "10000000-0000-4000-8000-000000000040", "name": "Proposal fixture", "revision": 13,
            "initial_state_id": BUILD,
            "states": [
                {"id":BUILD,"name":"Build","position":0,"category":"active"},
                {"id":SHIPPED,"name":"Shipped","position":1,"category":"terminal"}
            ],
            "transitions": [{"id":"10000000-0000-4000-8000-000000000041","action":"complete",
                "source_state_id":BUILD,"destination_state_id":SHIPPED,"actors":[{"kind":"agent"}]}],
        })
        .to_string(),
    )
    .unwrap();
    let (_server, url) = f.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    allow_fixed_pair(&url, "default", BUILD);
    let parent = super::activation::imported(&url, "configured parent");
    let (_stream, agent, execution) = admit_agent(&url);
    let key = agent["run_key"].as_str().unwrap();
    let route = claim_issue(&url, &agent, execution, &parent);
    let propose = |requested_state: Option<&str>| {
        post(
            &format!("{route}/proposals"),
            key,
            json!({"execution_id":execution,"request_id":Uuid::new_v4(),"task":"imported prerequisite",
            "requested_state":requested_state}),
        )
    };
    assert_eq!(
        propose(Some(WorkflowStateId::IMPLEMENT.as_str())).status(),
        422
    );
    for (requested, expected) in [(None, BUILD), (Some(SHIPPED), SHIPPED)] {
        let child = propose(requested)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap();
        let issue = child["issue_id"].as_str().unwrap();
        let before = cli(&url, &["show", issue]);
        assert_eq!(before["status"], "quarantined");
        assert_eq!(before["proposal"]["requested_state"], expected);
        post(
            &format!("{url}/v1/issues/{issue}/review"),
            USER,
            json!({"base_version":1,"decision":"approve"}),
        )
        .error_for_status()
        .unwrap();
        let after = cli(&url, &["show", issue]);
        assert_eq!(after["workflow_revision"], 13);
        assert_eq!(after["workflow_state"], expected);
    }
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

#[test]
fn claim_inspection_keeps_foreign_blocker_identities_private() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let local = new_issue(&url, "local claimed work");
    let (_stream, run, execution) = admit_agent(&url);
    let claim = claim_issue(&url, &run, execution, &local);
    let key = run["run_key"].as_str().unwrap();
    let project: Value = http()
        .get(format!("{url}/v1/project/pickup"))
        .bearer_auth(USER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    post(
        &format!("{url}/v1/projects"),
        USER,
        json!({
            "id":"ops","name":"Ops","workflow_id":project["default_workflow_id"],
            "workflow_revision":shunt::workflow::WORKFLOW_REVISION
        }),
    )
    .error_for_status()
    .unwrap();
    let create = |body| -> Value {
        post(&format!("{url}/v1/projects/ops/issues"), USER, body)
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    let canonical = create(json!({
        "request_id":Uuid::new_v4(), "task":"foreign canonical task"
    }));
    let alias = create(json!({
        "request_id":Uuid::new_v4(), "task":"foreign alias task",
        "duplicate_of":canonical["issue_id"]
    }));
    let foreign = alias["issue_id"].as_str().unwrap();
    let inspect = || -> Value {
        http()
            .get(format!("{claim}/workflow"))
            .bearer_auth(key)
            .query(&[("execution_id", execution)])
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    let prior = inspect();
    assert_eq!(set(&url, reqwest::Method::PUT, &local, foreign, USER), 204);
    let current = inspect();
    assert_eq!(current["version"], prior["version"].as_i64().unwrap() + 1);
    assert_eq!(current["available_actions"], prior["available_actions"]);
    assert!(!current["available_actions"].as_array().unwrap().is_empty());
    assert!(
        current
            .get("effective_blockers")
            .is_none_or(|b| b == &json!([]))
    );
    let payload = current.to_string();
    for private in [
        foreign,
        canonical["issue_id"].as_str().unwrap(),
        "foreign alias task",
        "foreign canonical task",
    ] {
        assert!(!payload.contains(private));
    }
    assert_eq!(
        http()
            .get(format!("{url}/v1/projects/ops/issues/{foreign}"))
            .bearer_auth(key)
            .send()
            .unwrap()
            .status(),
        403
    );
    assert_eq!(set(&url, reqwest::Method::PUT, &local, foreign, key), 403);
    let refused = post(
        &format!("{claim}/handoff"),
        key,
        json!({
            "execution_id":execution, "base_version":current["version"]
        }),
    );
    assert_eq!(refused.status(), 409);
    assert_eq!(
        refused.text().unwrap(),
        "handoff requires an effective blocker"
    );
    let owner = cli(&url, &["show", &local]);
    assert_eq!(owner["status"], "claimed");
    assert_eq!(owner["blockers"][0]["issue_id"], foreign);
    assert_eq!(
        owner["blockers"][0]["canonical_issue_id"],
        canonical["issue_id"]
    );

    let local_blocker = new_issue(&url, "local prerequisite");
    assert_eq!(
        set(&url, reqwest::Method::PUT, &local, &local_blocker, USER),
        204
    );
    assert_eq!(
        inspect()["effective_blockers"],
        json!([{"issue_id":local_blocker,"canonical_issue_id":local_blocker}])
    );
}
