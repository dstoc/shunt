use super::blockers::{issue_activity, new_issue, set};
use super::*;
use shunt::workflow::WorkflowStateId;

fn invoke(url: &str, key: &str, args: &[&str]) -> std::process::Output {
    command()
        .env("SHUNT_API_KEY", key)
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
pub(super) fn proposal_command(
    url: &str,
    key: &str,
    run: &str,
    execution: &str,
    issue: &str,
    version: &str,
) -> Command {
    let mut cli = command();
    cli.env("SHUNT_API_KEY", key)
        .env("SHUNT_AGENT_RUN", run)
        .env("SHUNT_AGENT_EXECUTION", execution)
        .args([
            "--server",
            url,
            "issue",
            "create",
            "--parent",
            issue,
            "--base-version",
            version,
        ]);
    cli
}

pub(super) fn proposal_path(url: &str, run: &str, issue: &str) -> String {
    format!("{url}/v1/agents/{run}/issues/{issue}/proposals")
}

pub(super) fn handoff_cli(
    url: &str,
    key: &str,
    run: &str,
    execution: &str,
    issue: &str,
    version: &str,
) -> Value {
    ok(command()
        .env("SHUNT_API_KEY", key)
        .env("SHUNT_AGENT_RUN", run)
        .env("SHUNT_AGENT_EXECUTION", execution)
        .args([
            "--server",
            url,
            "issue",
            "handoff",
            issue,
            "--base-version",
            version,
        ])
        .output()
        .unwrap())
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
    claim_issue(&url, &agent, exec, &peer);
    let proposal = proposal_path(&url, run, &parent);
    let request = json!({"parent_base_version":1,"request_id":Uuid::new_v4(),"execution_id":exec,"task":"terminal proposed child","requested_state":WorkflowStateId::DONE.as_str()});
    let unrelated = proposal_path(&url, run, &Uuid::new_v4().to_string());
    assert_eq!(post(&unrelated, key, request.clone()).status(), 403);
    assert_eq!(
        post(&format!("{endpoint}/proposals"), key, request.clone()).status(),
        404
    );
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
    let mut stale = request.clone();
    stale["parent_base_version"] = json!(2);
    assert_eq!(post(&proposal, key, stale).status(), 409);
    assert_eq!(cli(&url, &["show", &parent]), parent_before);
    let submit = || {
        let output = proposal_command(&url, key, run, &exec.to_string(), &parent, "1")
            .args([
                "--task",
                "terminal proposed child",
                "--requested-state",
                WorkflowStateId::DONE.as_str(),
                "--request-id",
                request["request_id"].as_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stderr).trim(),
            "Submitted for approval."
        );
        ok(output)
    };
    let receipt = submit();
    let child = receipt["issue_id"].as_str().unwrap().to_owned();
    assert_eq!(
        post(&proposal_path(&url, run, &peer), key, request.clone()).status(),
        409
    );
    let mut changed = request.clone();
    changed["requested_state"] = json!(WorkflowStateId::IMPLEMENT.as_str());
    assert_eq!(post(&proposal, key, changed).status(), 409);
    let r = format!("{url}/v1/issues/{child}/review");
    let workflow = format!("{url}/v1/integration/issues/{child}/transition/complete");
    assert_eq!(
        post(
            &workflow,
            EXTERNAL,
            json!({"base_version":1,"workflow_revision":2})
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
        post(&proposal, key, request.clone())
            .json::<Value>()
            .unwrap()["issue_id"],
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
    assert_eq!(submit(), receipt);
    assert_eq!(
        post(
            &proposal,
            key,
            json!({"request_id":Uuid::new_v4(),"execution_id":exec,"task":"released claim","parent_base_version":current.as_i64().unwrap()+1}),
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
    claim_issue(&url, &agent, owner, &parent);
    let run = agent["run_id"].as_str().unwrap();
    let child = post(
        &proposal_path(&url, run, &parent),
        key,
        json!({"parent_base_version":1,"execution_id":owner,"request_id":Uuid::new_v4(),"task":"child","blocks_parent":true}),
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
    let direct = |args: &[&str]| ok(invoke(&url, USER, args));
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
    assert_eq!(
        snapshot["issue"],
        json!({
            "issue_id": child,
            "version": cli(&url, &["show", &child])["version"],
            "workflow_revision": shunt::workflow::WORKFLOW_REVISION,
            "available_actions": [],
            "status": "rejected",
        })
    );
}

#[test]
fn owner_reviews_sibling_proposals_by_qualified_issue_number() {
    use super::declarations::{connect_work, install_agent_policy, register};
    use shunt::runner_declaration::Declaration;

    let fixture = Fixture::new();
    let definition = fixture.root.path().join("review.json");
    let workflow = Uuid::new_v4();
    let work = Uuid::new_v4();
    let backlog = Uuid::new_v4();
    fs::write(
        &definition,
        json!({
            "id":workflow,"revision":13,"name":"Review fixture","initial_state_id":work,
            "states":[
                {"id":work,"name":"Work","position":0,"category":"active"},
                {"id":backlog,"name":"Backlog","position":1,"category":"backlog"}
            ],"transitions":[]
        })
        .to_string(),
    )
    .unwrap();
    let (_server, url) = fixture.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    post(
        &format!("{url}/v1/projects"),
        USER,
        json!({"id":"ops","name":"Ops Team","workflow_id":workflow,"workflow_revision":13}),
    )
    .error_for_status()
    .unwrap();
    http()
        .put(format!("{url}/v1/projects/ops/context/items/{}", Uuid::new_v4()))
        .bearer_auth(USER)
        .json(&json!({"base_revision":0,"item":{
            "scope":{"scope":"project","project_id":"ops"},"position":0,"name":"repo",
            "payload":{"kind":"repository","source":fixture.repo,"reference":"HEAD","checkout_dir":"ops"}
        }}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    allow_fixed_pair(&url, "ops", &work.to_string());
    install_agent_policy(&url);
    let created: Value = post(
        &format!("{url}/v1/projects/ops/issues"),
        USER,
        json!({"request_id":Uuid::new_v4(),"task":"parent"}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    let parent = created["issue_id"].as_str().unwrap();
    let declaration =
        serde_json::to_value(Declaration::local_command().with_enabled_agents(Some(vec![
            format!("ops/{workflow}/{work}").parse().unwrap(),
        ])))
        .unwrap();
    let mut stream = BufReader::new(
        connect_work(&url, RUNNER, &declaration, WAIT)
            .error_for_status()
            .unwrap(),
    );
    let offer = frame(&mut stream);
    assert_eq!(offer["project_id"], "ops");
    let agent: Value = register(&url, Uuid::new_v4(), &offer)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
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
    claim_issue(&url, &agent, execution, parent);
    let propose = |blocks_parent| {
        let version = cli(&url, &["show", "Ops Team/1"])["version"].clone();
        let child: Value = post(
            &proposal_path(&url, run, parent),
            key,
            json!({"parent_base_version":version,"execution_id":execution,"request_id":Uuid::new_v4(),
                "task":"proposed child","requested_state":backlog,"blocks_parent":blocks_parent}),
        )
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
        child["issue_id"].as_str().unwrap().to_owned()
    };
    let approve = propose(false);
    let reject = propose(true);
    let pending = propose(false);
    let show = |number| cli(&url, &["show", &format!("Ops Team/{number}")]);
    let target = |id: &str| format!("{url}/v1/projects/ops/issues/{id}/review");
    let body = json!({"decision":"approve","base_version":1});
    let original = show(2);
    assert_eq!(original["issue_id"], approve);
    assert_eq!(original["status"], "quarantined");
    for denied in [RUNNER, EXTERNAL, key] {
        assert_eq!(post(&target(&approve), denied, body.clone()).status(), 403);
    }
    let wrong = post(
        &format!("{url}/v1/projects/default/issues/{approve}/review"),
        USER,
        body.clone(),
    );
    let missing = post(&target(&Uuid::nil().to_string()), USER, body.clone());
    assert_eq!(wrong.status(), 404);
    assert_eq!(missing.status(), wrong.status());
    assert_eq!(missing.bytes().unwrap(), wrong.bytes().unwrap());
    assert_eq!(
        post(
            &format!("{url}/v1/issues/{approve}/review"),
            USER,
            body.clone()
        )
        .status(),
        404
    );
    assert_eq!(
        post(
            &target(&approve),
            USER,
            json!({"decision":"approve","base_version":2})
        )
        .status(),
        409
    );
    assert_eq!(show(2), original);

    let review = |decision, reference| {
        ok(invoke(
            &url,
            USER,
            &["issue", decision, reference, "--base-version", "1"],
        ));
    };
    review("approve", "Ops Team/2");
    let approved = show(2);
    assert_eq!(approved["workflow_state"], backlog.to_string());
    assert_eq!(approved["state_entry_version"], 2);
    assert_eq!(approved["status"], "backlog");
    assert_eq!(approved["proposal"]["reviewer"], "user");
    assert_eq!(post(&target(&approve), USER, body.clone()).status(), 409);

    let before = show(1);
    handoff_cli(
        &url,
        key,
        run,
        &execution.to_string(),
        parent,
        &before["version"].to_string(),
    );
    let blocked = show(1);
    assert_eq!(blocked["status"], "blocked");
    assert_eq!(show(3)["issue_id"], reject);
    review("reject", "ops/3");
    assert_eq!(show(3)["status"], "rejected");
    let unblocked = show(1);
    assert_eq!(unblocked["blockers"][0]["withdrawn"], true);
    assert_eq!(
        unblocked["version"],
        blocked["version"].as_i64().unwrap() + 1
    );
    wait_until(|| {
        queue(&url, &agent, execution)
            .iter()
            .any(|row| row["issue"] == parent)
    });
    assert!(
        queue(&url, &agent, execution)
            .iter()
            .all(|row| row["issue"] != approve)
    );

    post(
        &format!("{url}/v1/runs/{run}/finish"),
        key,
        json!({"execution_id":execution,
            "report":{"process":{"status":"exited","code":0,"revision":fixture.revision}}}),
    )
    .error_for_status()
    .unwrap();
    stop(&url, run, &execution.to_string());
    drop(stream);
    for action in ["pause", "archive"] {
        ok(invoke(
            &url,
            USER,
            &[
                "--project",
                "ops",
                "project",
                action,
                "--base-revision",
                "1",
            ],
        ));
    }
    assert_eq!(post(&target(&pending), USER, body).status(), 409);
    assert_eq!(show(4)["status"], "quarantined");
    assert_eq!(show(4)["version"], 1);
}

#[test]
fn free_agent_skips_quarantined_child_until_owner_approves_initial_state() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let parent = new_issue(&url, "creator");
    let (_stream, agent, execution) = admit_agent(&url);
    let key = agent["run_key"].as_str().unwrap();
    claim_issue(&url, &agent, execution, &parent);
    let run = agent["run_id"].as_str().unwrap();
    let body = json!({"parent_base_version":1,"execution_id":execution,"request_id":Uuid::new_v4(),"task":"await supervisor"});
    let created = post(&proposal_path(&url, run, &parent), key, body)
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
    claim_issue(&url, &agent, execution, &parent);
    let run = agent["run_id"].as_str().unwrap();
    let propose = |requested_state: Option<&str>| {
        post(
            &proposal_path(&url, run, &parent),
            key,
            json!({"parent_base_version":1,"execution_id":execution,"request_id":Uuid::new_v4(),"task":"imported prerequisite",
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
    claim_issue(&url, &agent, execution, &parent);
    let proposal_suffix = proposal_path("", run, &parent);
    let request_id = Uuid::new_v4();
    let body = json!({"parent_base_version":1,"execution_id":execution,"request_id":request_id,
        "task":"transactional proposal","blocks_parent":true});
    let before = cli(&url, &["show", &parent]);
    assert_eq!(
        post(&format!("{url}{proposal_suffix}"), key, body.clone()).status(),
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
    let proposal = format!("{url}{proposal_suffix}");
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
fn foreign_handoff_filters_claim_view_and_replay_but_keeps_owner_proof() {
    let mut f = Fixture::new();
    let (server, url) = f.server("");
    let first = new_issue(&url, "foreign-only parent");
    let second = new_issue(&url, "mixed parent");
    let (stream, run, execution) = admit_agent(&url);
    let first_claim = claim_issue(&url, &run, execution, &first);
    let second_claim = claim_issue(&url, &run, execution, &second);
    let run_id = run["run_id"].as_str().unwrap();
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
    let local = new_issue(&url, "local prerequisite");
    let inspect = |claim: &str| -> Value {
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
    let handoff = |issue: &str, key, execution, version| {
        post(
            &format!("{url}/v1/agents/{run_id}/issues/{issue}/handoff"),
            key,
            json!({"execution_id":execution,"base_version":version}),
        )
    };
    assert_eq!(handoff(foreign, key, execution, 1).status(), 403);
    let assert_private = |value: &Value| {
        let payload = value.to_string();
        for private in [
            foreign,
            canonical["issue_id"].as_str().unwrap(),
            "foreign alias task",
            "foreign canonical task",
        ] {
            assert!(!payload.contains(private));
        }
    };
    let first_before = inspect(&first_claim);
    assert_eq!(first_before["has_effective_blocker"], false);
    assert_eq!(
        handoff(
            &first,
            key,
            execution,
            first_before["version"].as_i64().unwrap()
        )
        .status(),
        409
    );
    assert_eq!(inspect(&first_claim), first_before);
    assert_eq!(
        http()
            .get(format!("{url}/v1/projects/ops/issues/{foreign}"))
            .bearer_auth(key)
            .send()
            .unwrap()
            .status(),
        403
    );
    assert_eq!(set(&url, reqwest::Method::PUT, &first, foreign, key), 403);
    assert_eq!(set(&url, reqwest::Method::PUT, &second, &local, USER), 204);
    let local_proof = json!([{"issue_id":local,"canonical_issue_id":local}]);
    let history = |url: &str| super::declarations::agent_history(url, run_id);
    let mut retained = Vec::new();

    for (issue, claim, mixed) in [
        (&first, &first_claim, false),
        (&second, &second_claim, true),
    ] {
        let before = inspect(claim);
        assert_eq!(set(&url, reqwest::Method::PUT, issue, foreign, USER), 204);
        let view = inspect(claim);
        let version = view["version"].as_i64().unwrap();
        assert_eq!(version, before["version"].as_i64().unwrap() + 1);
        assert_eq!(view["available_actions"], before["available_actions"]);
        assert_eq!(view["has_effective_blocker"], true);
        assert_private(&view);
        if mixed {
            assert_eq!(view["effective_blockers"], local_proof);
        } else {
            assert!(view.get("effective_blockers").is_none());
        }
        let owned = cli(&url, &["show", issue]);
        assert_eq!(owned["status"], "claimed");
        for (authority, attempt, observed, status) in [
            (key, execution, version - 1, 409),
            (key, Uuid::new_v4(), version, 403),
            (USER, execution, version, 403),
        ] {
            assert_eq!(
                handoff(issue, authority, attempt, observed).status(),
                status
            );
        }
        assert_eq!(cli(&url, &["show", issue]), owned);
        let claim_id = claim.rsplit('/').next().unwrap();
        let receipt = handoff_cli(
            &url,
            key,
            run_id,
            &execution.to_string(),
            issue,
            &version.to_string(),
        );
        let visible = if mixed {
            local_proof.clone()
        } else {
            json!([])
        };
        assert_eq!(
            receipt,
            json!({"base_version":version,"blockers":visible,"has_hidden_blocker":true})
        );
        let help = command()
            .env("SHUNT_API_KEY", key)
            .args(["issue", "handoff", "--help"])
            .output()
            .unwrap();
        assert!(help.status.success(), "{help:?}");
        let help = String::from_utf8(help.stdout).unwrap();
        assert!(help.contains("has_hidden_blocker?: true"));
        assert!(help.contains("blockers: Array<HandoffBlocker>"));
        assert_private(&receipt);
        let released = cli(&url, &["show", issue]);
        assert_eq!(released["status"], "blocked");
        assert_eq!(released["state_entry_version"], view["state_entry_version"]);
        assert_eq!(released["version"], version + 1);
        assert_eq!(released["strikes"], 0);
        if !mixed {
            assert_eq!(cli(&url, &["show", &second])["status"], "claimed");
        }
        let history_now = history(&url);
        let stored = history_now["claims"]
            .as_array()
            .unwrap()
            .iter()
            .find(|record| record["id"] == claim_id)
            .unwrap();
        assert_eq!(stored["outcome"], "handed_off");
        let mut proof =
            vec![json!({"issue_id":foreign,"canonical_issue_id":canonical["issue_id"]})];
        if mixed {
            proof.push(local_proof[0].clone());
        }
        proof.sort_by_key(|item| item["issue_id"].as_str().unwrap().to_owned());
        assert_eq!(
            stored["handoff"],
            json!({"base_version":version,"blockers":proof})
        );
        retained.push((claim_id.to_owned(), stored["handoff"].clone()));

        assert_eq!(
            set(&url, reqwest::Method::DELETE, issue, foreign, USER),
            204
        );
        if mixed {
            assert_eq!(set(&url, reqwest::Method::DELETE, issue, &local, USER), 204);
        }
        let reacquired = claim_issue(&url, &run, execution, issue);
        let before_replay = inspect(&reacquired);
        let replay: Value = handoff(issue, key, execution, version)
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(replay, receipt);
        assert_eq!(inspect(&reacquired), before_replay);
        assert_eq!(handoff(issue, key, execution, version + 1).status(), 409);
        if mixed {
            post(
                &format!(
                    "{url}/v1/issues/{issue}/claims/{}/revoke",
                    reacquired.rsplit('/').next().unwrap()
                ),
                USER,
                json!(null),
            )
            .error_for_status()
            .unwrap();
        } else {
            assert_eq!(set(&url, reqwest::Method::PUT, issue, &local, USER), 204);
            let later_version = inspect(&reacquired)["version"].as_i64().unwrap();
            assert!(later_version > version);
            let later: Value = handoff(issue, key, execution, later_version)
                .error_for_status()
                .unwrap()
                .json()
                .unwrap();
            assert_eq!(
                later,
                json!({"base_version":later_version,"blockers":local_proof})
            );
            let earlier: Value = handoff(issue, key, execution, version)
                .error_for_status()
                .unwrap()
                .json()
                .unwrap();
            assert_eq!(earlier, receipt);
            retained.push((reacquired.rsplit('/').next().unwrap().to_owned(), later));
        }
    }
    let finished: Value = post(&format!("{url}/v1/runs/{run_id}/finish"), key,
        json!({"execution_id":execution,"report":{"process":{"status":"exited","code":0,"revision":"fixture"}}}))
        .error_for_status().unwrap().json().unwrap();
    assert_eq!(finished["outcome"], "progress");
    stop(&url, run_id, &execution.to_string());
    drop(stream);
    let restored = super::restore::restore_copy(&f, server);
    f.db = restored.join("shunt.sqlite");
    let db = Connection::open(&f.db).unwrap();
    for (claim, _) in &retained {
        let (actor, count): (String, i64) = db.query_row(
            "SELECT actor,count(*) FROM activity WHERE kind='claim_handoff_confirmed' AND claim_id=?",
            [claim], |row| Ok((row.get(0)?,row.get(1)?)),
        ).unwrap();
        assert_eq!((actor.as_str(), count), (run_id, 1));
    }
    drop(db);
    let (_server, url) = f.server("");
    let record = history(&url);
    for (claim, proof) in retained {
        let stored = record["claims"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == claim)
            .unwrap();
        assert_eq!(stored["handoff"], proof);
    }
}
