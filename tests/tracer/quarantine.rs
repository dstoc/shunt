use super::blockers::issue_activity_at;
use super::blockers::set;
use super::declarations::{connect_work, register};
use super::deployment::NamedInstance;
use super::integration_key::register_actor_with;
use super::restore::stop_server;
use super::*;
use shunt::workflow::WorkflowStateId;

fn invoke(url: &str, key: &str, args: &[&str]) -> std::process::Output {
    command()
        .env("SHUNT_API_KEY", key)
        .env("SHUNT_SERVER", url)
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
pub(super) fn proposal_command(url: &str, key: &str, run: &str, execution: &str) -> Command {
    let mut cli = command();
    cli.env("SHUNT_API_KEY", key)
        .env("SHUNT_AGENT_RUN", run)
        .env("SHUNT_AGENT_EXECUTION", execution)
        .env("SHUNT_SERVER", url)
        .args(["issue", "create"]);
    cli
}

pub(super) fn proposal_path(url: &str, run: &str) -> String {
    format!("{url}/v1/agents/{run}/issues")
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
        .env("SHUNT_SERVER", url)
        .args(["issue", "handoff", issue, "--base-version", version])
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

fn create_named(instance: &NamedInstance, title: &str) -> String {
    instance.issue(&["create", title])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn admit_named(instance: &NamedInstance) -> (BufReader<reqwest::blocking::Response>, Value, Uuid) {
    let (stream, agent) = instance.launch_default_agent();
    start_registered(&instance.origin, stream, agent)
}

fn start_registered(
    origin: &str,
    stream: BufReader<reqwest::blocking::Response>,
    agent: Value,
) -> (BufReader<reqwest::blocking::Response>, Value, Uuid) {
    let run = agent["run_id"].as_str().unwrap();
    let key = agent["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    post(
        &format!("{origin}/v1/runs/{run}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    (stream, agent, execution)
}

fn admit_scope(
    instance: &NamedInstance,
    project: &str,
    workflow: &str,
    state: &str,
) -> (BufReader<reqwest::blocking::Response>, Value, Uuid) {
    let (stream, agent) = register_scope(instance, project, workflow, state);
    start_registered(&instance.origin, stream, agent)
}

pub(super) fn register_scope(
    instance: &NamedInstance,
    project: &str,
    workflow: &str,
    state: &str,
) -> (BufReader<reqwest::blocking::Response>, Value) {
    use shunt::runner_declaration::Declaration;
    let declaration = serde_json::to_value(Declaration::local_command().with_enabled_agents(Some(
        vec![format!("work/{project}/{workflow}/{state}").parse().unwrap()],
    )))
    .unwrap();
    let origin = &instance.origin;
    let mut stream = BufReader::new(
        connect_work(origin, RUNNER, &declaration, WAIT)
            .error_for_status()
            .unwrap(),
    );
    let offer = frame(&mut stream);
    assert_eq!(offer["project_id"], project);
    let agent = register(origin, Uuid::new_v4(), &offer)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    (stream, agent)
}

fn activity_at(instance: &NamedInstance, issue: &str) -> String {
    format!(
        "{}/v1/projects/default/issues/{issue}/activity",
        instance.url
    )
}

fn activity(instance: &NamedInstance, issue: &str) -> Vec<Value> {
    issue_activity_at(&activity_at(instance, issue), 0, &instance.owner)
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
fn quarantine_guards_creation_and_accepts_both_link_directions_without_a_claim() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let url = &instance.url;
    let origin = &instance.origin;
    let owner = &instance.owner;
    let dependent = create_named(&instance, "depends on proposal");
    let prerequisite = create_named(&instance, "blocks proposal");
    let parent = create_named(&instance, "proposal parent");
    let default: Value = http()
        .get(format!("{url}/v1/projects/default/pickup"))
        .bearer_auth(owner)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    post(
        &format!("{url}/v1/projects"),
        owner,
        json!({"id":"sibling","name":"Sibling Project",
        "workflow_id":default["default_workflow_id"],"workflow_revision":2}),
    )
    .error_for_status()
    .unwrap();
    let foreign: Value = post(
        &format!("{url}/v1/projects/sibling/issues"),
        owner,
        json!({"request_id":Uuid::new_v4(),"title":"another project"}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    let (_stream, agent, execution) = admit_named(&instance);
    let run = agent["run_id"].as_str().unwrap();
    let key = agent["run_key"].as_str().unwrap();
    let endpoint = proposal_path(origin, run);
    let request_id = Uuid::new_v4();
    let description = "  **Prerequisite** 📝\r\n\n";
    let body = json!({"request_id":request_id,"execution_id":execution,"title":"new issue",
                      "description":description,"parent":parent,
                      "blocks":[dependent],"blocked_by":[prerequisite]});
    let (_, integration) = register_actor_with(
        instance.instance_cli(),
        url,
        owner,
        "tracer",
        &root.path().join("integration.key"),
    );
    for role in [owner.as_str(), RUNNER, &integration] {
        assert_eq!(post(&endpoint, role, body.clone()).status(), 404);
    }
    let mut invalid = body.clone();
    invalid["execution_id"] = json!(Uuid::new_v4());
    assert_eq!(post(&endpoint, key, invalid).status(), 403);
    let mut invalid = body.clone();
    invalid["requested_state"] = json!(WorkflowStateId::DONE.as_str());
    assert_eq!(post(&endpoint, key, invalid).status(), 422);
    let mut missing = body.clone();
    missing["blocks"] = json!([dependent, Uuid::new_v4()]);
    let before = instance.issue(&["show", &dependent]);
    assert_eq!(post(&endpoint, key, missing).status(), 404);
    assert_eq!(instance.issue(&["show", &dependent]), before);
    for reference in [foreign["issue_id"].as_str().unwrap(), "sibling/1"] {
        let mut invalid = body.clone();
        invalid["blocked_by"] = json!([reference]);
        assert_eq!(post(&endpoint, key, invalid).status(), 404);
    }
    let mut invalid = body.clone();
    invalid["blocked_by"] = json!(["Sibling Project/1"]);
    assert_eq!(post(&endpoint, key, invalid).status(), 422);
    let submit = || {
        ok(proposal_command(origin, key, run, &execution.to_string())
            .args([
                "new issue",
                "--description",
                description,
                "--request-id",
                &request_id.to_string(),
                "--parent",
                "3",
                "--blocks",
                "1",
                "--blocked-by",
                "work/default/2",
            ])
            .output()
            .unwrap())
    };
    let created = submit();
    let child = created["issue_id"].as_str().unwrap();
    let held = instance.issue(&["show", child]);
    assert_eq!(held["status"], "quarantined");
    assert_eq!(held["description"], description);
    let run_view = ok(command()
        .env("SHUNT_API_KEY", key)
        .env("SHUNT_AGENT_RUN", run)
        .env("SHUNT_AGENT_EXECUTION", execution.to_string())
        .env("SHUNT_SERVER", origin)
        .args(["issue", "show", child])
        .output()
        .unwrap());
    assert_eq!(run_view["title"], "new issue");
    assert_eq!(run_view["parent"], parent);
    assert_eq!(
        instance.issue(&["show", &parent])["blockers"][0]["kind"],
        "child"
    );
    let mut no_parent = body.clone();
    no_parent.as_object_mut().unwrap().remove("parent");
    assert_eq!(post(&endpoint, key, no_parent).status(), 409);
    assert_eq!(run_view["description"], description);
    assert!(held["state_entry_version"].is_null());
    assert_eq!(held["blocks"], json!([dependent]));
    assert_eq!(held["blockers"][0]["issue_id"], prerequisite);
    let proposed_event = activity(&instance, child)
        .into_iter()
        .find(|event| event["kind"] == "issue_proposed")
        .unwrap();
    for peer in [&dependent, &prerequisite] {
        let edge = activity(&instance, peer)
            .into_iter()
            .find(|event| event["kind"] == "blocking_relations_added")
            .unwrap();
        assert_eq!(edge["sequence"], proposed_event["sequence"]);
        assert_eq!(edge["actor"], "run");
        assert!(edge["run_id"].is_null());
    }
    let mut different = body.clone();
    different["description"] = json!("different Markdown");
    assert_eq!(post(&endpoint, key, different).status(), 409);
    let mut different = body.clone();
    different["blocked_by"] = json!([]);
    assert_eq!(post(&endpoint, key, different).status(), 409);
    assert_eq!(submit(), created);
    assert_eq!(
        post(&endpoint, key, body.clone()).json::<Value>().unwrap(),
        created
    );
    let review = format!("{url}/v1/projects/default/issues/{child}/review");
    for role in [key, RUNNER, &integration] {
        assert_eq!(
            post(
                &review,
                role,
                json!({"base_version":1,"decision":"approve"})
            )
            .status(),
            403
        );
    }
    assert_eq!(
        post(
            &review,
            owner,
            json!({"base_version":2,"decision":"approve"})
        )
        .status(),
        409
    );
    ok(invoke(
        origin,
        owner,
        &[
            "--project",
            "work/default",
            "issue",
            "approve",
            child,
            "--base-version",
            "1",
        ],
    ));
    let approved = instance.issue(&["show", child]);
    assert_eq!(
        approved["workflow_state"],
        WorkflowStateId::IMPLEMENT.as_str()
    );
    assert_eq!(approved["state_entry_version"], 2);
    assert_eq!(approved["proposal"]["decision"], "approved");
    assert_eq!(submit(), created);
}

#[test]
fn rejecting_a_proposal_withdraws_only_affected_duplicate_routes() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let url = &instance.url;
    let origin = &instance.origin;
    let owner = &instance.owner;
    let parent = create_named(&instance, "parent");
    let (_stream, agent, execution) = admit_named(&instance);
    let key = agent["run_key"].as_str().unwrap();
    claim_issue(origin, &agent, execution, &parent);
    let run = agent["run_id"].as_str().unwrap();
    let child = post(
        &proposal_path(origin, run),
        key,
        json!({"execution_id":execution,"request_id":Uuid::new_v4(),"title":"child","blocks":[parent]}),
    )
    .error_for_status()
    .unwrap()
    .json::<Value>()
    .unwrap()["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let open = create_named(&instance, "open canonical");
    let alias = create_named(&instance, "alias");
    let direct = |args: &[&str]| {
        let mut command = instance.cli();
        command.env("SHUNT_PROJECT", "work/default").args(args);
        ok(command.output().unwrap())
    };
    direct(&["issue", "duplicate", "add", &child, &open]);
    direct(&["issue", "duplicate", "add", &alias, &child]);
    let peer = instance.issue(&[
        "create",
        "observer",
        "--blocked-by",
        &alias,
        "--blocked-by",
        &child,
    ])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let before = instance.issue(&["show", &peer]);
    let version = instance.issue(&["show", &child])["version"].to_string();
    direct(&["issue", "reject", &child, "--base-version", &version]);
    let changed = instance.issue(&["show", &peer]);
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
        instance.issue(&["show", &parent])["blockers"][0]["withdrawn"],
        true
    );
    assert!(
        instance.issue(&["show", &open])["workflow_state"] == WorkflowStateId::IMPLEMENT.as_str()
    );
    // This retarget keeps the same root and removes the rejected issue from only the alias route.
    direct(&["issue", "duplicate", "move", &alias, &child, &open]);
    let restored = instance.issue(&["show", &peer]);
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
        &format!("{url}/v1/projects/default/issues/{child}/activity?snapshot=true"),
        owner,
        WAIT,
    ));
    assert_eq!(
        snapshot["issue"],
        json!({
            "issue_id": child,
            "version": instance.issue(&["show", &child])["version"],
            "workflow_revision": shunt::workflow::WORKFLOW_REVISION,
            "available_actions": [],
            "status": "rejected",
        })
    );
}

#[test]
fn owner_reviews_sibling_proposals_by_qualified_issue_number() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let url = &instance.url;
    let origin = &instance.origin;
    let owner = &instance.owner;
    let workflow = Uuid::new_v4();
    let workflow_id = workflow.to_string();
    let work = Uuid::new_v4();
    let backlog = Uuid::new_v4();
    let definition: Value = post(
        &format!("{url}/v1/workflows"),
        owner,
        json!({
            "id":workflow,"name":"Review fixture","initial_state_id":work,
            "states":[
                {"id":work,"name":"Work","position":0,"category":"active"},
                {"id":backlog,"name":"Backlog","position":1,"category":"backlog"}
            ],"transitions":[]
        }),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    post(
        &format!("{url}/v1/projects"),
        owner,
        json!({"id":"ops","name":"Ops Team","workflow_id":workflow,"workflow_revision":definition["revision"]}),
    )
    .error_for_status()
    .unwrap();
    let repo = root.path().join("repo");
    let revision = fixture_repository(&repo);
    http()
        .put(format!(
            "{url}/v1/projects/ops/context/items/{}",
            Uuid::new_v4()
        ))
        .bearer_auth(owner)
        .json(&json!({"base_revision":0,"item":{
            "scope":{"scope":"project","project_id":"ops"},"position":0,"name":"repo",
            "payload":{"kind":"repository","source":repo,"reference":"HEAD","checkout_dir":"ops"}
        }}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    let created: Value = post(
        &format!("{url}/v1/projects/ops/issues"),
        owner,
        json!({"request_id":Uuid::new_v4(),"title":"parent"}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    let parent = created["issue_id"].as_str().unwrap();
    let (stream, agent, execution) = admit_scope(&instance, "ops", &workflow_id, &work.to_string());
    let run = agent["run_id"].as_str().unwrap();
    let key = agent["run_key"].as_str().unwrap();
    claim_issue(origin, &agent, execution, parent);
    let propose = |blocks_parent| {
        let child: Value = post(
            &proposal_path(origin, run),
            key,
            json!({"execution_id":execution,"request_id":Uuid::new_v4(),
                "title":"proposed child","blocks":if blocks_parent { vec![parent] } else { vec![] }}),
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
    let show = |number| instance.issue(&["show", &format!("work/ops/{number}")]);
    let target = |id: &str| format!("{url}/v1/projects/ops/issues/{id}/review");
    let body = json!({"decision":"approve","base_version":1});
    let list = |project, more: &[&str]| {
        let mut args = vec![
            "--project",
            project,
            "issue",
            "list",
            "--pending-proposals",
            "--json",
        ];
        args.extend_from_slice(more);
        ok(invoke(origin, owner, &args))
    };
    let first = list("work/ops", &["--limit", "1", "--search", "proposed"]);
    assert_eq!(first["items"][0]["issue_id"], approve);
    assert_eq!(first["items"][0]["version"], 1);
    let cursor = first["next_cursor"].as_str().unwrap();
    assert!(
        list("work/default", &[])["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    for (project, search) in [("default", "proposed"), ("ops", "different")] {
        assert_eq!(
            http()
                .get(format!("{url}/v1/projects/{project}/issues"))
                .bearer_auth(owner)
                .query(&[
                    ("pending_proposals", "true"),
                    ("search", search),
                    ("cursor", cursor)
                ])
                .send()
                .unwrap()
                .status(),
            422
        );
    }
    let original = show(2);
    assert_eq!(original["issue_id"], approve);
    assert_eq!(original["status"], "quarantined");
    let (_, integration) = register_actor_with(
        instance.instance_cli(),
        url,
        owner,
        "tracer",
        &root.path().join("integration.key"),
    );
    for denied in [RUNNER, &integration, key] {
        assert_eq!(post(&target(&approve), denied, body.clone()).status(), 403);
    }
    let wrong = post(
        &format!("{url}/v1/projects/default/issues/{approve}/review"),
        owner,
        body.clone(),
    );
    let missing = post(&target(&Uuid::nil().to_string()), owner, body.clone());
    assert_eq!(wrong.status(), 404);
    assert_eq!(missing.status(), wrong.status());
    assert_eq!(missing.bytes().unwrap(), wrong.bytes().unwrap());
    assert_eq!(
        post(
            &format!("{url}/v1/issues/{approve}/review"),
            owner,
            body.clone()
        )
        .status(),
        404
    );
    assert_eq!(
        post(
            &target(&approve),
            owner,
            json!({"decision":"approve","base_version":2})
        )
        .status(),
        409
    );
    assert_eq!(show(2), original);

    let review = |decision, reference| {
        ok(invoke(
            origin,
            owner,
            &["issue", decision, reference, "--base-version", "1"],
        ));
    };
    review("approve", "work/ops/2");
    let approved = show(2);
    assert_eq!(approved["workflow_state"], work.to_string());
    assert_eq!(approved["state_entry_version"], 2);

    assert_eq!(approved["proposal"]["reviewer"], "user");
    assert_eq!(post(&target(&approve), owner, body.clone()).status(), 409);

    let before = show(1);
    handoff_cli(
        origin,
        key,
        run,
        &execution.to_string(),
        parent,
        &before["version"].to_string(),
    );
    let blocked = show(1);
    assert_eq!(blocked["status"], "blocked");
    assert_eq!(show(3)["issue_id"], reject);
    review("reject", "work/ops/3");
    assert_eq!(show(3)["status"], "rejected");
    let next = list("work/ops", &["--cursor", cursor, "--search", "proposed"]);
    assert_eq!(next["items"].as_array().unwrap().len(), 1);
    assert_eq!(next["items"][0]["issue_id"], pending);
    assert_eq!(next["items"][0]["number"], 4);
    assert!(next["next_cursor"].is_null());
    let table = invoke(
        origin,
        owner,
        &[
            "--project",
            "work/ops",
            "issue",
            "list",
            "--pending-proposals",
            "--output",
            "table",
        ],
    );
    assert!(table.status.success());
    let rendered = String::from_utf8(table.stdout).unwrap();
    assert!(
        rendered.contains("VERSION") && rendered.contains("work/ops/4"),
        "{rendered}"
    );
    let ordinary = ok(invoke(
        origin,
        owner,
        &["--project", "work/ops", "issue", "list", "--json"],
    ));
    assert_eq!(ordinary["items"].as_array().unwrap().len(), 4);
    for denied in [RUNNER, &integration, key] {
        assert_eq!(
            http()
                .get(format!(
                    "{url}/v1/projects/ops/issues?pending_proposals=true"
                ))
                .bearer_auth(denied)
                .send()
                .unwrap()
                .status(),
            403
        );
    }
    let unblocked = show(1);
    assert_eq!(unblocked["blockers"][0]["withdrawn"], true);
    assert_eq!(
        unblocked["version"],
        blocked["version"].as_i64().unwrap() + 1
    );
    wait_until(|| {
        queue(origin, &agent, execution)
            .iter()
            .any(|row| row["issue"] == parent)
    });
    wait_until(|| {
        queue(origin, &agent, execution)
            .iter()
            .any(|row| row["issue"] == approve)
    });

    post(
        &format!("{origin}/v1/runs/{run}/finish"),
        key,
        json!({"execution_id":execution,
            "report":{"process":{"status":"exited","code":0,"checkouts":[{"checkout_dir":"ops","commit":revision}]}}}),
    )
    .error_for_status()
    .unwrap();
    stop(origin, run, &execution.to_string());
    drop(stream);
    for action in ["pause", "archive"] {
        ok(invoke(
            origin,
            owner,
            &[
                "--project",
                "work/ops",
                "project",
                action,
                "--base-revision",
                "1",
            ],
        ));
    }
    assert_eq!(post(&target(&pending), owner, body).status(), 409);
    assert_eq!(show(4)["status"], "quarantined");
    assert_eq!(show(4)["version"], 1);
}

#[test]
fn free_agent_skips_quarantined_child_until_owner_approves_initial_state() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let url = &instance.url;
    let origin = &instance.origin;
    let owner = &instance.owner;
    create_named(&instance, "creator");
    let (_stream, agent, execution) = admit_named(&instance);
    let key = agent["run_key"].as_str().unwrap();
    let run = agent["run_id"].as_str().unwrap();
    let body =
        json!({"execution_id":execution,"request_id":Uuid::new_v4(),"title":"await supervisor"});
    let created = post(&proposal_path(origin, run), key, body)
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .unwrap();
    let child = created["issue_id"].as_str().unwrap();
    let witness = create_named(&instance, "eligible issue");

    wait_until(|| {
        queue(origin, &agent, execution)
            .iter()
            .any(|row| row["issue"] == witness)
    });
    let eligible = queue(origin, &agent, execution);
    assert!(eligible.iter().any(|entry| entry["issue"] == witness));
    assert!(!eligible.iter().any(|entry| entry["issue"] == child));
    let quarantined = instance.issue(&["show", child]);
    assert!(quarantined["claim"].is_null());
    assert_eq!(quarantined["status"], "quarantined");
    assert_eq!(quarantined["version"], 1);
    let mut subscription = sse_stream(
        &format!(
            "{url}/v1/projects/default/issues/{child}/activity?state={}&snapshot=true",
            WorkflowStateId::IMPLEMENT.as_str()
        ),
        owner,
        WAIT,
    );
    assert!(frame(&mut subscription)["issue"].is_null());
    ok(invoke(
        origin,
        owner,
        &[
            "--project",
            "work/default",
            "issue",
            "approve",
            child,
            "--base-version",
            "1",
        ],
    ));
    let entry = frame(&mut subscription);
    assert_eq!(entry["event"]["kind"], "proposal_approved");
    assert_eq!(entry["event"]["membership"], "entered");
    let approved = instance.issue(&["show", child]);
    assert_eq!(approved["state_entry_version"], 2);
    assert_eq!(
        approved["workflow_state"],
        WorkflowStateId::IMPLEMENT.as_str()
    );
    assert_eq!(approved["proposal"]["decision"], "approved");
    claim_issue(origin, &agent, execution, child);
    assert_eq!(instance.issue(&["show", child])["status"], "claimed");
}

#[test]
fn proposal_uses_the_runs_configured_workflow_without_a_claim() {
    const BUILD: &str = "10000000-0000-4000-8000-000000000002";
    const SHIPPED: &str = "10000000-0000-4000-8000-000000000003";
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let url = &instance.url;
    let origin = &instance.origin;
    let owner = &instance.owner;
    let graph = instance.install_default_workflow(json!({
        "id": "10000000-0000-4000-8000-000000000040", "name": "Proposal fixture", "revision": 13,
        "initial_state_id": BUILD,
        "states": [
            {"id":BUILD,"name":"Build","position":0,"category":"active"},
            {"id":SHIPPED,"name":"Shipped","position":1,"category":"terminal"}
        ],
        "transitions": [{"id":"10000000-0000-4000-8000-000000000041","action":"complete",
            "source_state_id":BUILD,"destination_state_id":SHIPPED,"actors":[{"kind":"agent"}]}],
    }));
    let workflow = graph["id"].as_str().unwrap();
    create_named(&instance, "configured issue");
    let (_stream, agent, execution) = admit_scope(&instance, "default", workflow, BUILD);
    let key = agent["run_key"].as_str().unwrap();
    let run = agent["run_id"].as_str().unwrap();
    let created: Value = post(
        &proposal_path(origin, run),
        key,
        json!({
            "execution_id":execution,"request_id":Uuid::new_v4(),"title":"imported prerequisite"
        }),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    let issue = created["issue_id"].as_str().unwrap();
    assert_eq!(instance.issue(&["show", issue])["status"], "quarantined");
    post(
        &format!("{url}/v1/projects/default/issues/{issue}/review"),
        owner,
        json!({"base_version":1,"decision":"approve"}),
    )
    .error_for_status()
    .unwrap();
    let after = instance.issue(&["show", issue]);
    assert_eq!(after["workflow_revision"], graph["revision"]);
    assert_eq!(after["workflow_state"], BUILD);
}

#[test]
fn foreign_handoff_filters_claim_view_and_replay_but_keeps_owner_proof() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let url = &instance.url;
    let origin = &instance.origin;
    let owner = &instance.owner;
    let first = create_named(&instance, "foreign-only parent");
    let second = create_named(&instance, "mixed parent");
    let (stream, run, execution) = admit_named(&instance);
    let run_id = run["run_id"].as_str().unwrap();
    let key = run["run_key"].as_str().unwrap();
    let project: Value = http()
        .get(format!("{url}/v1/projects/default/pickup"))
        .bearer_auth(owner)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    post(
        &format!("{url}/v1/projects"),
        owner,
        json!({
            "id":"ops","name":"Ops","workflow_id":project["default_workflow_id"],
            "workflow_revision":shunt::workflow::WORKFLOW_REVISION
        }),
    )
    .error_for_status()
    .unwrap();
    let create = |body| -> Value {
        post(&format!("{url}/v1/projects/ops/issues"), owner, body)
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    let canonical = create(json!({
        "request_id":Uuid::new_v4(), "title":"foreign canonical task"
    }));
    let alias = create(json!({
        "request_id":Uuid::new_v4(), "title":"foreign alias task",
        "duplicate_of":canonical["issue_id"]
    }));
    let foreign = alias["issue_id"].as_str().unwrap();
    let local = create_named(&instance, "local prerequisite");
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
            &format!("{origin}/v1/agents/{run_id}/issues/{issue}/handoff"),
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
    // Inspect a candidate and its dependents before taking any claims.
    let run_issue = |verb: &str, issue: &str| {
        command()
            .env("SHUNT_SERVER", origin)
            .env("SHUNT_API_KEY", key)
            .env("SHUNT_AGENT_RUN", run_id)
            .env("SHUNT_AGENT_EXECUTION", execution.to_string())
            .args(["issue", verb, issue])
            .output()
            .unwrap()
    };
    let put = reqwest::Method::PUT;
    let delete = reqwest::Method::DELETE;
    assert_eq!(set(url, put.clone(), &first, foreign, owner), 204);
    let hidden = ok(run_issue("show", "1"));
    assert_eq!(hidden["issue_id"], first);
    assert_eq!(hidden["effective_status"], "blocked");
    assert_eq!(hidden["blocked_by"], json!([]));
    assert_eq!(hidden["blocked_by_truncated"], false);
    assert_private(&hidden);
    for reference in [foreign, "work/ops/1"] {
        let denied = run_issue("show", reference);
        assert!(!denied.status.success() && denied.stdout.is_empty());
        assert!(String::from_utf8_lossy(&denied.stderr).contains("HTTP 404"));
    }
    assert_eq!(set(url, put.clone(), &first, &local, owner), 204);
    assert_eq!(set(url, put, foreign, &local, owner), 204);
    let mixed = ok(run_issue("show", &first));
    assert_eq!(
        mixed["blocked_by"],
        json!([{"issue_id":local,"canonical_issue_id":local}])
    );
    assert_private(&mixed);
    let candidate = ok(run_issue("show", &local));
    assert_eq!(candidate["claimed"], false);
    assert_eq!(candidate["blocks"], json!([first]));
    assert_eq!(candidate["blocks_truncated"], false);
    assert_private(&candidate);
    assert!(!run_issue("actions", &local).status.success());
    assert_eq!(set(url, delete.clone(), &first, foreign, owner), 204);
    assert_eq!(set(url, delete.clone(), &first, &local, owner), 204);
    assert_eq!(set(url, delete, foreign, &local, owner), 204);

    let first_claim = claim_issue(origin, &run, execution, &first);
    let second_claim = claim_issue(origin, &run, execution, &second);
    let first_before = inspect(&first_claim);
    assert_eq!(ok(run_issue("actions", &first)), first_before);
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
    assert_eq!(set(origin, reqwest::Method::PUT, &first, foreign, key), 403);
    assert_eq!(set(url, reqwest::Method::PUT, &second, &local, owner), 204);
    let local_proof = json!([{"issue_id":local,"canonical_issue_id":local}]);

    let mut retained = Vec::new();

    for (issue, claim, mixed) in [
        (&first, &first_claim, false),
        (&second, &second_claim, true),
    ] {
        let before = inspect(claim);
        assert_eq!(set(url, reqwest::Method::PUT, issue, foreign, owner), 204);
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
        let owned = instance.issue(&["show", issue]);
        assert_eq!(owned["status"], "claimed");
        for (authority, attempt, observed, status) in [
            (key, execution, version - 1, 409),
            (key, Uuid::new_v4(), version, 403),
            (owner.as_str(), execution, version, 404),
        ] {
            assert_eq!(
                handoff(issue, authority, attempt, observed).status(),
                status
            );
        }
        assert_eq!(instance.issue(&["show", issue]), owned);
        let claim_id = claim.rsplit('/').next().unwrap();
        let receipt = handoff_cli(
            origin,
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
        let released = instance.issue(&["show", issue]);
        assert_eq!(released["status"], "blocked");
        assert_eq!(released["state_entry_version"], view["state_entry_version"]);
        assert_eq!(released["version"], version + 1);
        assert_eq!(released["strikes"], 0);
        if !mixed {
            assert_eq!(instance.issue(&["show", &second])["status"], "claimed");
        }
        let history_now = instance.history(run_id);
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
            set(url, reqwest::Method::DELETE, issue, foreign, owner),
            204
        );
        if mixed {
            assert_eq!(set(url, reqwest::Method::DELETE, issue, &local, owner), 204);
        }
        let reacquired = claim_issue(origin, &run, execution, issue);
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
                    "{url}/v1/projects/default/issues/{issue}/claims/{}/revoke",
                    reacquired.rsplit('/').next().unwrap()
                ),
                owner,
                json!(null),
            )
            .error_for_status()
            .unwrap();
        } else {
            assert_eq!(set(url, reqwest::Method::PUT, issue, &local, owner), 204);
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
    let finished: Value = post(&format!("{origin}/v1/runs/{run_id}/finish"), key,
        json!({"execution_id":execution,"report":{"process":{"status":"exited","code":0,"checkouts":[]}}}))
        .error_for_status().unwrap().json().unwrap();
    assert_eq!(finished["outcome"], "progress");
    stop(origin, run_id, &execution.to_string());
    drop(stream);
    let record = instance.history(run_id);
    stop_server(server);
    let db = Connection::open_with_flags(
        instance.database(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    for (claim, _) in &retained {
        let (actor, count): (String, i64) = db.query_row(
            "SELECT actor,count(*) FROM activity WHERE kind='claim_handoff_confirmed' AND claim_id=?",
            [claim], |row| Ok((row.get(0)?,row.get(1)?)),
        ).unwrap();
        assert_eq!((actor.as_str(), count), (run_id, 1));
    }
    drop(db);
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
