use super::blockers::{issue_activity, new_issue};
use super::declarations::{claim_fixture, install_agent_policy, launch_fixture};
use super::quarantine::{post, stop};
use super::*;

fn lifecycle_definition(open_action: &str) -> (Value, Uuid, Uuid, Uuid) {
    let backlog = Uuid::new_v4();
    let active = Uuid::new_v4();
    let terminal = Uuid::new_v4();
    let edge = |action, source, destination, actors: Value, requirements: Value| {
        json!({"id":Uuid::new_v4(),"action":action,"source_state_id":source,
            "destination_state_id":destination,"actors":actors,"requirements":requirements})
    };
    let user = json!([{"kind":"user"}]);
    let external = json!([{"kind":"external","name":"tracer"}]);
    let gate = json!([{"name":"proof","kind":"file","content_type_prefix":null}]);
    let graph = json!({
        "id":Uuid::new_v4(),"revision":80,"name":"Lifecycle fixture","description":null,
        "initial_state_id":backlog,
        "states":[
            {"id":backlog,"name":"Intake","position":0,"category":"backlog"},
            {"id":active,"name":"Build","position":1,"category":"active"},
            {"id":terminal,"name":"Done","position":2,"category":"terminal"}],
        "transitions":[
            edge("activate",backlog,active,user.clone(),gate.clone()),
            edge(open_action,backlog,active,Value::Null,json!([])),
            edge("activate-external",backlog,active,external.clone(),json!([])),
            edge("complete",active,terminal,Value::Null,json!([])),
            edge("reopen",terminal,active,user,gate),
            edge("reopen-external",terminal,active,external,json!([]))]
    });
    (graph, backlog, active, terminal)
}

