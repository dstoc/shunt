use super::activation::{named_actor, named_observation};
use super::blockers::assert_no_offer;
use super::declarations::{COMPLETE_FIRST, connect_work};
use super::deployment::{NamedInstance, success};
use super::quarantine::{post, stop};
use super::restore::stop_server;
use super::*;
use std::io::Read;

fn scoped(instance: &NamedInstance, selector: &str, args: &[&str]) -> Value {
    success(instance.cli().args(["--project", selector]).args(args))
}

fn project(instance: &NamedInstance, args: &[&str]) -> Value {
    success(
        instance
            .cli()
            .env("SHUNT_PROJECT", "work/default")
            .arg("project")
            .args(args),
    )
}

fn create(instance: &NamedInstance, title: &str) -> String {
    instance.issue(&["create", "--title", title])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn restore_named(
    root: &Path,
    server: Process,
    instance: NamedInstance,
) -> (Process, NamedInstance) {
    stop_server(server);
    let restored = root.join("restored");
    instance.restore_copy(&root.join("bundle"), &restored);
    NamedInstance::open(restored, "work", instance.owner)
}

fn wait_no_offer(instance: &NamedInstance) {
    assert_no_offer(instance.availability(RUNNER, Duration::from_millis(250)));
}

fn set(url: &str, key: &str, base: i64, paused: bool) -> reqwest::blocking::Response {
    http()
        .put(format!("{url}/v1/projects/default/pickup"))
        .bearer_auth(key)
        .json(&json!({"base_revision":base,"paused":paused}))
        .send()
        .unwrap()
}

fn events(database: &Path) -> Vec<(String, String, i64)> {
    Connection::open(database)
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

fn import_workflow(instance: &NamedInstance, mut graph: Value) -> Value {
    graph.as_object_mut().unwrap().remove("revision");
    post(
        &format!("{}/v1/workflows", instance.url),
        &instance.owner,
        graph,
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap()
}

#[test]
fn owner_controls_selected_project_pickup_without_enabling_sibling_dispatch() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let url = &instance.url;
    let origin = &instance.origin;
    let owner_key = &instance.owner;
    let integration = named_actor(&instance, root.path());
    let default = project(&instance, &["show"]);
    assert_eq!(default["agent_pickup_supported"], true);
    let name = "Ops / Night Shift";
    project(
        &instance,
        &[
            "create",
            "work/ops-7",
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
            .env("SHUNT_API_KEY", owner_key)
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
    let initial = scoped(origin, "work/ops-7", &["project", "show"]);
    assert_eq!(initial["project_id"], "ops-7");
    assert_eq!(initial["name"], name);
    assert_eq!(initial["agent_pickup_supported"], false);
    assert_eq!(initial["paused"], false);
    assert_eq!(initial["revision"], 1);
    assert_eq!(
        scoped(origin, "work/default", &["project", "show"]),
        default
    );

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
    for key in [RUNNER, &integration] {
        assert_eq!(pickup(Method::GET, "ops-7", key, None).status(), 403);
        assert_eq!(
            pickup(Method::PUT, "ops-7", key, Some(pause.clone())).status(),
            403
        );
    }
    assert_eq!(
        pickup(Method::GET, "unknown", owner_key, None).status(),
        404
    );
    assert_eq!(
        pickup(Method::PUT, "unknown", owner_key, Some(pause.clone())).status(),
        404
    );
    let missing = owner(origin, "work/unknown", &["project", "show"]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("HTTP 404"));
    let unsupported = owner(origin, "work/ops-7", &["project", "list"]);
    assert!(!unsupported.status.success());
    assert!(String::from_utf8_lossy(&unsupported.stderr).contains("--project is supported only"));

    let paused = scoped(
        origin,
        "work/ops-7",
        &["project", "pause", "--base-revision", "1"],
    );
    assert_eq!(paused["agent_pickup_supported"], false);
    assert_eq!(paused["paused"], true);
    assert_eq!(paused["revision"], 2);
    assert_eq!(
        pickup(Method::PUT, "ops-7", owner_key, Some(pause.clone()))
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        paused
    );
    assert_eq!(project(&instance, &["show"]), default);

    let created = scoped(
        origin,
        "work/ops-7",
        &["issue", "create", "--title", "sibling work"],
    );
    let sibling = instance.issue(&["show", "work/ops-7/1"]);
    assert_eq!(sibling["issue_id"], created["issue_id"]);
    assert_eq!(sibling["hold_reason"], "project_pickup_paused");
    wait_no_offer(&instance);

    let resumed = scoped(
        origin,
        "work/ops-7",
        &["project", "resume", "--base-revision", "2"],
    );
    assert_eq!(resumed["agent_pickup_supported"], false);
    assert_eq!(resumed["paused"], false);
    assert_eq!(resumed["revision"], 3);
    assert_eq!(
        scoped(
            origin,
            "work/ops-7",
            &["project", "resume", "--base-revision", "2"]
        ),
        resumed
    );
    assert_eq!(
        pickup(Method::PUT, "ops-7", owner_key, Some(pause)).status(),
        409
    );
    assert_eq!(
        pickup(Method::GET, "ops-7", owner_key, None)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        resumed
    );
    assert_eq!(project(&instance, &["show"]), default);
    wait_no_offer(&instance);
    assert_eq!(
        instance.issue(&["show", "work/ops-7/1"])["hold_reason"],
        "runner_unavailable"
    );

    let database = instance.database();
    let (_server, instance) = restore_named(root.path(), server, instance);
    let expected = [
        ("project_pickup_paused".into(), "ops-7".into(), 2),
        ("project_pickup_resumed".into(), "ops-7".into(), 3),
    ];
    assert_eq!(events(&database), expected);
    let restored_database = instance.database();
    assert_eq!(
        instance.issue(&["show", "work/ops-7/1"])["issue_id"],
        sibling["issue_id"]
    );
    assert_eq!(project(&instance, &["show"]), default);
    assert_eq!(
        deployment::success(
            instance
                .cli()
                .args(["--project", "work/ops-7", "project", "show"])
        ),
        resumed
    );
    stop_server(_server);
    assert_eq!(events(&restored_database), expected);
}

#[test]
fn project_pause_fences_fresh_operations_and_preserves_exact_replay() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let url = &instance.url;
    let origin = &instance.origin;
    let owner_key = &instance.owner;
    let integration = named_actor(&instance, root.path());
    instance.set_policy(2, r#"package shunt.routing
       destination := {"kind":"external_actor","actor":"tracer"} if input.issue.task == "external work"
       destination := {"kind":"agent","pairs":[{"model":"local-command","effort":"fixed"}]} if input.issue.task != "external work""#);
    let metadata = project(&instance, &["show"]);
    assert_eq!(metadata["project_id"], "default");
    assert_eq!(metadata["name"], metadata["project_id"]);
    let first = create(&instance, "first agent issue");
    let second = create(&instance, "second agent issue");
    let actor = create(&instance, "external work");
    let second_before = instance.issue(&["show", &second]);
    let actor_before = named_observation(&instance, &integration, &actor);
    let control = project(&instance, &["show"]);
    assert_eq!(control["project_id"], "default");
    assert_eq!(control["paused"], false);
    assert_eq!(control["revision"], 1);
    let configured_path = format!("{url}/v1/project/pickup");
    let retired = http()
        .put(&configured_path)
        .bearer_auth(owner_key)
        .json(&json!({"base_revision":1,"paused":true}))
        .send()
        .unwrap();
    assert_eq!(retired.status(), 404);
    assert_eq!(
        http()
            .get(&configured_path)
            .bearer_auth(owner_key)
            .send()
            .unwrap()
            .status(),
        404
    );
    let qualified_path = format!("{url}/v1/projects/default/pickup");
    let configured: Value = http()
        .get(&qualified_path)
        .bearer_auth(owner_key)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(configured, control);
    for denied in [RUNNER, &integration] {
        assert_eq!(set(url, denied, 1, true).status(), 403);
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
    let mut stream = instance.availability(RUNNER, WAIT);
    let offer = frame(&mut stream);
    let registration = json!({"request":Uuid::new_v4(),"available":offer});
    let register =
        |body: &Value| post(&format!("{origin}/v1/agent-launches"), RUNNER, body.clone());
    let paused = project(&instance, &["pause", "--base-revision", "1"]);
    assert_eq!(paused["revision"], 2);
    assert_eq!(
        set(url, owner_key, 1, true).json::<Value>().unwrap(),
        paused
    );
    assert_eq!(set(url, owner_key, 1, false).status(), 409);
    assert_eq!(register(&registration).status(), 409);
    assert_eq!(
        instance.issue(&["show", &second])["hold_reason"],
        "project_pickup_paused"
    );
    assert_eq!(
        named_observation(&instance, &integration, &actor),
        actor_before
    );
    assert_eq!(post(
        &format!("{url}/v1/integration/projects/default/issues/{actor}/transition/complete"),
        &integration,
        json!({"base_version":actor_before["version"],"workflow_revision":actor_before["workflow_revision"]}),
    ).status(), 200);

    let resumed = project(&instance, &["resume", "--base-revision", "2"]);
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
    assert_eq!(set(url, key, 3, true).status(), 403);
    let start = |execution| {
        post(
            &format!("{origin}/v1/runs/{run}/start"),
            key,
            json!({"execution_id":execution}),
        )
    };
    project(&instance, &["pause", "--base-revision", "3"]);
    assert_eq!(register(&registration).json::<Value>().unwrap(), assignment);
    assert_eq!(start(execution).status(), 409);
    assert_eq!(instance.history(run)["stop_pending"], false);

    project(&instance, &["resume", "--base-revision", "4"]);
    assert_eq!(start(execution).status(), 204);
    let queue = || {
        http()
            .get(format!("{origin}/v1/agents/{run}/queue"))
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
    let pickup = |body: Value| post(&format!("{origin}/v1/agents/{run}/claims"), key, body);
    let first_request = claim_body(&first);
    let second_request = claim_body(&second);
    let claim: String = pickup(first_request.clone())
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    project(&instance, &["pause", "--base-revision", "5"]);
    assert_eq!(start(execution).status(), 204);
    assert_eq!(start(Uuid::new_v4()).status(), 403);
    assert!(queue().is_empty());
    assert_eq!(pickup(first_request).json::<String>().unwrap(), claim);
    assert_eq!(pickup(second_request).status(), 409);
    let candidate_after = instance.issue(&["show", &second]);
    assert_eq!(candidate_after["version"], second_before["version"]);
    assert!(candidate_after["claim"].is_null());
    let inspect: Value = http()
        .get(format!("{origin}/v1/agents/{run}/claims/{claim}/workflow"))
        .bearer_auth(key)
        .query(&[("execution_id", execution)])
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(inspect["task"], "first agent issue");
    post(&format!("{origin}/v1/agents/{run}/claims/{claim}/action"), key, json!({
        "execution_id":execution,"action":"complete",
        "body":{"base_version":inspect["version"],"workflow_revision":inspect["workflow_revision"]}
    })).error_for_status().unwrap();
    let finish = || {
        post(
            &format!("{origin}/v1/runs/{run}/finish"),
            key,
            json!({"execution_id":execution,
        "report":{"process":{"status":"exited","code":0,"checkouts":[]}}}),
        )
    };
    let receipt: Value = finish().error_for_status().unwrap().json().unwrap();
    assert_eq!(receipt["outcome"], "progress");
    assert_eq!(finish().json::<Value>().unwrap(), receipt);
    stop(origin, run, &execution.to_string());
    let history = instance.history(run);
    assert_eq!(history["claims"].as_array().unwrap().len(), 1);
    assert_eq!(history["claims"][0]["outcome"], "transitioned");
    assert_eq!(history["stop_pending"], false);
    assert_eq!(set(url, owner_key, 1, true).status(), 409);
    drop(stream);
    wait_no_offer(&instance);
    let database = instance.database();
    stop_server(server);
    assert_eq!(
        events(&database),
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
        Connection::open(&database)
            .unwrap()
            .query_row("SELECT count(*) FROM runs", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[test]
fn project_pause_rolls_back_when_activity_cannot_be_written() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let database = instance.database();
    let before = project(&instance, &["show"]);
    stop_server(server);
    fail_activity(&database, "project_pickup_paused");

    let (server, instance) = instance.reopen();
    assert_eq!(set(&instance.url, &instance.owner, 1, true).status(), 500);
    assert_eq!(project(&instance, &["show"]), before);
    stop_server(server);
    assert!(events(&database).is_empty());
}

#[test]
fn pickup_pause_and_restore_hold_release_independently() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let issue = create(&instance, "eligible after both holds clear");
    let (stream, assignment) = instance.launch_default_agent();
    let agent = transitions::Agent::registered(&assignment);
    agent.start(&instance.origin).error_for_status().unwrap();
    agent.finish(
        &instance.origin,
        &json!({"process":{"status":"exited","code":0,"checkouts":[]}}),
    );
    let paused = project(&instance, &["pause", "--base-revision", "1"]);
    let run = agent.id;
    let execution = agent.execution.to_string();
    drop(stream);
    let (server, instance) = restore_named(root.path(), server, instance);
    let database = instance.database();
    stop_server(server);
    assert_eq!(events(&database).len(), 1);
    let (_server, instance) = instance.reopen();
    let url = &instance.url;
    let origin = &instance.origin;
    let owner_key = &instance.owner;
    assert_eq!(project(&instance, &["show"]), paused);
    let hold = http()
        .get(format!("{url}/v1/restore"))
        .bearer_auth(owner_key)
        .send()
        .unwrap()
        .json::<Value>()
        .unwrap()["restore_id"]
        .clone();
    let activate = || {
        post(
            &format!("{url}/v1/restore"),
            owner_key,
            json!({"restore_id":hold,"original_fenced":true}),
        )
    };
    assert_eq!(activate().status(), 409);
    project(&instance, &["resume", "--base-revision", "2"]);
    wait_no_offer(&instance);
    assert_eq!(activate().status(), 409);
    project(&instance, &["pause", "--base-revision", "3"]);
    stop(origin, &run, &execution);
    assert_eq!(activate().status(), 200);
    assert_eq!(project(&instance, &["show"])["paused"], true);

    let calls = root.path().join("calls");
    let mut observer = connect_work(origin, RUNNER, &instance.default_declaration(), WAIT);
    let _runner = instance.run_command(origin, COMPLETE_FIRST, &[&calls]);
    let mut frames = String::new();
    observer.read_to_string(&mut frames).unwrap();
    assert!(frames.contains("superseded") && !frames.contains("data:"));
    assert!(!calls.exists());
    assert!(instance.issue(&["show", &issue])["claim"].is_null());
    project(&instance, &["resume", "--base-revision", "4"]);
    let marker = calls.with_extension("run");
    wait_until(|| marker.exists());
    let run = fs::read_to_string(marker).unwrap();
    wait_until(|| {
        let history = instance.history(run.trim());
        history["settlement"]["outcome"] == "progress" && history["stop_pending"] == false
    });
    assert_eq!(instance.history(run.trim())["claims"][0]["issue_id"], issue);
    assert_eq!(fs::read_to_string(calls).unwrap(), "invoked\n");
}

#[test]
fn owner_changes_only_the_selected_projects_default_workflow() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let url = &instance.url;
    let owner_key = &instance.owner;
    let integration = named_actor(&instance, root.path());
    let graph = import_workflow(&instance, activity::queue_definition());
    let alternate = graph["id"].as_str().unwrap();
    let configured = project(&instance, &["show"]);
    let starter = configured["default_workflow_id"].as_str().unwrap();
    let name = "Ops / Night Shift";
    project(
        &instance,
        &[
            "create",
            "work/ops-7",
            "--name",
            name,
            "--workflow-id",
            starter,
            "--workflow-revision",
            &shunt::workflow::WORKFLOW_REVISION.to_string(),
        ],
    );
    let update = |url: &str, project: &str, key: &str, base: i64, workflow: &str| {
        http()
            .put(format!("{url}/v1/projects/{project}/default-workflow"))
            .bearer_auth(key)
            .json(&json!({"base_revision":base,"workflow_id":workflow}))
            .send()
            .unwrap()
    };
    let before = scoped(&instance, "work/ops-7", &["project", "show"]);
    assert_eq!(before["default_workflow_id"], starter);
    assert_eq!(before["default_workflow_revision"], 1);
    let request = Uuid::new_v4().to_string();
    let create_args = [
        "issue",
        "create",
        "--title",
        "existing sibling issue",
        "--request-id",
        &request,
    ];
    let original = scoped(&instance, "work/ops-7", &create_args);
    let first = instance.issue(&["show", "work/ops-7/1"]);
    assert_eq!(first["issue_id"], original["issue_id"]);
    assert_eq!(
        first["workflow_state"],
        shunt::workflow::WorkflowStateId::IMPLEMENT.as_str()
    );

    for key in [RUNNER, &integration] {
        assert_eq!(update(url, "ops-7", key, 1, alternate).status(), 403);
    }
    assert_eq!(
        update(url, "unknown", owner_key, 1, alternate).status(),
        404
    );
    assert_eq!(
        scoped(&instance, "work/ops-7", &["project", "show"]),
        before
    );

    let changed = scoped(
        &instance,
        "work/ops-7",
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
        update(url, "ops-7", owner_key, 1, alternate)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        changed
    );
    assert_eq!(update(url, "ops-7", owner_key, 1, starter).status(), 409);
    assert_eq!(project(&instance, &["show"]), configured);
    assert_eq!(scoped(&instance, "work/ops-7", &create_args), original);
    assert_eq!(instance.issue(&["show", "work/ops-7/1"]), first);

    scoped(
        &instance,
        "work/ops-7",
        &["issue", "create", "--title", "new sibling issue"],
    );
    let second = instance.issue(&["show", "work/ops-7/2"]);
    assert_eq!(second["workflow_state"], activity::QUEUE_INITIAL);
    let other = create(&instance, "new configured issue");
    let other = instance.issue(&["show", &other]);
    assert_eq!(other["workflow_state"], first["workflow_state"]);

    let (server, instance) = restore_named(root.path(), server, instance);
    let database = instance.database();
    stop_server(server);
    let db =
        Connection::open_with_flags(database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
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

    let (_server, instance) = instance.reopen();
    let url = &instance.url;
    let owner_key = &instance.owner;
    assert_eq!(
        scoped(&instance, "work/ops-7", &["project", "show"]),
        changed
    );
    assert_eq!(project(&instance, &["show"]), configured);
    assert_eq!(update(url, "ops-7", owner_key, 2, starter).status(), 409);
    assert_eq!(scoped(&instance, "work/ops-7", &create_args), original);
    assert_eq!(
        instance.issue(&["show", "work/ops-7/1"])["workflow_state"],
        first["workflow_state"]
    );
    assert_eq!(
        instance.issue(&["show", "work/ops-7/2"])["workflow_state"],
        second["workflow_state"]
    );
}

#[test]
fn default_workflow_changes_only_fresh_creates_and_preserves_original_receipts() {
    const ALTERNATE: &str = "10000000-0000-4000-8000-000000000020";
    const INTAKE: &str = "10000000-0000-4000-8000-000000000001";
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let url = &instance.url;
    let owner_key = &instance.owner;
    let integration = named_actor(&instance, root.path());
    let origin = &instance.origin;
    let graph = import_workflow(
        &instance,
        serde_json::from_str(activation::DEFINITION).unwrap(),
    );
    let initial = project(&instance, &["show"]);
    let starter = initial["default_workflow_id"].as_str().unwrap();
    let request = Uuid::new_v4().to_string();
    let create_args = [
        "create",
        "--title",
        "original task",
        "--request-id",
        &request,
    ];
    let original = instance.issue(&create_args);
    let issue = original["issue_id"].as_str().unwrap();
    let (stream, registration) = instance.launch_default_agent();
    let agent = transitions::Agent::registered(&registration);
    agent.start(origin).error_for_status().unwrap();
    let claim = declarations::claim_fixture(origin, &agent.id, &agent.key, agent.execution);
    let inspect = || {
        http()
            .get(format!(
                "{origin}/v1/agents/{}/claims/{claim}/workflow",
                agent.id
            ))
            .bearer_auth(&agent.key)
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
    for denied in [RUNNER, &integration, &agent.key] {
        assert_eq!(update(url, denied, 1, ALTERNATE).status(), 403);
    }
    assert_eq!(
        update(url, owner_key, 1, &Uuid::new_v4().to_string()).status(),
        404
    );
    assert_eq!(project(&instance, &["show"]), initial);
    let retired = http()
        .put(format!("{url}/v1/project/default-workflow"))
        .bearer_auth(owner_key)
        .json(&json!({"base_revision":1,"workflow_id":ALTERNATE}))
        .send()
        .unwrap();
    assert_eq!(retired.status(), 404);
    assert_eq!(project(&instance, &["show"]), initial);
    let changed = project(
        &instance,
        &["set-default-workflow", ALTERNATE, "--base-revision", "1"],
    );
    assert_eq!(changed["default_workflow_id"], ALTERNATE);
    assert_eq!(changed["default_workflow_revision"], 2);
    assert_eq!(changed["revision"], initial["revision"]);
    assert_eq!(
        update(url, owner_key, 1, ALTERNATE)
            .json::<Value>()
            .unwrap(),
        changed
    );
    assert_eq!(update(url, owner_key, 1, starter).status(), 409);
    assert_eq!(inspect(), claimed);
    assert_eq!(instance.issue(&create_args), original);

    let new = create(&instance, "use the new default");
    assert_eq!(instance.issue(&["show", &new])["workflow_state"], INTAKE);
    let retired_selector = post(
        &format!("{url}/v1/projects/default/issues"),
        owner_key,
        json!({"title":"choose the old workflow","request_id":Uuid::new_v4(),"workflow_revision":2}),
    );
    assert_eq!(retired_selector.status(), 422);
    let third = create(&instance, "also uses the new default");
    assert_eq!(instance.issue(&["show", &third])["workflow_state"], INTAKE);

    // The old claim can still use its previously observed action and entry.
    post(&format!("{origin}/v1/agents/{}/claims/{claim}/action", agent.id), &agent.key, json!({
        "execution_id":agent.execution,"action":"complete",
        "body":{"base_version":claimed["version"], "workflow_revision":claimed["workflow_revision"]},
    })).error_for_status().unwrap();
    assert_eq!(
        agent.finish(
            origin,
            &json!({"process":{"status":"exited","code":0,"checkouts":[]}})
        )["outcome"],
        "progress"
    );
    agent.stop(origin, agent.execution);
    drop(stream);

    let base = instance.issue(&["show", issue])["version"].to_string();
    assert!(
        command()
            .env("SHUNT_API_KEY", owner_key)
            .env("SHUNT_SERVER", origin)
            .env("SHUNT_PROJECT", "work/default")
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
    assert_eq!(instance.issue(&["show", issue])["title"], "edited task");
    let check_replay = |instance: &NamedInstance| {
        let url = &instance.url;
        assert_eq!(instance.issue(&create_args), original);
        let body = json!({"request_id":request,"title":"original task"});
        for (field, value) in [
            ("title", json!("different task")),
            ("blocked_by", json!([new])),
        ] {
            let mut changed_request = body.clone();
            changed_request[field] = value;
            assert_eq!(
                post(
                    &format!("{url}/v1/projects/default/issues"),
                    &instance.owner,
                    changed_request
                )
                .status(),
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
                 AND definition_revision=?1),
              (SELECT count(*) FROM activity created
                 JOIN activity published USING(definition_revision)
                 WHERE created.kind='project_created' AND created.actor='server'
                   AND created.project_id='default' AND created.project_default_workflow_revision=1
                   AND created.definition_revision=?2 AND published.kind='workflow_definition_published'
                   AND published.sequence<created.sequence)",
                [graph["revision"].as_u64().unwrap() as u32, shunt::workflow::WORKFLOW_REVISION],
                |row| Ok([row.get::<_, i64>(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?]),
            )
            .unwrap()
    };
    let database = instance.database();
    stop_server(server);
    assert_eq!(counts(&database), [3, 3, 3, 1, 1]);
    let (server, instance) = instance.reopen();
    assert_eq!(project(&instance, &["show"]), changed);
    check_replay(&instance);
    let (server, instance) = restore_named(root.path(), server, instance);
    assert_eq!(counts(&database), [3, 3, 3, 1, 1]);
    assert_eq!(project(&instance, &["show"]), changed);
    assert_eq!(
        update(&instance.url, &instance.owner, 2, starter).status(),
        409
    );
    check_replay(&instance);
    let restored_database = instance.database();
    stop_server(server);
    assert_eq!(counts(&restored_database), [3, 3, 3, 1, 1]);
}

#[test]
fn project_archive_requires_verified_stop_and_unarchive_keeps_pickup_paused() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let url = &instance.url;
    let owner_key = &instance.owner;
    let integration = named_actor(&instance, root.path());
    let origin = &instance.origin;
    let first = create(&instance, "archive fixture");
    let initial = project(&instance, &["show"]);
    assert_eq!(initial["archive_revision"], 1);
    let archive = |key, base, archived| {
        http()
            .put(format!("{url}/v1/projects/default/archive"))
            .bearer_auth(key)
            .json(&json!({"base_revision":base,"archived":archived}))
            .send()
            .unwrap()
    };
    for denied in [RUNNER, &integration] {
        assert_eq!(archive(denied, 1, true).status(), 403);
    }
    let refuse = |reason| {
        let response = archive(owner_key, 1, true);
        assert_eq!(response.status(), 409);
        assert!(response.text().unwrap().contains(reason));
        assert_eq!(project(&instance, &["show"])["archive_revision"], 1);
    };
    refuse("pause project pickup before archiving");

    let (stream, assignment) = instance.launch_default_agent();
    let run = assignment["run_id"].as_str().unwrap();
    let key = assignment["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    project(&instance, &["pause", "--base-revision", "1"]);
    assert_eq!(instance.history(run)["claims"], json!([]));
    refuse("project has a pending reservation");
    project(&instance, &["resume", "--base-revision", "2"]);
    post(
        &format!("{origin}/v1/runs/{run}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    project(&instance, &["pause", "--base-revision", "3"]);
    refuse("project has a running agent");
    post(
        &format!("{origin}/v1/runs/{run}/finish"),
        key,
        json!({"execution_id":execution,
            "report":{"process":{"status":"exited","code":0,"checkouts":[]}}}),
    )
    .error_for_status()
    .unwrap();
    refuse("project is awaiting verified stop");
    stop(origin, run, &Uuid::new_v4().to_string());
    refuse("project is awaiting verified stop");
    let refused = command()
        .env("SHUNT_API_KEY", owner_key)
        .env("SHUNT_SERVER", origin)
        .env("SHUNT_PROJECT", "work/default")
        .args(["project", "archive", "--base-revision", "1"])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("project is awaiting verified stop"));
    stop(origin, run, &execution.to_string());
    drop(stream);

    project(
        &instance,
        &[
            "create",
            "work/ops",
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
            .env("SHUNT_API_KEY", owner_key)
            .env("SHUNT_SERVER", origin)
            .args(["--project", "work/ops"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let sibling_issue = scoped(&["issue", "create", "--title", "live sibling claim"]);
    let repo = root.path().join("repo");
    fixture_repository(&repo);
    let repository = http()
        .put(format!(
            "{url}/v1/projects/ops/context/items/{}",
            Uuid::new_v4()
        ))
        .bearer_auth(owner_key)
        .json(&json!({"base_revision":0,"item":{
            "scope":{"scope":"project","project_id":"ops"},"position":0,"name":"ops-repo",
            "payload":{"kind":"repository","source":repo,"reference":"HEAD","checkout_dir":"ops"}
        }}))
        .send()
        .unwrap();
    assert!(
        repository.status().is_success(),
        "{}",
        repository.text().unwrap()
    );
    let state = shunt::workflow::WorkflowStateId::IMPLEMENT.as_str();
    let (sibling_stream, sibling) = quarantine::register_scope(
        &instance,
        "ops",
        initial["default_workflow_id"].as_str().unwrap(),
        state,
    );
    let sibling_run = sibling["run_id"].as_str().unwrap();
    let sibling_key = sibling["run_key"].as_str().unwrap();
    let sibling_execution = Uuid::new_v4();
    post(
        &format!("{origin}/v1/runs/{sibling_run}/start"),
        sibling_key,
        json!({"execution_id":sibling_execution}),
    )
    .error_for_status()
    .unwrap();
    let sibling_claim =
        super::declarations::claim_fixture(origin, sibling_run, sibling_key, sibling_execution);
    let sibling_before = instance.history(sibling_run);
    assert_eq!(sibling_before["phase"], "running");
    assert_eq!(sibling_before["claims"][0]["id"], sibling_claim);
    assert_eq!(
        sibling_before["claims"][0]["issue_id"],
        sibling_issue["issue_id"]
    );
    assert!(sibling_before["claims"][0]["outcome"].is_null());

    let before_archive = project(&instance, &["show"]);
    let retired = http()
        .put(format!("{url}/v1/project/archive"))
        .bearer_auth(owner_key)
        .json(&json!({"base_revision":1,"archived":true}))
        .send()
        .unwrap();
    assert_eq!(retired.status(), 404);
    assert_eq!(project(&instance, &["show"]), before_archive);

    let archived = project(&instance, &["archive", "--base-revision", "1"]);
    assert_eq!(archived["archived"], true);
    assert_eq!(archived["archive_revision"], 2);
    assert_eq!(
        archive(owner_key, 1, true).json::<Value>().unwrap(),
        archived
    );
    assert_eq!(archive(owner_key, 1, false).status(), 409);
    let pair_path = format!("{url}/v1/projects/default/states/{state}/agent-pairs");
    let read_pairs = || {
        http()
            .get(&pair_path)
            .bearer_auth(owner_key)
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
            .bearer_auth(owner_key)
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
    assert_eq!(
        instance.issue(&["show", &first])["title"],
        "archive fixture"
    );
    assert_eq!(
        post(
            &format!("{url}/v1/projects/default/issues"),
            owner_key,
            json!({"title":"must be refused","request_id":Uuid::new_v4()})
        )
        .status(),
        409
    );
    assert_eq!(set(url, owner_key, 4, false).status(), 409);
    assert_eq!(instance.history(sibling_run), sibling_before);
    post(
        &format!("{url}/v1/agents/{sibling_run}/cancel"),
        owner_key,
        Value::Null,
    )
    .error_for_status()
    .unwrap();
    stop(origin, sibling_run, &sibling_execution.to_string());
    drop(sibling_stream);
    wait_no_offer(&instance);

    scoped(&["project", "pause", "--base-revision", "1"]);
    assert_eq!(
        scoped(&["project", "archive", "--base-revision", "1"])["project_id"],
        "ops"
    );
    assert_eq!(scoped(&["project", "show"])["archived"], true);
    assert_eq!(project(&instance, &["show"]), archived);
    let opened = project(&instance, &["unarchive", "--base-revision", "2"]);
    assert_eq!(
        (opened["archived"].as_bool(), opened["paused"].as_bool()),
        (Some(false), Some(true))
    );
    assert_eq!(opened["revision"], 4);
    // A delayed successful archive retry reports the current project and leaves it open.
    assert_eq!(archive(owner_key, 1, true).json::<Value>().unwrap(), opened);
    create(&instance, "writes after unarchive");
    wait_no_offer(&instance);
    project(&instance, &["resume", "--base-revision", "4"]);
    assert_eq!(
        frame(&mut instance.availability(RUNNER, WAIT))["project_id"],
        "default"
    );
    assert_eq!(scoped(&["project", "show"])["archived"], true);
}

#[test]
fn project_agent_pairs_cli_reads_replaces_and_clears_an_exact_project_setting() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let origin = &instance.origin;
    let owner_key = &instance.owner;
    let state = WorkflowStateId::IMPLEMENT.as_str();
    let configured = project(&instance, &["show"]);
    let workflow = configured["default_workflow_id"].as_str().unwrap();
    project(
        &instance,
        &[
            "create",
            "work/ops",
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
            .env("SHUNT_SERVER", origin)
            .env("SHUNT_PROJECT", "work/default");
        if let Some(selector) = selector {
            command.args(["--project", selector]);
        }
        command.arg("project").args(args).output().unwrap()
    };
    let read = |selector| {
        let result = invoke(owner_key, selector, &["agent-pairs", state]);
        assert!(result.status.success(), "{result:?}");
        serde_json::from_slice::<Value>(&result.stdout).unwrap()
    };
    let selected = Some("work/ops");
    let default = read(None);
    assert_eq!(
        default,
        json!({"revision":1,"pairs":[{"model":"local-command","effort":"fixed"}]})
    );
    assert_eq!(read(selected), json!({"revision":0,"pairs":null}));
    let help = invoke(owner_key, selected, &["set-agent-pairs", "--help"]);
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
        let invalid = invoke(owner_key, selected, &args);
        assert_eq!(invalid.status.code(), Some(2), "{invalid:?}");
        assert!(invalid.stdout.is_empty());
    }
    assert_eq!(read(selected), json!({"revision":0,"pairs":null}));

    let replacement = invoke(
        owner_key,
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
    assert_eq!(read(Some("work/ops")), pairs);
    assert_eq!(read(None), default);
    assert!(
        !invoke(
            owner_key,
            Some("work/ops / night shift"),
            &["agent-pairs", state]
        )
        .status
        .success()
    );
    let denied = invoke(RUNNER, None, &["agent-pairs", state]);
    assert!(!denied.status.success() && denied.stdout.is_empty());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("HTTP 403"));

    let clear = |revision| {
        invoke(
            owner_key,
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
