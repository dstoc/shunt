use super::blockers::{
    actor_complete, actor_observation, assert_no_available_work, new_issue, routing,
};
use super::declarations::{
    COMPLETE_FIRST, agent_history, availability_stream, connect_work, install_agent_policy,
};
use super::quarantine::{post, stop};
use super::*;
use std::io::Read;

fn set(url: &str, key: &str, base: i64, paused: bool) -> reqwest::blocking::Response {
    http()
        .put(format!("{url}/v1/projects/default/pickup"))
        .bearer_auth(key)
        .json(&json!({"base_revision":base,"paused":paused}))
        .send()
        .unwrap()
}

fn project(url: &str, args: &[&str]) -> Value {
    let output = command()
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", url)
        .env("SHUNT_PROJECT", "default")
        .args(["project"])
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

fn events(fixture: &Fixture) -> Vec<(String, String, i64)> {
    Connection::open(&fixture.db)
        .unwrap()
        .prepare(
            "SELECT kind,project_id,project_pickup_revision FROM activity
             WHERE project_pickup_revision IS NOT NULL AND actor='user' ORDER BY sequence",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn owner_controls_selected_project_pickup_without_enabling_sibling_dispatch() {
    let mut fixture = Fixture::new();
    let (server, url) = fixture.server("");
    let default = project(&url, &["show"]);
    assert_eq!(default["agent_pickup_supported"], true);
    let name = "Ops / Night Shift";
    project(
        &url,
        &[
            "create",
            "ops-7",
            "--name",
            name,
            "--workflow-id",
            default["default_workflow_id"].as_str().unwrap(),
            "--workflow-revision",
            &shunt::workflow::WORKFLOW_REVISION.to_string(),
        ],
    );
    let owner = |url: &str, selector: &str, command_args: &[&str]| {
        command()
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", url)
            .args(["--project", selector])
            .args(command_args)
            .output()
            .unwrap()
    };
    let scoped = |url: &str, selector: &str, command_args: &[&str]| -> Value {
        let output = owner(url, selector, command_args);
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let initial = scoped(&url, name, &["project", "show"]);
    assert_eq!(initial["project_id"], "ops-7");
    assert_eq!(initial["name"], name);
    assert_eq!(initial["agent_pickup_supported"], false);
    assert_eq!(initial["paused"], false);
    assert_eq!(initial["revision"], 1);
    assert_eq!(scoped(&url, "default", &["project", "show"]), default);

    let pickup = |method: reqwest::Method, id: &str, key, body: Option<Value>| {
        let req = http()
            .request(method, format!("{url}/v1/projects/{id}/pickup"))
            .bearer_auth(key);
        match body {
            Some(body) => req.json(&body).send().unwrap(),
            None => req.send().unwrap(),
        }
    };
    use reqwest::Method;
    let pause = json!({"paused":true,"base_revision":1});
    for key in [RUNNER, EXTERNAL] {
        assert_eq!(pickup(Method::GET, "ops-7", key, None).status(), 403);
        assert_eq!(
            pickup(Method::PUT, "ops-7", key, Some(pause.clone())).status(),
            403
        );
    }
    assert_eq!(pickup(Method::GET, "unknown", USER, None).status(), 404);
    assert_eq!(
        pickup(Method::PUT, "unknown", USER, Some(pause.clone())).status(),
        404
    );
    let missing = owner(&url, "ops / Night Shift", &["project", "show"]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("unknown project"));
    let unsupported = owner(&url, name, &["project", "list"]);
    assert!(!unsupported.status.success());
    assert!(String::from_utf8_lossy(&unsupported.stderr).contains("--project is supported only"));

    let paused = scoped(&url, name, &["project", "pause", "--base-revision", "1"]);
    assert_eq!(paused["agent_pickup_supported"], false);
    assert_eq!(paused["paused"], true);
    assert_eq!(paused["revision"], 2);
    assert_eq!(
        pickup(Method::PUT, "ops-7", USER, Some(pause.clone()))
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        paused
    );
    assert_eq!(project(&url, &["show"]), default);

    let created = scoped(&url, name, &["issue", "create", "--task", "sibling work"]);
    let sibling = cli(&url, &["show", "ops-7/1"]);
    assert_eq!(sibling["issue_id"], created["issue_id"]);
    assert_eq!(sibling["hold_reason"], "project_pickup_paused");
    install_agent_policy(&url);
    assert_no_available_work(&url);

    let resumed = scoped(
        &url,
        "ops-7",
        &["project", "resume", "--base-revision", "2"],
    );
    assert_eq!(resumed["agent_pickup_supported"], false);
    assert_eq!(resumed["paused"], false);
    assert_eq!(resumed["revision"], 3);
    assert_eq!(
        scoped(&url, name, &["project", "resume", "--base-revision", "2"]),
        resumed
    );
    assert_eq!(
        pickup(Method::PUT, "ops-7", USER, Some(pause)).status(),
        409
    );
    assert_eq!(
        pickup(Method::GET, "ops-7", USER, None)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        resumed
    );
    assert_eq!(project(&url, &["show"]), default);
    assert_no_available_work(&url);
    assert_eq!(
        cli(&url, &["show", "ops-7/1"])["hold_reason"],
        "runner_unavailable"
    );

    let restored = restore::restore_copy(&fixture, server);
    let expected = [
        ("project_pickup_paused".into(), "ops-7".into(), 2),
        ("project_pickup_resumed".into(), "ops-7".into(), 3),
    ];
    assert_eq!(events(&fixture), expected);
    fixture.db = restored.join("shunt.sqlite");
    assert_eq!(events(&fixture), expected);
    let (_server, url) = fixture.server("");
    assert_eq!(scoped(&url, name, &["project", "show"]), resumed);
    assert_eq!(project(&url, &["show"]), default);
}

#[test]
fn project_pause_fences_fresh_operations_and_preserves_exact_replay() {
    let fixture = Fixture::new();
    let (server, url) = fixture.server("");
    routing(&url, &["external work"]);
    let metadata = project(&url, &["show"]);
    assert_eq!(metadata["project_id"], "default");
    assert_eq!(metadata["name"], metadata["project_id"]);
    let first = blockers::new_default_issue(&url, "first agent issue");
    let second = blockers::new_default_issue(&url, "second agent issue");
    let actor = blockers::new_default_issue(&url, "external work");
    let second_before = cli(&url, &["show", &second]);
    let actor_before = actor_observation(&url, &actor);
    let control = project(&url, &["show"]);
    assert_eq!(control["project_id"], "default");
    assert_eq!(control["paused"], false);
    assert_eq!(control["revision"], 1);
    let configured_path = format!("{url}/v1/project/pickup");
    let retired = http()
        .put(&configured_path)
        .bearer_auth(USER)
        .json(&json!({"base_revision":1,"paused":true}))
        .send()
        .unwrap();
    assert_eq!(retired.status(), 404);
    assert_eq!(
        http()
            .get(&configured_path)
            .bearer_auth(USER)
            .send()
            .unwrap()
            .status(),
        404
    );
    let qualified_path = format!("{url}/v1/projects/default/pickup");
    let configured: Value = http()
        .get(&qualified_path)
        .bearer_auth(USER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(configured, control);
    for denied in [RUNNER, EXTERNAL] {
        assert_eq!(set(&url, denied, 1, true).status(), 403);
        assert_eq!(
            http()
                .get(&qualified_path)
                .bearer_auth(denied)
                .send()
                .unwrap()
                .status(),
            403
        );
    }
    let mut stream = availability_stream(&url, WAIT);
    let offer = frame(&mut stream);
    let registration = json!({"request":Uuid::new_v4(),"available":offer});
    let register = |body: &Value| post(&format!("{url}/v1/agent-launches"), RUNNER, body.clone());
    let paused = project(&url, &["pause", "--base-revision", "1"]);
    assert_eq!(paused["revision"], 2);
    assert_eq!(set(&url, USER, 1, true).json::<Value>().unwrap(), paused);
    assert_eq!(set(&url, USER, 1, false).status(), 409);
    assert_eq!(register(&registration).status(), 409);
    assert_eq!(
        cli(&url, &["show", &second])["hold_reason"],
        "project_pickup_paused"
    );
    assert_eq!(actor_observation(&url, &actor), actor_before);
    assert_eq!(actor_complete(&url, &actor, &actor_before).status(), 200);

    let resumed = project(&url, &["resume", "--base-revision", "2"]);
    assert_eq!(resumed["revision"], 3);
    assert_eq!(resumed["paused"], false);
    let assignment: Value = register(&registration)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let run = assignment["run_id"].as_str().unwrap();
    let key = assignment["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    assert_eq!(set(&url, key, 3, true).status(), 403);
    let start = |execution| {
        post(
            &format!("{url}/v1/runs/{run}/start"),
            key,
            json!({"execution_id":execution}),
        )
    };
    project(&url, &["pause", "--base-revision", "3"]);
    assert_eq!(register(&registration).json::<Value>().unwrap(), assignment);
    assert_eq!(start(execution).status(), 409);
    assert_eq!(agent_history(&url, run)["stop_pending"], false);

    project(&url, &["resume", "--base-revision", "4"]);
    assert_eq!(start(execution).status(), 204);
    let queue = || {
        http()
            .get(format!("{url}/v1/agents/{run}/queue"))
            .bearer_auth(key)
            .query(&[("execution_id", execution)])
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Vec<Value>>()
            .unwrap()
    };
    let candidates = queue();
    let claim_body = |issue: &str| {
        json!({"execution_id":execution,"request":Uuid::new_v4(),
        "candidate":candidates.iter().find(|candidate| candidate["issue"]==issue).unwrap()})
    };
    let pickup = |body: Value| post(&format!("{url}/v1/agents/{run}/claims"), key, body);
    let first_request = claim_body(&first);
    let second_request = claim_body(&second);
    let claim: String = pickup(first_request.clone())
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    project(&url, &["pause", "--base-revision", "5"]);
    assert_eq!(start(execution).status(), 204);
    assert_eq!(start(Uuid::new_v4()).status(), 403);
    assert!(queue().is_empty());
    assert_eq!(pickup(first_request).json::<String>().unwrap(), claim);
    assert_eq!(pickup(second_request).status(), 409);
    let candidate_after = cli(&url, &["show", &second]);
    assert_eq!(candidate_after["version"], second_before["version"]);
    assert!(candidate_after["claim"].is_null());
    let inspect: Value = http()
        .get(format!("{url}/v1/agents/{run}/claims/{claim}/workflow"))
        .bearer_auth(key)
        .query(&[("execution_id", execution)])
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(inspect["task"], "first agent issue");
    post(&format!("{url}/v1/agents/{run}/claims/{claim}/action"), key, json!({
        "execution_id":execution,"action":"complete",
        "body":{"base_version":inspect["version"],"workflow_revision":inspect["workflow_revision"]}
    })).error_for_status().unwrap();
    let finish = || {
        post(
            &format!("{url}/v1/runs/{run}/finish"),
            key,
            json!({"execution_id":execution,
        "report":{"process":{"status":"exited","code":0,"revision":fixture.revision}}}),
        )
    };
    let receipt: Value = finish().error_for_status().unwrap().json().unwrap();
    assert_eq!(receipt["outcome"], "progress");
    assert_eq!(finish().json::<Value>().unwrap(), receipt);
    stop(&url, run, &execution.to_string());
    let history = agent_history(&url, run);
    assert_eq!(history["claims"].as_array().unwrap().len(), 1);
    assert_eq!(history["claims"][0]["outcome"], "transitioned");
    assert_eq!(history["stop_pending"], false);
    assert_eq!(set(&url, USER, 1, true).status(), 409);
    drop(stream);
    assert_no_available_work(&url);
    activity::stop_activity_server(server);
    assert_eq!(
        events(&fixture),
        ["paused", "resumed", "paused", "resumed", "paused"]
            .into_iter()
            .enumerate()
            .map(|(i, kind)| (
                format!("project_pickup_{kind}"),
                "default".into(),
                i as i64 + 2
            ))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        Connection::open(&fixture.db)
            .unwrap()
            .query_row("SELECT count(*) FROM runs", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[test]
fn project_pause_rolls_back_when_activity_cannot_be_written() {
    let fixture = Fixture::new();
    let (server, url) = fixture.server("");
    let before = project(&url, &["show"]);
    activity::stop_activity_server(server);
    fail_activity(&fixture.db, "project_pickup_paused");

    let (server, url) = fixture.server("");
    assert_eq!(set(&url, USER, 1, true).status(), 500);
    assert_eq!(project(&url, &["show"]), before);
    activity::stop_activity_server(server);
    assert!(events(&fixture).is_empty());
}

#[test]
fn pickup_pause_and_restore_hold_release_independently() {
    let mut fixture = Fixture::new();
    let (server, url) = fixture.server("");
    install_agent_policy(&url);
    let issue = new_issue(&url, "eligible after both holds clear");
    let agent = blockers::Agent::start(&url);
    agent.finish(&url, &fixture.revision, 0);
    let paused = project(&url, &["pause", "--base-revision", "1"]);
    let run = agent.id().to_owned();
    let execution = agent.execution.to_string();
    drop(agent);
    fixture.db = restore::restore_copy(&fixture, server).join("shunt.sqlite");

    assert_eq!(events(&fixture).len(), 1);
    let (_server, url) = fixture.server("");
    assert_eq!(project(&url, &["show"]), paused);
    let hold = http()
        .get(format!("{url}/v1/restore"))
        .bearer_auth(USER)
        .send()
        .unwrap()
        .json::<Value>()
        .unwrap()["restore_id"]
        .clone();
    let activate = || {
        post(
            &format!("{url}/v1/restore"),
            USER,
            json!({"restore_id":hold,"original_fenced":true}),
        )
    };
    assert_eq!(activate().status(), 409);
    project(&url, &["resume", "--base-revision", "2"]);
    assert_no_available_work(&url);
    assert_eq!(activate().status(), 409);
    project(&url, &["pause", "--base-revision", "3"]);
    stop(&url, &run, &execution);
    assert_eq!(activate().status(), 200);
    assert_eq!(project(&url, &["show"])["paused"], true);

    let calls = fixture.root.path().join("calls");
    let mut observer = connect_work(
        &url,
        RUNNER,
        &serde_json::to_value(shunt::runner_declaration::Declaration::local_command()).unwrap(),
        WAIT,
    );
    let _runner = run_runner(&url, COMPLETE_FIRST, &[&calls]);
    let mut frames = String::new();
    observer.read_to_string(&mut frames).unwrap();
    assert!(frames.contains("superseded") && !frames.contains("data:"));
    assert!(!calls.exists());
    assert!(cli(&url, &["show", &issue])["claim"].is_null());
    project(&url, &["resume", "--base-revision", "4"]);
    let marker = calls.with_extension("run");
    wait_until(|| marker.exists());
    let run = fs::read_to_string(marker).unwrap();
    wait_until(|| {
        let history = agent_history(&url, run.trim());
        history["settlement"]["outcome"] == "progress" && history["stop_pending"] == false
    });
    assert_eq!(
        agent_history(&url, run.trim())["claims"][0]["issue_id"],
        issue
    );
    assert_eq!(fs::read_to_string(calls).unwrap(), "invoked\n");
}

#[test]
fn owner_changes_only_the_selected_projects_default_workflow() {
    let mut fixture = Fixture::new();
    let definition = activity::queue_workflow(&fixture);
    let graph: Value = serde_json::from_slice(&fs::read(&definition).unwrap()).unwrap();
    let alternate = graph["id"].as_str().unwrap();
    let (server, url) = fixture.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    let configured = project(&url, &["show"]);
    let starter = configured["default_workflow_id"].as_str().unwrap();
    let name = "Ops / Night Shift";
    project(
        &url,
        &[
            "create",
            "ops-7",
            "--name",
            name,
            "--workflow-id",
            starter,
            "--workflow-revision",
            &shunt::workflow::WORKFLOW_REVISION.to_string(),
        ],
    );
    let scoped = |url: &str, selector: &str, args: &[&str]| -> Value {
        let output = command()
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", url)
            .args(["--project", selector])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let update = |url: &str, project: &str, key: &str, base: i64, workflow: &str| {
        http()
            .put(format!("{url}/v1/projects/{project}/default-workflow"))
            .bearer_auth(key)
            .json(&json!({"base_revision":base,"workflow_id":workflow}))
            .send()
            .unwrap()
    };
    let before = scoped(&url, name, &["project", "show"]);
    assert_eq!(before["default_workflow_id"], starter);
    assert_eq!(before["default_workflow_revision"], 1);
    let request = Uuid::new_v4().to_string();
    let create = [
        "issue",
        "create",
        "--task",
        "existing sibling issue",
        "--request-id",
        &request,
    ];
    let original = scoped(&url, name, &create);
    let first = cli(&url, &["show", "ops-7/1"]);
    assert_eq!(first["issue_id"], original["issue_id"]);
    assert_eq!(
        first["workflow_state"],
        shunt::workflow::WorkflowStateId::IMPLEMENT.as_str()
    );

    for key in [RUNNER, EXTERNAL] {
        assert_eq!(update(&url, "ops-7", key, 1, alternate).status(), 403);
    }
    assert_eq!(update(&url, "unknown", USER, 1, alternate).status(), 404);
    assert_eq!(scoped(&url, "ops-7", &["project", "show"]), before);

    let changed = scoped(
        &url,
        name,
        &[
            "project",
            "set-default-workflow",
            alternate,
            "--base-revision",
            "1",
        ],
    );
    assert_eq!(changed["project_id"], "ops-7");
    assert_eq!(changed["default_workflow_id"], alternate);
    assert_eq!(changed["default_workflow_revision"], 2);
    assert_eq!(changed["revision"], before["revision"]);
    assert_eq!(
        update(&url, "ops-7", USER, 1, alternate)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        changed
    );
    assert_eq!(update(&url, "ops-7", USER, 1, starter).status(), 409);
    assert_eq!(project(&url, &["show"]), configured);
    assert_eq!(scoped(&url, name, &create), original);
    assert_eq!(cli(&url, &["show", "ops-7/1"]), first);

    scoped(
        &url,
        "ops-7",
        &["issue", "create", "--task", "new sibling issue"],
    );
    let second = cli(&url, &["show", "ops-7/2"]);
    assert_eq!(second["workflow_state"], activity::QUEUE_INITIAL);
    let other = blockers::new_default_issue(&url, "new configured issue");
    let other = cli(&url, &["show", &other]);
    assert_eq!(other["workflow_state"], first["workflow_state"]);

    fixture.db = restore::restore_copy(&fixture, server).join("shunt.sqlite");
    let db = Connection::open_with_flags(&fixture.db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap();
    let recorded: Vec<(String, String, i64, i64)> = db
        .prepare(
            "SELECT project_id,actor,project_default_workflow_revision,definition_revision
         FROM activity WHERE kind='project_default_workflow_changed'",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        recorded,
        [(
            "ops-7".into(),
            "user".into(),
            2,
            graph["revision"].as_i64().unwrap()
        )]
    );
    drop(db);

    let (_server, url) = fixture.server("");
    assert_eq!(scoped(&url, name, &["project", "show"]), changed);
    assert_eq!(project(&url, &["show"]), configured);
    assert_eq!(update(&url, "ops-7", USER, 2, starter).status(), 409);
    assert_eq!(scoped(&url, name, &create), original);
    assert_eq!(
        cli(&url, &["show", "ops-7/1"])["workflow_state"],
        first["workflow_state"]
    );
    assert_eq!(
        cli(&url, &["show", "ops-7/2"])["workflow_state"],
        second["workflow_state"]
    );
}

#[test]
fn default_workflow_changes_only_fresh_creates_and_preserves_original_receipts() {
    const ALTERNATE: &str = "10000000-0000-4000-8000-000000000020";
    const INTAKE: &str = "10000000-0000-4000-8000-000000000001";
    let mut fixture = Fixture::new();
    let (server, url) = activation::installed(&fixture);
    install_agent_policy(&url);
    let initial = project(&url, &["show"]);
    let starter = initial["default_workflow_id"].as_str().unwrap();
    let starter_revision = shunt::workflow::WORKFLOW_REVISION.to_string();
    let request = Uuid::new_v4().to_string();
    let create = [
        "create",
        "--task",
        "original task",
        "--request-id",
        &request,
    ];
    let original = cli(&url, &create);
    let issue = original["issue_id"].as_str().unwrap();
    let agent = blockers::Agent::start(&url);
    let claim = agent.claim(&url, issue);
    let inspect = || {
        http()
            .get(format!(
                "{url}/v1/agents/{}/claims/{claim}/workflow",
                agent.id()
            ))
            .bearer_auth(agent.key())
            .query(&[("execution_id", agent.execution)])
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap()
    };
    let claimed = inspect();
    let update = |url: &str, key: &str, version: i64, workflow: &str| {
        http()
            .put(format!("{url}/v1/projects/default/default-workflow"))
            .bearer_auth(key)
            .json(&json!({"base_revision":version,"workflow_id":workflow}))
            .send()
            .unwrap()
    };
    for denied in [RUNNER, EXTERNAL, agent.key()] {
        assert_eq!(update(&url, denied, 1, ALTERNATE).status(), 403);
    }
    assert_eq!(
        update(&url, USER, 1, &Uuid::new_v4().to_string()).status(),
        404
    );
    assert_eq!(project(&url, &["show"]), initial);
    let retired = http()
        .put(format!("{url}/v1/project/default-workflow"))
        .bearer_auth(USER)
        .json(&json!({"base_revision":1,"workflow_id":ALTERNATE}))
        .send()
        .unwrap();
    assert_eq!(retired.status(), 404);
    assert_eq!(project(&url, &["show"]), initial);
    let changed = project(
        &url,
        &["set-default-workflow", ALTERNATE, "--base-revision", "1"],
    );
    assert_eq!(changed["default_workflow_id"], ALTERNATE);
    assert_eq!(changed["default_workflow_revision"], 2);
    assert_eq!(changed["revision"], initial["revision"]);
    assert_eq!(
        update(&url, USER, 1, ALTERNATE).json::<Value>().unwrap(),
        changed
    );
    assert_eq!(update(&url, USER, 1, starter).status(), 409);
    assert_eq!(inspect(), claimed);
    assert_eq!(cli(&url, &create), original);

    let new = new_issue(&url, "use the new default");
    assert_eq!(cli(&url, &["show", &new])["workflow_state"], INTAKE);
    let explicit = cli(
        &url,
        &[
            "create",
            "--task",
            "choose the old workflow",
            "--workflow-revision",
            &starter_revision,
        ],
    );
    let explicit_issue = explicit["issue_id"].as_str().unwrap();
    assert_eq!(
        cli(&url, &["show", explicit_issue])["workflow_state"],
        shunt::workflow::WorkflowStateId::IMPLEMENT.as_str()
    );

    // The old claim can still use its previously observed action and entry.
    post(&format!("{url}/v1/agents/{}/claims/{claim}/action", agent.id()), agent.key(), json!({
        "execution_id":agent.execution,"action":"complete",
        "body":{"base_version":claimed["version"], "workflow_revision":claimed["workflow_revision"]},
    })).error_for_status().unwrap();
    assert_eq!(
        agent.finish(&url, &fixture.revision, 0)["outcome"],
        "progress"
    );
    agent.stop(&url);
    drop(agent);

    let base = cli(&url, &["show", issue])["version"].to_string();
    assert!(
        command()
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", &url)
            .args([
                "issue",
                "edit",
                issue,
                "--base-version",
                &base,
                "--task",
                "edited task"
            ])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(cli(&url, &["show", issue])["task"], "edited task");
    let check_replay = |url: &str| {
        assert_eq!(cli(url, &create), original);
        let body = json!({"request_id":request,"task":"original task"});
        for (field, value) in [
            ("task", json!("different task")),
            ("blocked_by", json!([new])),
            (
                "workflow_revision",
                json!(shunt::workflow::WORKFLOW_REVISION),
            ),
            ("workflow_revision", json!(13)),
        ] {
            let mut changed_request = body.clone();
            changed_request[field] = value;
            assert_eq!(
                post(&format!("{url}/v1/issues"), USER, changed_request).status(),
                409
            );
        }
    };
    let counts = |db: &Path| {
        Connection::open(db)
            .unwrap()
            .query_row(
                "SELECT (SELECT count(*) FROM issues), (SELECT max(number) FROM issues),
              (SELECT count(*) FROM activity WHERE kind='issue_created'),
              (SELECT count(*) FROM activity WHERE kind='project_default_workflow_changed'
                 AND actor='user' AND project_id='default' AND project_default_workflow_revision=2
                 AND definition_revision=13),
              (SELECT count(*) FROM activity created
                 JOIN activity published USING(definition_revision)
                 WHERE created.kind='project_created' AND created.actor='server'
                   AND created.project_id='default' AND created.project_default_workflow_revision=1
                   AND created.definition_revision=? AND published.kind='workflow_definition_published'
                   AND published.sequence<created.sequence)",
                [shunt::workflow::WORKFLOW_REVISION],
                |row| Ok([row.get::<_, i64>(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?]),
            )
            .unwrap()
    };
    activity::stop_activity_server(server);
    assert_eq!(counts(&fixture.db), [3, 3, 3, 1, 1]);
    let (server, url) = fixture.server("");
    assert_eq!(project(&url, &["show"]), changed);
    check_replay(&url);
    let restored = restore::restore_copy(&fixture, server);
    assert_eq!(counts(&fixture.db), [3, 3, 3, 1, 1]);
    fixture.db = restored.join("shunt.sqlite");
    let (server, url) = fixture.server("");
    assert_eq!(project(&url, &["show"]), changed);
    assert_eq!(update(&url, USER, 2, starter).status(), 409);
    check_replay(&url);
    activity::stop_activity_server(server);
    assert_eq!(counts(&fixture.db), [3, 3, 3, 1, 1]);
}

#[test]
fn project_archive_requires_verified_stop_and_unarchive_keeps_pickup_paused() {
    let fixture = Fixture::new();
    let (_server, url) = fixture.server("");
    install_agent_policy(&url);
    let first = new_issue(&url, "archive fixture");
    let initial = project(&url, &["show"]);
    assert_eq!(initial["archive_revision"], 1);
    let archive = |key, base, archived| {
        http()
            .put(format!("{url}/v1/projects/default/archive"))
            .bearer_auth(key)
            .json(&json!({"base_revision":base,"archived":archived}))
            .send()
            .unwrap()
    };
    for denied in [RUNNER, EXTERNAL] {
        assert_eq!(archive(denied, 1, true).status(), 403);
    }
    let refuse = |reason| {
        let response = archive(USER, 1, true);
        assert_eq!(response.status(), 409);
        assert!(response.text().unwrap().contains(reason));
        assert_eq!(project(&url, &["show"])["archive_revision"], 1);
    };
    refuse("pause project pickup before archiving");

    let (stream, assignment) = super::declarations::launch_fixture(&url);
    let run = assignment["run_id"].as_str().unwrap();
    let key = assignment["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    project(&url, &["pause", "--base-revision", "1"]);
    assert_eq!(agent_history(&url, run)["claims"], json!([]));
    refuse("project has a pending reservation");
    project(&url, &["resume", "--base-revision", "2"]);
    post(
        &format!("{url}/v1/runs/{run}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    project(&url, &["pause", "--base-revision", "3"]);
    refuse("project has a running agent");
    post(
        &format!("{url}/v1/runs/{run}/finish"),
        key,
        json!({"execution_id":execution,
            "report":{"process":{"status":"exited","code":0,"revision":fixture.revision}}}),
    )
    .error_for_status()
    .unwrap();
    refuse("project is awaiting verified stop");
    stop(&url, run, &Uuid::new_v4().to_string());
    refuse("project is awaiting verified stop");
    let refused = command()
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", &url)
        .args(["project", "archive", "--base-revision", "1"])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("project is awaiting verified stop"));
    stop(&url, run, &execution.to_string());
    drop(stream);

    project(
        &url,
        &[
            "create",
            "ops",
            "--name",
            "Operations",
            "--workflow-id",
            initial["default_workflow_id"].as_str().unwrap(),
            "--workflow-revision",
            &shunt::workflow::WORKFLOW_REVISION.to_string(),
        ],
    );
    let scoped = |args: &[&str]| {
        let out = command()
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", &url)
            .args(["--project", "Operations"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let sibling_issue = scoped(&["issue", "create", "--task", "live sibling claim"]);
    let repository = http().put(format!("{url}/v1/projects/ops/context/items/{}", Uuid::new_v4()))
        .bearer_auth(USER)
        .json(&json!({"base_revision":0,"item":{
            "scope":{"scope":"project","project_id":"ops"},"position":0,"name":"ops-repo",
            "payload":{"kind":"repository","source":fixture.repo,"reference":"HEAD","checkout_dir":"ops"}
        }})).send().unwrap();
    assert!(
        repository.status().is_success(),
        "{}",
        repository.text().unwrap()
    );
    let state = shunt::workflow::WorkflowStateId::IMPLEMENT.as_str();
    allow_fixed_pair(&url, "ops", state);
    let scope = format!(
        "ops/{}/{}",
        initial["default_workflow_id"].as_str().unwrap(),
        shunt::workflow::WorkflowStateId::IMPLEMENT.as_str()
    );
    let declaration = shunt::runner_declaration::Declaration::local_command()
        .with_enabled_agents(Some(vec![scope.parse().unwrap()]));
    let mut sibling_stream = BufReader::new(
        connect_work(
            &url,
            RUNNER,
            &serde_json::to_value(declaration).unwrap(),
            WAIT,
        )
        .error_for_status()
        .unwrap(),
    );
    let offer = frame(&mut sibling_stream);
    assert_eq!(offer["project_id"], "ops");
    let sibling: Value = super::declarations::register(&url, Uuid::new_v4(), &offer)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let sibling_run = sibling["run_id"].as_str().unwrap();
    let sibling_key = sibling["run_key"].as_str().unwrap();
    let sibling_execution = Uuid::new_v4();
    post(
        &format!("{url}/v1/runs/{sibling_run}/start"),
        sibling_key,
        json!({"execution_id":sibling_execution}),
    )
    .error_for_status()
    .unwrap();
    let sibling_claim =
        super::declarations::claim_fixture(&url, sibling_run, sibling_key, sibling_execution);
    let sibling_before = agent_history(&url, sibling_run);
    assert_eq!(sibling_before["phase"], "running");
    assert_eq!(sibling_before["claims"][0]["id"], sibling_claim);
    assert_eq!(
        sibling_before["claims"][0]["issue_id"],
        sibling_issue["issue_id"]
    );
    assert!(sibling_before["claims"][0]["outcome"].is_null());

    let before_archive = project(&url, &["show"]);
    let retired = http()
        .put(format!("{url}/v1/project/archive"))
        .bearer_auth(USER)
        .json(&json!({"base_revision":1,"archived":true}))
        .send()
        .unwrap();
    assert_eq!(retired.status(), 404);
    assert_eq!(project(&url, &["show"]), before_archive);

    let archived = project(&url, &["archive", "--base-revision", "1"]);
    assert_eq!(archived["archived"], true);
    assert_eq!(archived["archive_revision"], 2);
    assert_eq!(archive(USER, 1, true).json::<Value>().unwrap(), archived);
    assert_eq!(archive(USER, 1, false).status(), 409);
    let pair_path = format!("{url}/v1/projects/default/states/{state}/agent-pairs");
    let read_pairs = || {
        http()
            .get(&pair_path)
            .bearer_auth(USER)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap()
    };
    let pairs = read_pairs();
    let put_pairs = |base_revision, pairs: &Value| {
        http()
            .put(&pair_path)
            .bearer_auth(USER)
            .json(&json!({"base_revision":base_revision,"pairs":pairs}))
            .send()
            .unwrap()
    };
    assert_eq!(
        put_pairs(1, &pairs["pairs"]).json::<Value>().unwrap(),
        pairs
    );
    let stale = put_pairs(0, &pairs["pairs"]);
    assert_eq!(stale.status(), 409);
    assert_eq!(stale.text().unwrap(), "stale project/state agent setting");
    let declined = put_pairs(1, &json!([]));
    assert_eq!(declined.status(), 409);
    assert_eq!(declined.text().unwrap(), "project is archived");
    assert_eq!(read_pairs(), pairs);
    assert_eq!(cli(&url, &["show", &first])["task"], "archive fixture");
    assert_eq!(
        post(
            &format!("{url}/v1/issues"),
            USER,
            json!({"task":"must be refused","request_id":Uuid::new_v4()})
        )
        .status(),
        409
    );
    assert_eq!(set(&url, USER, 4, false).status(), 409);
    assert_eq!(agent_history(&url, sibling_run), sibling_before);
    post(
        &format!("{url}/v1/agents/{sibling_run}/cancel"),
        USER,
        Value::Null,
    )
    .error_for_status()
    .unwrap();
    stop(&url, sibling_run, &sibling_execution.to_string());
    drop(sibling_stream);
    assert_no_available_work(&url);

    scoped(&["project", "pause", "--base-revision", "1"]);
    assert_eq!(
        scoped(&["project", "archive", "--base-revision", "1"])["project_id"],
        "ops"
    );
    assert_eq!(scoped(&["project", "show"])["archived"], true);
    assert_eq!(project(&url, &["show"]), archived);
    let opened = project(&url, &["unarchive", "--base-revision", "2"]);
    assert_eq!(
        (opened["archived"].as_bool(), opened["paused"].as_bool()),
        (Some(false), Some(true))
    );
    assert_eq!(opened["revision"], 4);
    // A delayed successful archive retry reports the current project and leaves it open.
    assert_eq!(archive(USER, 1, true).json::<Value>().unwrap(), opened);
    blockers::new_default_issue(&url, "writes after unarchive");
    assert_no_available_work(&url);
    project(&url, &["resume", "--base-revision", "4"]);
    assert_eq!(
        frame(&mut availability_stream(&url, WAIT))["project_id"],
        "default"
    );
    assert_eq!(scoped(&["project", "show"])["archived"], true);
}

#[test]
fn project_agent_pairs_cli_reads_replaces_and_clears_an_exact_project_setting() {
    let fixture = Fixture::new();
    let (_server, url) = fixture.server("");
    let state = WorkflowStateId::IMPLEMENT.as_str();
    let configured = project(&url, &["show"]);
    let workflow = configured["default_workflow_id"].as_str().unwrap();
    project(
        &url,
        &[
            "create",
            "ops",
            "--name",
            "Ops / Night Shift",
            "--workflow-id",
            workflow,
            "--workflow-revision",
            &shunt::workflow::WORKFLOW_REVISION.to_string(),
        ],
    );
    let invoke = |key: &str, selector: Option<&str>, args: &[&str]| {
        let mut command = command();
        command
            .env("SHUNT_API_KEY", key)
            .env("SHUNT_SERVER", &url)
            .env("SHUNT_PROJECT", "default");
        if let Some(selector) = selector {
            command.args(["--project", selector]);
        }
        command.arg("project").args(args).output().unwrap()
    };
    let read = |selector| {
        let result = invoke(USER, selector, &["agent-pairs", state]);
        assert!(result.status.success(), "{result:?}");
        serde_json::from_slice::<Value>(&result.stdout).unwrap()
    };
    let selected = Some("Ops / Night Shift");
    let default = read(None);
    assert_eq!(
        default,
        json!({"revision":1,"pairs":[{"model":"local-command","effort":"fixed"}]})
    );
    assert_eq!(read(selected), json!({"revision":0,"pairs":null}));
    let help = invoke(USER, selected, &["set-agent-pairs", "--help"]);
    assert!(help.status.success(), "{help:?}");
    let help = String::from_utf8(help.stdout).unwrap();
    assert!(help.contains("pairs: Array<Pair> | null"));
    assert_eq!(help.matches("type Pair =").count(), 1);
    assert!(help.contains("--pair <MODEL> <EFFORT>"));
    assert!(!help.contains("JSON Input"));

    for args in [
        vec!["set-agent-pairs", state, "--base-revision", "0"],
        vec!["set-agent-pairs", state, "--clear"],
        vec![
            "set-agent-pairs",
            state,
            "--base-revision",
            "0",
            "--clear",
            "--pair",
            "local-command",
            "fixed",
        ],
    ] {
        let invalid = invoke(USER, selected, &args);
        assert_eq!(invalid.status.code(), Some(2), "{invalid:?}");
        assert!(invalid.stdout.is_empty());
    }
    assert_eq!(read(selected), json!({"revision":0,"pairs":null}));

    let replacement = invoke(
        USER,
        selected,
        &[
            "set-agent-pairs",
            state,
            "--base-revision",
            "0",
            "--pair",
            "namespace/model",
            "high",
            "--pair",
            "local-command",
            "fixed",
        ],
    );
    assert!(replacement.status.success(), "{replacement:?}");
    let pairs = json!({"revision":1,"pairs":[{"model":"local-command","effort":"fixed"},{"model":"namespace/model","effort":"high"}]});
    assert_eq!(
        serde_json::from_slice::<Value>(&replacement.stdout).unwrap(),
        pairs
    );
    assert_eq!(read(Some("ops")), pairs);
    assert_eq!(read(None), default);
    assert!(
        !invoke(USER, Some("ops / night shift"), &["agent-pairs", state])
            .status
            .success()
    );
    let denied = invoke(RUNNER, None, &["agent-pairs", state]);
    assert!(!denied.status.success() && denied.stdout.is_empty());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("HTTP 403"));

    let clear = |revision| {
        invoke(
            USER,
            selected,
            &[
                "set-agent-pairs",
                state,
                "--base-revision",
                revision,
                "--clear",
            ],
        )
    };
    let stale = clear("0");
    assert!(!stale.status.success() && stale.stdout.is_empty());
    assert!(String::from_utf8_lossy(&stale.stderr).contains("HTTP 409"));
    assert_eq!(read(selected), pairs);
    let cleared = clear("1");
    assert!(cleared.status.success(), "{cleared:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&cleared.stdout).unwrap(),
        json!({"revision":2,"pairs":[]})
    );
    assert_eq!(read(selected), json!({"revision":2,"pairs":[]}));
    assert_eq!(read(None), default);
}