#[test]
fn configured_owner_actions_enter_active_work_and_reopen_with_exact_evidence() {
    let mut fixture = Fixture::new();
    let definition = fixture.root.path().join("lifecycle.json");
    let (graph, backlog, active, terminal) = lifecycle_definition("activate-open");
    fs::write(&definition, graph.to_string()).unwrap();

    let (server, url) = fixture.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    allow_fixed_pair(&url, "default", &active.to_string());
    install_agent_policy(&url);
    let create = |task| {
        cli(
            &url,
            &["create", "--task", task, "--workflow-revision", "80"],
        )["issue_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let issue = create("owner lifecycle");
    let waiting = create("still backlog");
    let workflow = |issue: &str, key: &str| -> Value {
        http()
            .get(format!("{url}/v1/issues/{issue}/workflow"))
            .bearer_auth(key)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    let action = |id: &str, name: &str, key: &str, body: Value| {
        post(&format!("{url}/v1/issues/{id}/workflow/{name}"), key, body)
    };
    let update = |observed: &Value, evidence: Option<&Value>| {
        json!({"workflow_revision":observed["workflow_revision"],"base_version":observed["version"],
            "evidence_versions":evidence.into_iter().collect::<Vec<_>>()})
    };
    assert_eq!(cli(&url, &["show", &issue])["status"], "backlog");
    let original = workflow(&issue, USER);
    assert_eq!(original["workflow_state"], backlog.to_string());
    assert_eq!(
        original["available_actions"],
        json!(["activate", "activate-open"])
    );
    assert!(original["route_decision"].is_null());
    assert_eq!(workflow(&issue, EXTERNAL)["available_actions"], json!([]));
    for wrong in [EXTERNAL, RUNNER, "unauthorized fixture key"] {
        assert_eq!(
            action(&issue, "activate", wrong, update(&original, None)).status(),
            403
        );
    }
    assert_eq!(
        action(&issue, "activate-external", USER, update(&original, None)).status(),
        409
    );
    assert_eq!(
        action(&issue, "activate", USER, update(&original, None)).status(),
        409
    );
    assert_eq!(workflow(&issue, USER), original);
    assert!(
        issue_activity(&url, &issue, 0)
            .iter()
            .all(|event| event["kind"] != "issue_transitioned")
    );

    let upload = |version: &Value| -> Value {
        let bytes = "fixture evidence";
        let sha = hex::encode(ring::digest::digest(
            &ring::digest::SHA256,
            bytes.as_bytes(),
        ));
        let response = http()
            .post(format!("{url}/v1/issues/{issue}/artifacts"))
            .bearer_auth(USER)
            .query(&[
                ("name", "proof".to_owned()),
                ("base_version", version.to_string()),
                ("request_id", Uuid::new_v4().to_string()),
                ("sha256", sha),
            ])
            .body(bytes)
            .send()
            .unwrap();
        let status = response.status();
        let body = response.text().unwrap();
        assert!(
            status.is_success(),
            "upload at issue version {version} returned {status}: {body}"
        );
        serde_json::from_str(&body).unwrap()
    };
    let evidence = upload(&original["version"]);
    let observed = workflow(&issue, USER);
    let mut stale_revision = update(&observed, Some(&evidence["version_id"]));
    stale_revision["workflow_revision"] = json!(79);
    assert_eq!(
        action(&issue, "activate", USER, stale_revision).status(),
        409
    );
    let payload = update(&observed, Some(&evidence["version_id"]));
    let entered: Value = action(&issue, "activate", USER, payload.clone())
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let changed_version = observed["version"].as_i64().unwrap() + 1;
    assert_eq!(entered["workflow_state"], active.to_string());
    assert_eq!(entered["state_entry_version"], changed_version);
    assert_eq!(entered["version"], changed_version);
    assert_eq!(entered["available_actions"], json!([]));
    assert_eq!(action(&issue, "activate", USER, payload).status(), 409);
    let active_view = workflow(&issue, USER);
    assert_eq!(active_view["available_actions"], json!([]));
    assert_eq!(
        action(&issue, "complete", USER, update(&active_view, None)).status(),
        409
    );
    let event = issue_activity(&url, &issue, 0)
        .into_iter()
        .find(|event| event["action"] == "activate")
        .unwrap();
    assert_eq!(event["actor"], "user");
    assert!(event["run_id"].is_null());
    assert_eq!(event["from_state"], backlog.to_string());
    assert_eq!(event["issue_version"], changed_version);
    assert_eq!(
        cli(&url, &["show", &issue])["transition_evidence"]["artifacts"][0]["version_id"],
        evidence["version_id"]
    );

    let (stream, agent) = launch_fixture(&url);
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
    let queue: Vec<Value> = http()
        .get(format!("{url}/v1/agents/{run}/queue"))
        .bearer_auth(key)
        .query(&[("execution_id", execution)])
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0]["issue"], issue);
    assert_ne!(queue[0]["issue"], waiting);
    let claim = claim_fixture(&url, run, key, execution);
    post(&format!("{url}/v1/agents/{run}/claims/{claim}/action"),key,
        json!({"execution_id":execution,"action":"complete","body":{"base_version":changed_version,"workflow_revision":80}}))
        .error_for_status().unwrap();
    let done = workflow(&issue, USER);
    assert_eq!(done["workflow_state"], terminal.to_string());
    assert_eq!(done["available_actions"], json!(["reopen"]));
    assert_eq!(
        action(&issue, "reopen-external", USER, update(&done, None)).status(),
        409
    );
    let dependent = new_issue(&url, "dependent");
    let blocker = format!("{url}/v1/issues/{dependent}/blockers/{issue}");
    http()
        .put(blocker)
        .bearer_auth(USER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(
        cli(&url, &["show", &dependent])["blockers"][0]["complete"],
        true
    );
    let reopen_proof = upload(&workflow(&issue, USER)["version"]);
    let current = workflow(&issue, USER);
    let reopened: Value = action(
        &issue,
        "reopen",
        USER,
        update(&current, Some(&reopen_proof["version_id"])),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    assert_eq!(reopened["workflow_state"], active.to_string());
    assert_eq!(
        reopened["state_entry_version"],
        current["version"].as_i64().unwrap() + 1
    );
    assert_eq!(
        cli(&url, &["show", &dependent])["blockers"][0]["complete"],
        false
    );
    post(&format!("{url}/v1/runs/{run}/finish"),key,
        json!({"execution_id":execution,"report":{"process":{"status":"exited","code":0,"revision":"fixture"},"usage":null}}))
        .error_for_status().unwrap();
    stop(&url, run, &execution.to_string());
    drop(stream);
    let restored = super::restore::restore_copy(&fixture, server);
    fixture.db = restored.join("shunt.sqlite");
    let (_server, url) = fixture.server("");
    let view = cli(&url, &["show", &issue]);
    assert_eq!(view["workflow_state"], active.to_string());
    assert_eq!(view["transition_evidence"]["actor"], "user");
    assert_eq!(
        view["transition_evidence"]["artifacts"][0]["version_id"],
        reopen_proof["version_id"]
    );
    let waiting = cli(&url, &["show", &waiting]);
    assert_eq!(waiting["status"], "backlog");
    let waiting_id = waiting["issue_id"].as_str().unwrap();
    assert_eq!(
        post(
            &format!("{url}/v1/issues/{waiting_id}/workflow/activate-open"),
            USER,
            update(&waiting, None)
        )
        .status(),
        409
    );
    assert_eq!(cli(&url, &["show", waiting_id]), waiting);
}

#[test]
fn owner_explicitly_activates_the_qualified_sibling_backlog_issue() {
    let mut fixture = Fixture::new();
    let definition = fixture.root.path().join("sibling-lifecycle.json");
    let slug = "activate-ops_2";
    let (mut graph, backlog, active, _) = lifecycle_definition(slug);
    fs::write(&definition, graph.to_string()).unwrap();
    let (server, url) = fixture.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    install_agent_policy(&url);
    let prerequisite = new_issue(&url, "default prerequisite");
    let project = |url: &str, resource: &str, body: Value| {
        http()
            .put(format!("{url}/v1/projects/ops/{resource}"))
            .bearer_auth(USER)
            .json(&body)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
    };
    post(
        &format!("{url}/v1/projects"),
        USER,
        json!({
            "id":"ops","name":"Ops / Night","workflow_id":graph["id"],"workflow_revision":80
        }),
    )
    .error_for_status()
    .unwrap();
    let sibling: Value = post(
        &format!("{url}/v1/projects/ops/issues"),
        USER,
        json!({"task":"sibling backlog","request_id":Uuid::new_v4()}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    let issue = sibling["issue_id"].as_str().unwrap();
    let reference = "Ops / Night/1";
    assert_eq!(cli(&url, &["show", "1"])["issue_id"], prerequisite);
    assert_eq!(cli(&url, &["show", reference])["issue_id"], issue);
    assert_eq!(
        super::blockers::set(&url, reqwest::Method::PUT, issue, &prerequisite, USER),
        204
    );
    let waiting = cli(&url, &["show", reference]);
    assert_eq!(waiting["status"], "backlog");
    assert_eq!(waiting["blockers"][0]["complete"], false);

    let (stream, assignment) = launch_fixture(&url);
    let agent = super::transitions::Agent::registered(&assignment);
    assert_eq!(agent.start(&url).status(), 204);
    let claim = claim_fixture(&url, &agent.id, &agent.key, agent.execution);
    let base = cli(&url, &["show", "1"])["version"].as_i64().unwrap();
    agent
        .action(
            &url,
            &claim,
            "complete",
            base,
            shunt::workflow::WORKFLOW_REVISION,
        )
        .error_for_status()
        .unwrap();
    agent.finish(
        &url,
        &json!({"process":{"status":"exited","code":0,"revision":fixture.revision}}),
    );
    agent.stop(&url, agent.execution);
    drop(stream);

    let inspect = |url: &str| cli(url, &["workflow", reference]);
    let current = inspect(&url);
    let unblocked = cli(&url, &["show", reference]);
    assert_eq!(unblocked["status"], "backlog");
    assert_eq!(unblocked["blockers"][0]["complete"], true);
    assert_eq!(current["workflow_state"], backlog.to_string());
    assert_eq!(current["available_actions"], json!(["activate", slug]));
    assert!(current.get("route_decision").is_none());
    let path = format!("/v1/projects/ops/issues/{issue}/activation");
    let request = |url: &str, path: &str, key: &str, action: &str, view: &Value| {
        post(
            &format!("{url}{path}/{action}"),
            key,
            json!({"base_version":view["version"],"workflow_revision":view["workflow_revision"]}),
        )
    };
    assert_eq!(request(&url, &path, EXTERNAL, slug, &current).status(), 403);
    assert_eq!(
        http()
            .get(format!("{url}{path}"))
            .bearer_auth(RUNNER)
            .send()
            .unwrap()
            .status(),
        403
    );
    let wrong_project = format!("/v1/projects/default/issues/{issue}/activation");
    assert_eq!(
        request(&url, &wrong_project, USER, slug, &current).status(),
        404
    );
    assert_eq!(
        http()
            .get(format!("{url}{wrong_project}"))
            .bearer_auth(USER)
            .send()
            .unwrap()
            .status(),
        404
    );
    let mut stale = current.clone();
    stale["version"] = json!(current["version"].as_i64().unwrap() - 1);
    assert_eq!(request(&url, &path, USER, slug, &stale).status(), 409);
    let gated = request(&url, &path, USER, "activate", &current);
    assert_eq!(gated.status(), 409);
    assert_eq!(
        gated.json::<Value>().unwrap()["artifact_gates"],
        current["artifact_gates"]["activate"]
    );
    assert_eq!(
        current["artifact_gates"]["activate"][0]["status"],
        "missing"
    );
    assert_eq!(inspect(&url), current);

    graph["states"][0]["name"] = json!("Edited intake");
    http()
        .put(format!(
            "{url}/v1/workflows/{}",
            graph["id"].as_str().unwrap()
        ))
        .bearer_auth(USER)
        .json(&graph)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    let edited = inspect(&url);
    assert_eq!(edited["version"], current["version"]);
    assert_ne!(edited["workflow_revision"], current["workflow_revision"]);
    let rejected = request(&url, &path, USER, slug, &current);
    assert_eq!(rejected.status(), 409);
    assert!(rejected.text().unwrap().contains("stale workflow_revision"));

    project(&url, "pickup", json!({"base_revision":1,"paused":true}));
    project(&url, "archive", json!({"base_revision":1,"archived":true}));
    let archived = inspect(&url);
    assert_eq!(archived["available_actions"], json!([]));
    let rejected = request(&url, &path, USER, slug, &archived);
    assert_eq!(rejected.status(), 409);
    assert!(rejected.text().unwrap().contains("project is archived"));
    project(&url, "archive", json!({"base_revision":2,"archived":false}));
    let before_restore = inspect(&url);
    assert_eq!(before_restore["workflow_state"], backlog.to_string());
    let restored = super::restore::restore_copy(&fixture, server);
    let manifest: Value =
        serde_json::from_slice(&fs::read(restored.join("restore-manifest.json")).unwrap()).unwrap();
    fixture.db = restored.join("shunt.sqlite");
    let (server, url) = fixture.server("");
    let held = inspect(&url);
    assert_eq!(held["available_actions"], json!([]));
    let rejected = request(&url, &path, USER, slug, &held);
    assert_eq!(rejected.status(), 409);
    assert!(
        rejected
            .text()
            .unwrap()
            .contains("dispatch held after restore")
    );
    assert_eq!(inspect(&url), held);
    post(
        &format!("{url}/v1/restore"),
        USER,
        json!({"restore_id":manifest["restore"]["restore_id"],"original_fenced":true}),
    )
    .error_for_status()
    .unwrap();
    let observed = inspect(&url);
    let observed_slug = observed["available_actions"][1].as_str().unwrap();
    assert_eq!(observed_slug, slug);
    let response = cli(
        &url,
        &[
            "activate",
            reference,
            observed_slug,
            "--base-version",
            &observed["version"].to_string(),
            "--workflow-revision",
            &observed["workflow_revision"].to_string(),
        ],
    );
    assert_eq!(response["issue_id"], issue);
    assert_eq!(response["workflow_state"], active.to_string());
    assert_eq!(
        response["state_entry_version"],
        observed["version"].as_i64().unwrap() + 1
    );
    assert_eq!(inspect(&url)["available_actions"], json!([]));
    assert_eq!(
        cli(&url, &["show", "1"])["workflow_state"],
        shunt::workflow::WorkflowStateId::DONE.as_str()
    );
    super::activity::stop_activity_server(server);
    let db = Connection::open(&fixture.db).unwrap();
    let event: (usize, String, String) = db.query_row(
        "SELECT count(*),actor,action FROM activity WHERE kind='issue_transitioned' AND issue_id=?",
        [issue], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).unwrap();
    assert_eq!(event, (1, "user".into(), slug.into()));
}
