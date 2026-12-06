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
    select_fixture_definition(&url, &definition);
    allow_fixed_pair(&url, "default", &active.to_string());
    install_agent_policy(&url);
    let create = |task| {
        cli(&url, &["create", "--title", task])["issue_id"]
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
    let transition = |credential: &str,
                      issue: &str,
                      action: &str,
                      observed: &Value,
                      evidence: Option<&Value>| {
        let mut cmd = command();
        cmd.env("SHUNT_API_KEY", credential)
            .env("SHUNT_SERVER", &url)
            .args([
                "issue",
                "transition",
                issue,
                action,
                "--base-version",
                &observed["version"].to_string(),
                "--workflow-revision",
                &observed["workflow_revision"].to_string(),
            ]);
        if let Some(evidence) = evidence {
            cmd.args(["--evidence-version", evidence.as_str().unwrap()]);
        }
        cmd.output().unwrap()
    };
    let rejected = |output: std::process::Output, diagnostic: &str| {
        assert!(
            !output.status.success() && output.stdout.is_empty(),
            "{output:?}"
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(diagnostic),
            "{output:?}"
        );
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
    assert_eq!(cli(&url, &["actions", &issue]), original);
    let integration = command()
        .env("SHUNT_API_KEY", EXTERNAL)
        .env("SHUNT_PROJECT", "ignored")
        .env("SHUNT_SERVER", &url)
        .args(["issue", "actions", &issue])
        .output()
        .unwrap();
    assert!(integration.status.success(), "{integration:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&integration.stdout).unwrap(),
        workflow(&issue, EXTERNAL)
    );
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
    rejected(
        transition(USER, "1", "activate-external", &original, None),
        "HTTP 409",
    );
    rejected(
        transition(USER, &issue, "activate", &original, None),
        "HTTP 409",
    );
    rejected(
        transition(EXTERNAL, &issue, "activate", &original, None),
        "HTTP 409",
    );
    rejected(
        transition(RUNNER, &issue, "activate", &original, None),
        "configure SHUNT_AGENT_RUN",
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
    let entered = transition(
        USER,
        "1",
        "activate",
        &observed,
        Some(&evidence["version_id"]),
    );
    assert!(entered.status.success(), "{entered:?}");
    let entered: Value = serde_json::from_slice(&entered.stdout).unwrap();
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
    let run_actions = command()
        .env("SHUNT_API_KEY", key)
        .env("SHUNT_PROJECT", "ignored")
        .env("SHUNT_AGENT_RUN", run)
        .env("SHUNT_AGENT_EXECUTION", execution.to_string())
        .env("SHUNT_SERVER", &url)
        .args(["issue", "actions", &issue])
        .output()
        .unwrap();
    assert!(run_actions.status.success(), "{run_actions:?}");
    let run_actions: Value = serde_json::from_slice(&run_actions.stdout).unwrap();
    assert_eq!(run_actions["issue_id"], issue);
    assert_eq!(run_actions["available_actions"], json!(["complete"]));
    assert!(run_actions.get("route_decision").is_none());
    post(&format!("{url}/v1/agents/{run}/claims/{claim}/action"),key,
        json!({"execution_id":execution,"action":"complete","body":{"base_version":changed_version,"workflow_revision":80}}))
        .error_for_status().unwrap();
    let done = workflow(&issue, USER);
    assert_eq!(done["workflow_state"], terminal.to_string());
    assert_eq!(done["available_actions"], json!(["reopen"]));
    assert_eq!(cli(&url, &["actions", "default/1"]), done);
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
    rejected(
        transition(
            USER,
            &issue,
            "reopen",
            &current,
            Some(&reopen_proof["version_id"]),
        ),
        "HTTP 409",
    );
    assert_eq!(workflow(&issue, USER), current);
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
        json!({"execution_id":execution,"report":{"process":{"status":"exited","code":0,"checkouts":[]},"usage":null}}))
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
        cli(&url, &["actions", waiting_id])["available_actions"],
        json!([])
    );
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
        json!({"title":"sibling backlog","request_id":Uuid::new_v4()}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    let issue = sibling["issue_id"].as_str().unwrap();
    let reference = "ops/1";
    assert_eq!(cli(&url, &["show", "default/1"])["issue_id"], prerequisite);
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
    let base = cli(&url, &["show", "default/1"])["version"]
        .as_i64()
        .unwrap();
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
        &json!({"process":{"status":"exited","code":0,"checkouts":[]}}),
    );
    agent.stop(&url, agent.execution);
    drop(stream);

    let inspect = |url: &str| cli(url, &["actions", reference]);
    let current = inspect(&url);
    let unblocked = cli(&url, &["show", reference]);
    assert_eq!(unblocked["status"], "backlog");
    assert_eq!(unblocked["blockers"][0]["complete"], true);
    assert_eq!(current["workflow_state"], backlog.to_string());
    assert_eq!(current["available_actions"], json!(["activate", slug]));
    assert_eq!(current.get("route_decision"), Some(&Value::Null));
    assert_eq!(issue_cli(&url, Some("ops"), &["actions", "1"]), current);
    let path = format!("/v1/projects/ops/issues/{issue}/activation");
    let preview = format!("/v1/projects/ops/issues/{issue}/workflow");
    let http_view: Value = http()
        .get(format!("{url}{preview}"))
        .bearer_auth(USER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(current, http_view);
    let request = |url: &str, path: &str, key: &str, action: &str, view: &Value| {
        post(
            &format!("{url}{path}/{action}"),
            key,
            json!({"base_version":view["version"],"workflow_revision":view["workflow_revision"]}),
        )
    };
    assert_eq!(request(&url, &path, EXTERNAL, slug, &current).status(), 403);
    assert_eq!(
        request(&url, "/v1/issues/1/activation", USER, slug, &current).status(),
        422
    );
    assert_eq!(
        request(
            &url,
            "/v1/projects/auto/issues/1/activation",
            USER,
            slug,
            &current
        )
        .status(),
        404
    );
    assert_eq!(inspect(&url), current);
    let get = |path: &str, key: &str| {
        http()
            .get(format!("{url}{path}"))
            .bearer_auth(key)
            .send()
            .unwrap()
    };
    for key in [RUNNER, EXTERNAL, agent.key.as_str()] {
        assert_eq!(get(&preview, key).status(), 403);
    }
    assert_eq!(get(&path, USER).status(), 404);
    assert_eq!(
        get(&format!("/v1/issues/{issue}/activation"), USER).status(),
        404
    );
    assert_eq!(
        get(&format!("/v1/issues/{issue}/workflow"), USER).status(),
        404
    );
    let wrong_project = format!("/v1/projects/default/issues/{issue}/activation");
    assert_eq!(
        request(&url, &wrong_project, USER, slug, &current).status(),
        404
    );
    assert_eq!(
        get(
            &format!("/v1/projects/default/issues/{issue}/workflow"),
            USER
        )
        .status(),
        404
    );
    assert_eq!(
        get(
            &format!("/v1/projects/missing/issues/{issue}/workflow"),
            USER
        )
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
            "transition",
            reference,
            observed_slug,
            "--base-version",
            &observed["version"].to_string(),
            "--workflow-revision",
            &observed["workflow_revision"].to_string(),
        ],
    );
    let advanced = observed["version"].as_i64().unwrap() + 1;
    assert_eq!(
        response,
        json!({
            "issue_id": issue,
            "version": advanced,
            "workflow_revision": observed["workflow_revision"],
            "workflow_state": active.to_string(),
            "state_entry_version": advanced,
            "available_actions": [],
        })
    );
    let mut after = response;
    after["route_decision"] = Value::Null;
    assert_eq!(inspect(&url), after);
    assert_eq!(
        cli(&url, &["show", "default/1"])["workflow_state"],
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

#[test]
fn sibling_agent_completes_its_proposal_after_evidenced_owner_activation() {
    use super::blockers::run_executor;
    use super::declarations::{agent_history, connect_work, register};
    use shunt::runner_declaration::Declaration;

    let fixture = Fixture::new();
    let root = fixture.root.path();
    let definition = root.join("proposal-lifecycle.json");
    let (graph, backlog, active, terminal) = lifecycle_definition("activate-open");
    fs::write(&definition, graph.to_string()).unwrap();
    let (_server, url) = fixture.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    let workflow = graph["id"].as_str().unwrap();
    post(
        &format!("{url}/v1/projects"),
        USER,
        json!({"id":"ops","name":"Ops Team","workflow_id":workflow,"workflow_revision":80}),
    )
    .error_for_status()
    .unwrap();
    http().put(format!("{url}/v1/projects/ops/context/items/{}", Uuid::new_v4()))
        .bearer_auth(USER)
        .json(&json!({"base_revision":0,"item":{
            "scope":{"scope":"project","project_id":"ops"},"position":0,"name":"repo",
            "payload":{"kind":"repository","source":fixture.repo,"reference":"HEAD","checkout_dir":"ops"}
        }})).send().unwrap().error_for_status().unwrap();
    allow_fixed_pair(&url, "ops", &active.to_string());
    install_agent_policy(&url);
    let parent: Value = post(
        &format!("{url}/v1/projects/ops/issues"),
        USER,
        json!({"title":"propose a child","request_id":Uuid::new_v4()}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    let parent = parent["issue_id"].as_str().unwrap();
    cli(
        &url,
        &[
            "transition",
            "ops/1",
            "activate-open",
            "--base-version",
            "1",
            "--workflow-revision",
            "80",
        ],
    );
    let declaration =
        serde_json::to_value(Declaration::local_command().with_enabled_agents(Some(vec![
            format!("ops/{workflow}/{active}").parse().unwrap(),
        ])))
        .unwrap();
    let mut stream = BufReader::new(
        connect_work(&url, RUNNER, &declaration, WAIT)
            .error_for_status()
            .unwrap(),
    );
    let offer = frame(&mut stream);
    assert_eq!(offer["project_id"], "ops");
    let assignment: Value = register(&url, Uuid::new_v4(), &offer)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let run = assignment["run_id"].as_str().unwrap();
    let mut executor = run_executor(
        &url,
        &assignment,
        r#"
        jq -e '.context.project_id == "ops"' >/dev/null
        test "$(cat ops/fixture)" = "committed fixture"
        agent() { "$SHUNT_AGENT_CLI" issue "$@"; }
        candidate() { agent queue | jq -ce --arg id "$1" '.[] | select(.issue == $id)'; }
        complete() {
            observed=$(agent actions "$1")
            base=$(printf '%s' "$observed" | jq -er .version)
            revision=$(printf '%s' "$observed" | jq -er .workflow_revision)
            agent transition "$1" complete --base-version "$base" --workflow-revision "$revision" >/dev/null
        }
        agent claim --candidate "$(candidate "$2")" >/dev/null
        child=$(agent create --title 'child needs evidence' | jq -er .issue_id)
        complete "$2"
        printf '%s\n' "$child" > "$1/proposed.tmp"
        mv "$1/proposed.tmp" "$1/proposed"
        for attempt in $(seq 1 300); do
            test ! -f "$1/approved" || break
            sleep .05
        done
        test -f "$1/approved"
        agent queue | jq -e --arg id "$child" 'all(.[]; .issue != $id)' >/dev/null
        touch "$1/backlog-checked"
        for attempt in $(seq 1 300); do
            if selected=$(candidate "$child"); then
                agent claim --candidate "$selected" >/dev/null
                complete "$child"
                exit 0
            fi
            sleep .05
        done
        exit 98
        "#,
        &[root, Path::new(parent)],
    );
    let execution = executor.execution_id();
    wait_until_named("sibling proposal", || root.join("proposed").exists());
    let child = fs::read_to_string(root.join("proposed")).unwrap();
    let child = child.trim();
    let reference = "ops/2";
    let detail = || {
        http()
            .get(format!("{url}/v1/projects/ops/issues/{child}"))
            .bearer_auth(USER)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .unwrap()
    };
    let proposed = cli(&url, &["show", reference]);
    assert_eq!(proposed["issue_id"], child);
    assert_eq!(proposed["status"], "quarantined");
    assert_eq!(proposed["workflow_state"], Value::Null);
    assert_eq!(proposed["state_entry_version"], Value::Null);
    assert_eq!(
        proposed["proposal"],
        json!({
            "creator_run":run,"decision":"pending","reviewer":null
        })
    );
    assert!(proposed.get("transition_evidence").is_none());
    assert_eq!(detail(), proposed.to_string());

    let owner_command = |args: &[&str]| {
        let output = command()
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", &url)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };
    owner_command(&[
        "issue",
        "approve",
        reference,
        "--base-version",
        &proposed["version"].to_string(),
    ]);
    let approved = cli(&url, &["show", reference]);
    assert_eq!(approved["workflow_state"], backlog.to_string());
    fs::write(root.join("approved"), "").unwrap();
    wait_until_named("approved child absent from pickup", || {
        root.join("backlog-checked").exists()
    });

    let evidence = root.join("evidence.txt");
    fs::write(&evidence, "owner evidence for this backlog visit").unwrap();
    let receipt: Value = serde_json::from_slice(&owner_command(&[
        "artifact",
        "attach",
        reference,
        "proof",
        "--file",
        evidence.to_str().unwrap(),
        "--base-version",
        &approved["version"].to_string(),
    ]))
    .unwrap();
    let observed = cli(&url, &["actions", reference]);
    assert_eq!(observed["version"], receipt["issue_version"]);
    assert_eq!(
        observed["state_entry_version"],
        approved["state_entry_version"]
    );
    assert_eq!(
        observed["artifact_gates"]["activate"][0]["version_id"],
        receipt["version_id"]
    );
    let activated = cli(
        &url,
        &[
            "transition",
            reference,
            "activate",
            "--base-version",
            &observed["version"].to_string(),
            "--workflow-revision",
            &observed["workflow_revision"].to_string(),
            "--evidence-version",
            receipt["version_id"].as_str().unwrap(),
        ],
    );
    assert_eq!(activated["workflow_state"], active.to_string());
    assert_ne!(
        activated["state_entry_version"],
        observed["state_entry_version"]
    );
    assert!(executor.wait_for_exit().success());
    stop(&url, run, &execution);

    let completed = cli(&url, &["show", reference]);
    assert_eq!(detail(), completed.to_string());
    assert_eq!(completed["workflow_state"], terminal.to_string());
    let terminal_actions = cli(&url, &["actions", reference]);
    assert_eq!(terminal_actions["workflow_state"], terminal.to_string());
    assert_eq!(terminal_actions["available_actions"], json!(["reopen"]));
    let pin = &completed["transition_evidence"];
    assert_eq!(pin["actor"], "user");
    assert_eq!(pin["action"], "activate");
    assert_eq!(pin["from_entry_version"], approved["state_entry_version"]);
    assert_eq!(pin["artifacts"][0]["version_id"], receipt["version_id"]);
    let history = agent_history(&url, run);
    assert_eq!(history["project_id"], "ops");
    assert_eq!(history["settlement"]["outcome"], "progress");
    let claims = history["claims"].as_array().unwrap();
    assert_eq!(claims.len(), 2);
    let child_claim = claims
        .iter()
        .find(|claim| claim["issue_id"] == child)
        .unwrap();
    assert_eq!(child_claim["state_entry"], activated["state_entry_version"]);
    assert_eq!(child_claim["outcome"], "transitioned");
}

#[test]
fn human_routed_sibling_actions_require_current_route_and_pin_evidence() {
    fn read(url: &str, key: &str) -> Value {
        http()
            .get(url)
            .bearer_auth(key)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    }

    let mut fixture = Fixture::new();
    let (mut graph, _, active, done) = lifecycle_definition("open");
    graph["initial_state_id"] = json!(active);
    graph["transitions"][3]["actors"] = json!([{"kind":"user"}]);
    graph["transitions"][3]["requirements"] = json!([
        {"name":"proof","kind":"file","content_type_prefix":null}
    ]);
    let definition = fixture.root.path().join("human-routing.json");
    fs::write(&definition, graph.to_string()).unwrap();
    let (mut server, url) = fixture.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    post(
        &format!("{url}/v1/projects"),
        USER,
        json!({
            "id":"ops","name":"Operations","workflow_id":graph["id"],"workflow_revision":80
        }),
    )
    .error_for_status()
    .unwrap();
    let key_path = fixture.root.path().join("member.key");
    let generated = command()
        .args(["member", "key", "--key-file"])
        .arg(&key_path)
        .output()
        .unwrap();
    assert!(generated.status.success(), "{generated:?}");
    let proof: Value = serde_json::from_slice(&generated.stdout).unwrap();
    let member = fs::read_to_string(key_path).unwrap();
    let member = member.trim();
    post(
        &format!("{url}/v1/members"),
        USER,
        json!({"id":"reviewer","fingerprint":proof["fingerprint"]}),
    )
    .error_for_status()
    .unwrap();
    for title in ["Await evidence", "Remaining issue"] {
        post(
            &format!("{url}/v1/projects/ops/issues"),
            USER,
            json!({"title":title,"request_id":Uuid::new_v4()}),
        )
        .error_for_status()
        .unwrap();
    }

    let path = "/v1/projects/ops/issues/1";
    let preview = |origin: &str, key: &str, number| {
        read(
            &format!("{origin}/v1/projects/ops/issues/{number}/workflow"),
            key,
        )
    };
    let take = |origin: &str, key: &str, number, view: &Value, evidence: &[Value]| {
        post(
            &format!("{origin}/v1/projects/ops/issues/{number}/transition/complete"),
            key,
            json!({
                "base_version":view["version"],"workflow_revision":view["workflow_revision"],
                "evidence_versions":evidence
            }),
        )
    };
    let policy = |destination: Value| {
        super::activity::install_policy(
            &url,
            &format!("package shunt.routing\ndestination := {destination}"),
        );
    };
    let no_route = preview(&url, member, 1);
    assert_eq!(no_route["available_actions"], json!([]));
    policy(json!({"kind":"user","user_id":"reviewer"}));
    let named = preview(&url, member, 1);
    assert_eq!(named["available_actions"], json!(["complete"]));
    assert_eq!(named["artifact_gates"]["complete"][0]["status"], "missing");
    assert!(named["route_decision"].is_null());
    assert_eq!(preview(&url, USER, 1)["available_actions"], json!([]));
    for wrong in [EXTERNAL, RUNNER] {
        assert_eq!(take(&url, wrong, 1, &named, &[]).status(), 403);
    }
    assert_eq!(take(&url, USER, 1, &named, &[]).status(), 409);
    let missing = take(&url, member, 1, &named, &[]);
    assert_eq!(missing.status(), 409);
    assert_eq!(
        missing.json::<Value>().unwrap()["artifact_gates"],
        named["artifact_gates"]["complete"]
    );

    // Policy revision alone can revoke a previously eligible actor.
    policy(json!({"kind":"user","user_id":"user"}));
    let stale_route = take(&url, member, 1, &named, &[]);
    assert_eq!(stale_route.status(), 409);
    assert_eq!(
        stale_route.text().unwrap(),
        "issue is not currently routed to this user"
    );
    assert_eq!(preview(&url, USER, 1)["version"], named["version"]);
    assert_eq!(
        preview(&url, USER, 1)["available_actions"],
        json!(["complete"])
    );
    for route in [
        json!({"kind":"agent"}),
        json!({"kind":"external_actor","actor":"tracer"}),
    ] {
        policy(route);
        assert_eq!(preview(&url, USER, 1)["available_actions"], json!([]));
        assert_eq!(take(&url, USER, 1, &named, &[]).status(), 409);
    }

    policy(json!({"kind":"any_user"}));
    assert_eq!(
        preview(&url, USER, 1)["available_actions"],
        json!(["complete"])
    );
    assert_eq!(
        preview(&url, member, 1)["available_actions"],
        json!(["complete"])
    );
    policy(json!({"kind":"any_actor"}));
    let owner_change = |resource: &str, body: Value| {
        http()
            .put(format!("{url}/v1/projects/ops/{resource}"))
            .bearer_auth(USER)
            .json(&body)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
    };
    owner_change("pickup", json!({"base_revision":1,"paused":true}));
    let upload = |bytes: &'static str, observed: &Value| -> Value {
        let sha = hex::encode(ring::digest::digest(
            &ring::digest::SHA256,
            bytes.as_bytes(),
        ));
        http()
            .post(format!("{url}{path}/artifacts"))
            .bearer_auth(USER)
            .query(&[
                ("name", "proof".to_owned()),
                ("base_version", observed["version"].to_string()),
                ("request_id", Uuid::new_v4().to_string()),
                ("sha256", sha),
            ])
            .body(bytes)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    let first = upload("old proof", &named);
    let second = upload("current proof", &preview(&url, member, 1));
    let current = preview(&url, member, 1);
    assert_eq!(current["available_actions"], json!(["complete"]));
    let superseded = take(&url, member, 1, &current, &[first["version_id"].clone()]);
    assert_eq!(superseded.status(), 409);
    assert_eq!(
        superseded.json::<Value>().unwrap()["artifact_gates"],
        current["artifact_gates"]["complete"]
    );

    let done_by_user = command()
        .env("SHUNT_SERVER", &url)
        .env("SHUNT_API_KEY", member)
        .args([
            "--project",
            "ops",
            "issue",
            "transition",
            "1",
            "complete",
            "--base-version",
            &current["version"].to_string(),
            "--workflow-revision",
            "80",
            "--evidence-version",
            second["version_id"].as_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(done_by_user.status.success(), "{done_by_user:?}");
    let done_view: Value = serde_json::from_slice(&done_by_user.stdout).unwrap();
    assert_eq!(done_view["workflow_state"], done.to_string());
    assert_eq!(done_view["available_actions"], json!([]));
    let pin = |origin: &str| {
        read(&format!("{origin}{path}"), USER)["transition_evidence"]["artifacts"][0]["version_id"]
            .clone()
    };
    assert_eq!(pin(&url), second["version_id"]);
    // The explicit reopen action does not reuse proof from the prior visit.
    let closed = preview(&url, member, 1);
    assert_eq!(closed["available_actions"], json!(["reopen"]));
    let refused = post(
        &format!("{url}{path}/transition/reopen"),
        member,
        json!({
            "base_version":closed["version"],"workflow_revision":80
        }),
    );
    assert_eq!(refused.status(), 409);
    assert_eq!(
        refused.json::<Value>().unwrap()["artifact_gates"][0]["status"],
        "stale"
    );

    let park = |verb: &str, view: &Value| {
        let output = command()
            .env("SHUNT_SERVER", &url)
            .env("SHUNT_API_KEY", USER)
            .args([
                "issue",
                verb,
                "ops/2",
                "--base-version",
                &view["version"].to_string(),
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    let ready = preview(&url, member, 2);
    assert_eq!(ready["available_actions"], json!(["complete"]));
    let dependent = ready["issue_id"].as_str().unwrap();
    let prerequisite = new_issue(&url, "Unfinished prerequisite");
    assert_eq!(
        super::blockers::set(&url, reqwest::Method::PUT, dependent, &prerequisite, USER),
        204
    );
    let blocked = preview(&url, member, 2);
    assert_eq!(blocked["available_actions"], json!([]));
    assert_eq!(take(&url, member, 2, &blocked, &[]).status(), 409);
    assert_eq!(
        super::blockers::set(
            &url,
            reqwest::Method::DELETE,
            dependent,
            &prerequisite,
            USER
        ),
        204
    );
    park("park", &preview(&url, member, 2));
    let parked = preview(&url, member, 2);
    assert_eq!(parked["available_actions"], json!([]));
    assert_eq!(take(&url, member, 2, &parked, &[]).status(), 409);
    park("resume", &parked);
    owner_change("archive", json!({"base_revision":1,"archived":true}));
    let archived = preview(&url, member, 2);
    assert_eq!(archived["available_actions"], json!([]));
    assert_eq!(
        take(&url, member, 2, &archived, &[]).text().unwrap(),
        "project is archived"
    );
    owner_change("archive", json!({"base_revision":2,"archived":false}));
    rustix::process::kill_process(
        rustix::process::Pid::from_child(&server.0),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(server.wait_for_exit().success());
    let audit = Connection::open(&fixture.db)
        .unwrap()
        .query_row(
            "SELECT actor,run_id,claim_id FROM activity
             WHERE issue_id=? AND kind='issue_transitioned' AND action='complete'",
            [closed["issue_id"].as_str().unwrap()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(audit, ("reviewer".into(), None, None));

    let bundle = fixture.root.path().join("human-backup");
    let restored = fixture.root.path().join("restored");
    for (verb, paths) in [
        ("create", [&fixture.db, &bundle]),
        ("restore", [&bundle, &restored]),
    ] {
        let output = command()
            .args(["backup", verb])
            .args(paths)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    fixture.db = restored.join("shunt.sqlite");
    let (_server, url) = fixture.server("");
    assert_eq!(pin(&url), second["version_id"]);
    let held = preview(&url, USER, 2);
    assert_eq!(held["available_actions"], json!([]));
    assert_eq!(take(&url, USER, 2, &held, &[]).status(), 409);
}
