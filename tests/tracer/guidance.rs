use super::blockers::named_new_issue;
use super::declarations::claim_fixture;
use super::deployment::NamedInstance;
use super::quarantine::stop;
use super::restore::stop_server;
use super::*;
use reqwest::blocking::{RequestBuilder, Response};

fn ok(request: RequestBuilder) -> Value {
    let response = request.send().unwrap().error_for_status().unwrap();
    serde_json::from_slice(&response.bytes().unwrap()).unwrap()
}
fn get(route: &str, key: &str) -> RequestBuilder {
    http().get(route).bearer_auth(key)
}
fn post(route: &str, key: &str, body: &Value) -> RequestBuilder {
    http().post(route).bearer_auth(key).json(body)
}
fn prompt(route: &str, key: &str, base: i64, state: Option<&str>, body: Option<&str>) -> Response {
    http()
        .put(route)
        .bearer_auth(key)
        .json(&json!({"base_revision":base,"workflow_revision":state.map(|_|2),"name":"same","state":state,"body":body}))
        .send()
        .unwrap()
}

fn start_agent(url: &str, run: &str, key: &str, execution: Uuid) -> Response {
    post(
        &format!("{url}/v1/runs/{run}/start"),
        key,
        &json!({"execution_id":execution}),
    )
    .send()
    .unwrap()
}

fn launch_inputs(url: &str, run: &str, key: &str, execution: Uuid) -> RequestBuilder {
    get(&format!("{url}/v1/runs/{run}/launch"), key).query(&[("execution_id", execution)])
}

fn finish_agent(url: &str, run: &str, key: &str, execution: Uuid) -> Value {
    ok(post(
        &format!("{url}/v1/runs/{run}/finish"),
        key,
        &json!({"execution_id":execution,"report":{"process":{"status":"exited","code":0,"checkouts":[]},"usage":null}}),
    ))
}

fn named_fixture() -> (TempDir, Process, NamedInstance) {
    let root = TempDir::new().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    (root, server, instance)
}

fn named_context_item(instance: &NamedInstance, item: Uuid) -> String {
    format!("{}/v1/projects/default/context/items/{item}", instance.url)
}

fn put_named_prompt(
    instance: &NamedInstance,
    item: Uuid,
    base_revision: i64,
    state: Option<&str>,
    position: i64,
    body: &str,
) -> Value {
    put_project_prompt(
        instance,
        "default",
        item,
        base_revision,
        state,
        position,
        body,
    )
}

fn put_project_prompt(
    instance: &NamedInstance,
    project: &str,
    item: Uuid,
    base_revision: i64,
    state: Option<&str>,
    position: i64,
    body: &str,
) -> Value {
    let scope = match state {
        Some(state) => json!({"scope":"project_state","project_id":project,"state_id":state}),
        None => json!({"scope":"project","project_id":project}),
    };
    ok(http()
        .put(format!(
            "{}/v1/projects/{project}/context/items/{item}",
            instance.url
        ))
        .bearer_auth(&instance.owner)
        .json(&json!({"base_revision":base_revision,"item":{
            "scope":scope,"position":position,"name":"fixture",
            "payload":{"kind":"prompt","body":body,"required":true}
        }})))
}

fn delete_named_prompt(instance: &NamedInstance, item: Uuid, base_revision: i64) -> Value {
    ok(http()
        .delete(named_context_item(instance, item))
        .bearer_auth(&instance.owner)
        .query(&[("base_revision", base_revision)]))
}

#[test]
fn frozen_guidance_and_live_journal_survive_transition_retries_and_offline_restore() {
    let (root, server, instance) = named_fixture();
    let url = &instance.origin;
    let actor = super::activation::named_actor(&instance, root.path());
    let state = shunt::workflow::WorkflowStateId::IMPLEMENT;
    instance.write_prompt(Uuid::new_v4(), 0, "base");
    put_named_prompt(&instance, Uuid::new_v4(), 0, None, 10, "broad");
    let scoped = Uuid::new_v4();
    put_named_prompt(&instance, scoped, 0, Some(state.as_str()), 0, "state one");
    instance.configure_fixed_runner();
    let issue = named_new_issue(&instance, "first");
    let (stream, assignment) = instance.launch_default_agent();
    assert_eq!(assignment["project"], "work/default");
    assert_eq!(assignment["profile"], "local");
    let run = assignment["run_id"].as_str().unwrap();
    let key = assignment["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    let journal = format!("{url}/v1/agents/{run}/journal");
    let request =
        |entry: &str| json!({"execution_id":execution,"request_id":Uuid::new_v4(),"entry":entry});
    let one = request("first contender");
    let two = request("second contender");
    assert_eq!(post(&journal, key, &one).send().unwrap().status(), 403);
    start_agent(url, run, key, execution)
        .error_for_status()
        .unwrap();
    let launch = ok(launch_inputs(url, run, key, execution));
    assert_eq!(
        launch["context"]["instructions"],
        "base\n\nbroad\n\nstate one"
    );
    assert_eq!(
        launch["context"]["prompts"][2]["source"]["item_id"],
        json!(scoped)
    );
    let claim = claim_fixture(url, run, key, execution);
    let before = instance.issue(&["show", &issue]);
    let activity_before = super::blockers::named_activity(&instance, &issue, 0);
    let mut wrong_scope = one.clone();
    wrong_scope["state_id"] = json!(shunt::workflow::WorkflowStateId::DONE);
    assert_eq!(
        post(&journal, key, &wrong_scope).send().unwrap().status(),
        422
    );
    let wrong = Uuid::new_v4();
    let mut wrong_execution = one.clone();
    wrong_execution["execution_id"] = json!(wrong);
    assert_journal_denied(&journal, key, wrong);
    for (credential, body, status) in [
        (key, &wrong_execution, 403),
        (RUNNER, &one, 404),
        (actor.as_str(), &one, 404),
        (instance.owner.as_str(), &one, 404),
    ] {
        assert_eq!(
            post(&journal, credential, body).send().unwrap().status(),
            status
        );
    }
    let barrier = std::sync::Barrier::new(2);
    let receipts = thread::scope(|pair| {
        let other = pair.spawn(|| {
            barrier.wait();
            ok(post(&journal, key, &one))
        });
        barrier.wait();
        let second = ok(post(&journal, key, &two));
        [other.join().unwrap(), second]
    });
    let mut versions = receipts
        .each_ref()
        .map(|receipt| receipt["version"].as_i64().unwrap());
    versions.sort();
    assert_eq!(versions, [1, 2]);
    let proxy = proxy::Proxy::start(url.clone());
    let third = request("lost acknowledgement");
    let via = format!("{}/v1/agents/{run}/journal", proxy.url);
    assert!(post(&via, key, &third).send().is_err());
    let receipt = ok(post(&via, key, &third));
    assert_eq!(receipt["version"], 3);
    assert_eq!(receipt["state_id"], json!(state));
    let mut different = third.clone();
    different["entry"] = json!("é".repeat(4097));
    assert_eq!(
        post(&journal, key, &different).send().unwrap().status(),
        409
    );
    let live = ok(get(&journal, key).query(&[("execution_id", execution)]));
    assert_eq!(live["version"], 3);
    assert!(
        live["body"]
            .as_str()
            .unwrap()
            .ends_with("lost acknowledgement")
    );
    assert_eq!(
        instance.issue(&["show", &issue])["version"],
        before["version"]
    );
    assert_eq!(
        super::blockers::named_activity(&instance, &issue, 0),
        activity_before
    );
    assert!(
        !json!(activity_before)
            .to_string()
            .contains("lost acknowledgement")
    );
    assert!(!launch.to_string().contains("lost acknowledgement"));
    let complete = format!("{url}/v1/agents/{run}/claims/{claim}/action");
    let action = json!({"execution_id":execution,"action":"complete","body":{"base_version":before["version"],"workflow_revision":before["workflow_revision"]}});
    let done = ok(post(&complete, key, &action));
    assert_eq!(ok(post(&complete, key, &action)), done);
    assert_eq!(ok(post(&journal, key, &third)), receipt);
    assert_eq!(
        ok(post(
            &journal,
            key,
            &request("state agent after claim release")
        ))["version"],
        4
    );
    let mut follower = super::activity::stream_as(
        &format!(
            "{}/v1/issues/{issue}/activity?snapshot=true&after=0",
            instance.url
        ),
        &actor,
    );
    let assert_private = |packet: &Value| {
        let encoded = packet.to_string();
        for (label, value) in [
            ("project prompt", "broad"),
            ("state prompt", "state one"),
            ("first journal entry", "first contender"),
            ("second journal entry", "second contender"),
            ("retried journal entry", "lost acknowledgement"),
            (
                "post-release journal entry",
                "state agent after claim release",
            ),
            ("run bearer", key),
        ] {
            assert!(
                !encoded.contains(value),
                "external issue feed exposed {label}"
            );
        }
    };
    let snapshot = frame(&mut follower);
    assert_eq!(snapshot["type"], "snapshot");
    assert_eq!(snapshot["issue"]["issue_id"], issue);
    assert_eq!(snapshot["issue"]["version"], done["version"]);
    assert_private(&snapshot);
    let mut saw_transition = false;
    let mut replay_complete = false;
    for _ in 0..20 {
        let packet = frame(&mut follower);
        assert_private(&packet);
        if packet["event"]["kind"] == "issue_transitioned" {
            assert_eq!(packet["type"], "replay");
            assert_eq!(packet["event"]["issue_id"], issue);
            assert_eq!(packet["event"]["issue_version"], done["version"]);
            saw_transition = true;
        }
        if packet["type"] == "checkpoint" && packet["through"] == snapshot["high_water"] {
            replay_complete = true;
            break;
        }
    }
    assert!(
        saw_transition,
        "external issue feed omitted the committed transition"
    );
    assert!(
        replay_complete,
        "external issue feed did not reach its snapshot cursor"
    );
    drop(follower);
    drop(proxy);
    drop(stream);
    stop_server(server);
    let snapshot = super::named_backup::Snapshot::new(root.path(), &instance).unwrap();
    let restored = root.path().join("restored-journal");
    let database = snapshot.verify_and_restore(&restored);
    let db = Connection::open(database).unwrap();
    let versions = db
        .prepare("SELECT version FROM journal_versions WHERE state_id=? ORDER BY version")
        .unwrap()
        .query_map([state.as_str()], |row| row.get::<_, i64>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(versions, [1, 2, 3, 4]);
    drop(db);
    let (_server, instance) = NamedInstance::open(restored, "work", instance.owner);
    let url = &instance.origin;
    let journal = format!("{url}/v1/agents/{run}/journal");
    assert_eq!(instance.history(run)["launch_context"], launch["context"]);
    assert_eq!(
        launch_inputs(url, run, key, execution)
            .send()
            .unwrap()
            .status(),
        409
    );
    assert_eq!(
        get(&journal, key)
            .query(&[("execution_id", execution)])
            .send()
            .unwrap()
            .status(),
        409
    );
    assert_eq!(post(&journal, key, &third).send().unwrap().status(), 409);
    let finish = finish_agent(url, run, key, execution);
    assert_eq!(finish["outcome"], "progress");
    assert_eq!(finish_agent(url, run, key, execution), finish);
    // Settlement does not release the deployment restore hold.
    assert_eq!(post(&journal, key, &third).send().unwrap().status(), 409);
    assert_eq!(
        get(&journal, key)
            .query(&[("execution_id", execution)])
            .send()
            .unwrap()
            .status(),
        409
    );
    stop(url, run, &execution.to_string());

    let restore = format!("{}/v1/restore", instance.url);
    let hold = ok(get(&restore, &instance.owner));
    ok(post(
        &restore,
        &instance.owner,
        &json!({"restore_id":hold["restore_id"],"original_fenced":true}),
    ));
    assert_eq!(post(&journal, key, &third).send().unwrap().status(), 403);
    assert_journal_denied(&journal, key, execution);
    named_new_issue(&instance, "fresh work after restore");
    let (_stream, next) = instance.launch_default_agent();
    let next_run = next["run_id"].as_str().unwrap();
    let next_key = next["run_key"].as_str().unwrap();
    let next_execution = Uuid::new_v4();
    assert_ne!(next_run, run);
    start_agent(url, next_run, next_key, next_execution)
        .error_for_status()
        .unwrap();
    let next_launch = ok(launch_inputs(url, next_run, next_key, next_execution));
    assert_eq!(
        next_launch["context"]["activity_sequence"],
        next_launch["activity_cutoff"]
    );
    assert!(
        next_launch["activity_cutoff"].as_i64().unwrap()
            > launch["activity_cutoff"].as_i64().unwrap()
    );
    for field in ["project_id", "state_id", "instructions", "prompts"] {
        assert_eq!(next_launch["context"][field], launch["context"][field]);
    }
    let next_journal = format!("{url}/v1/agents/{next_run}/journal");
    assert_journal_denied(&next_journal, key, next_execution);
    assert_journal_denied(&journal, key, execution);
    let live = ok(get(&next_journal, next_key).query(&[("execution_id", next_execution)]));
    assert_eq!(live["version"], 4);
    assert!(
        live["body"]
            .as_str()
            .unwrap()
            .ends_with("state agent after claim release")
    );
}

fn assert_journal_denied(route: &str, key: &str, execution: Uuid) {
    assert_eq!(
        get(route, key)
            .query(&[("execution_id", execution)])
            .send()
            .unwrap()
            .status(),
        403
    );
}

#[test]
fn expired_agent_cannot_read_its_former_live_journal() {
    let (_root, server, instance) = named_fixture();
    let url = &instance.origin;
    instance.configure_fixed_runner();
    named_new_issue(&instance, "journal expiry");
    let (stream, agent) = instance.launch_default_agent();
    let run = agent["run_id"].as_str().unwrap();
    let key = agent["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    start_agent(url, run, key, execution)
        .error_for_status()
        .unwrap();
    let journal = format!("{url}/v1/agents/{run}/journal");
    let entry = "private expired agent entry";
    ok(post(
        &journal,
        key,
        &json!({"execution_id":execution,"request_id":Uuid::new_v4(),"entry":entry}),
    ));
    assert_eq!(
        ok(get(&journal, key).query(&[("execution_id", execution)]))["body"],
        entry
    );
    drop(stream);
    stop_server(server);

    // Place the real persisted deadline in the past without sleeping through the grace period.
    let db = Connection::open(instance.database()).unwrap();
    assert_eq!(
        db.execute("UPDATE runs SET reconcile_deadline=1 WHERE id=?", [run])
            .unwrap(),
        1
    );
    drop(db);
    let (_server, instance) = instance.reopen_on_same_origin();
    let url = &instance.origin;
    let journal = format!("{url}/v1/agents/{run}/journal");
    assert_journal_denied(&journal, key, execution);
    let history = instance.history(run);
    assert_eq!(history["recovery"], "interrupted");
    assert_eq!(history["stop_pending"], true);
    stop(url, run, &execution.to_string());
}

#[test]
fn required_text_holds_then_releases_after_prompt_retirement() {
    let (_root, _server, instance) = named_fixture();
    let state = shunt::workflow::WorkflowStateId::IMPLEMENT;
    let exact = "é".repeat(4096);
    let broad = Uuid::new_v4();
    put_named_prompt(&instance, broad, 0, None, 0, &exact);
    let excess = Uuid::new_v4();
    put_named_prompt(&instance, excess, 0, Some(state.as_str()), 0, "x");
    let url = &instance.origin;
    instance.configure_fixed_runner();
    named_new_issue(&instance, "oversize");
    let (_stream, agent) = instance.launch_default_agent();
    let run = agent["run_id"].as_str().unwrap();
    let key = agent["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    let rejected = start_agent(url, run, key, execution);
    assert_eq!(rejected.status(), 409);
    assert!(rejected.text().unwrap().contains("required launch context"));
    assert!(instance.history(run)["activity_cutoff"].is_null());
    assert_eq!(
        launch_inputs(url, run, key, execution)
            .send()
            .unwrap()
            .status(),
        403
    );
    let retirement = delete_named_prompt(&instance, excess, 1);
    start_agent(url, run, key, execution)
        .error_for_status()
        .unwrap();
    let launch = ok(launch_inputs(url, run, key, execution));
    assert_eq!(launch["context"]["instructions"], exact);
    assert_eq!(launch["context"]["prompts"].as_array().unwrap().len(), 1);
    assert!(
        launch["activity_cutoff"].as_i64().unwrap()
            >= retirement["activity_sequence"].as_i64().unwrap()
    );
}

#[test]
fn live_journal_limits_writes_and_preserves_exact_version_receipts() {
    let (_root, server, instance) = named_fixture();
    let url = &instance.origin;
    instance.configure_fixed_runner();
    let issue = named_new_issue(&instance, "contribute");
    let (stream, agent) = instance.launch_default_agent();
    let run = agent["run_id"].as_str().unwrap();
    let key = agent["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    start_agent(url, run, key, execution)
        .error_for_status()
        .unwrap();
    let journal = format!("{url}/v1/agents/{run}/journal");
    let read = || get(&journal, key).query(&[("execution_id", execution)]);
    let append = |entry: &str| {
        post(
            &journal,
            key,
            &json!({"execution_id":execution,"request_id":Uuid::new_v4(),"entry":entry}),
        )
    };
    let rejected = append(&"é".repeat(4097)).send().unwrap();
    assert_eq!(rejected.status(), 422);
    assert!(!rejected.text().unwrap().contains('é'));
    let before = instance.issue(&["show", &issue]);
    let exact = "é".repeat(4096);
    for version in 1..=7 {
        assert_eq!(ok(append(&exact))["version"], version);
    }
    assert_eq!(append(&exact).send().unwrap().status(), 409);
    let live = ok(read());
    assert_eq!(live["version"], 7);
    assert_eq!(live["body"].as_str().unwrap().len(), 7 * 8192 + 12);
    let body = "é".repeat(32768);
    let rewrite = |value: &Value| http().put(&journal).bearer_auth(key).json(value);
    let compact =
        json!({"execution_id":execution,"request_id":Uuid::new_v4(),"base_version":7,"body":body});
    let mut stale = compact.clone();
    stale["base_version"] = json!(6);
    assert_eq!(rewrite(&stale).send().unwrap().status(), 409);
    assert_eq!(ok(read()), live);
    let receipt = ok(rewrite(&compact));
    assert_eq!(receipt["version"], 8);
    assert_eq!(ok(rewrite(&compact)), receipt);
    assert_eq!(ok(read())["body"], body);
    assert_eq!(instance.issue(&["show", &issue]), before);
    assert!(
        read()
            .query(&[("after", 1)])
            .send()
            .unwrap()
            .status()
            .is_client_error()
    );
    drop(stream);
    stop_server(server);
    let db = Connection::open(instance.database()).unwrap();
    let history = db
        .prepare("SELECT version,operation,base_version FROM journal_versions ORDER BY version")
        .unwrap()
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(history.len(), 8);
    for (index, row) in history[..7].iter().enumerate() {
        assert_eq!(row, &(index as i64 + 1, "append".into(), None));
    }
    assert_eq!(history[7], (8, "rewrite".into(), Some(7)));
}

#[test]
fn editing_a_state_prompt_requires_explicit_scope() {
    let (_root, _server, instance) = named_fixture();
    let url = &instance.url;
    let owner = instance.owner.as_str();
    let route = format!("{url}/v1/prompts/{}", Uuid::new_v4());
    let state = shunt::workflow::WorkflowStateId::DONE;
    prompt(
        &route,
        owner,
        0,
        Some(state.as_str()),
        Some("handover checklist"),
    )
    .error_for_status()
    .unwrap();
    let oversized = prompt(
        &route,
        owner,
        1,
        Some(state.as_str()),
        Some(&"é".repeat(4097)),
    );
    assert_eq!(oversized.status(), 422);
    assert!(!oversized.text().unwrap().contains('é'));
    let missing_scope = http()
        .put(&route)
        .bearer_auth(owner)
        .json(&json!({
            "base_revision":1,"name":"same","body":"edited handover checklist"
        }))
        .send()
        .unwrap();
    let stored = ok(get(&route, owner));
    assert_eq!(
        (
            missing_scope.status().as_u16(),
            stored["state"].clone(),
            stored["revision"].clone()
        ),
        (422, json!(state), json!(1))
    );
}

#[test]
fn prompt_input_errors_keep_submitted_text_out_of_diagnostics() {
    let (_root, _server, instance) = named_fixture();
    let url = &instance.url;
    let owner = instance.owner.as_str();
    let marker = "synthetic packing checklist";
    let response = http()
        .put(format!("{url}/v1/prompts/{}", Uuid::new_v4()))
        .bearer_auth(owner)
        .json(&json!({"base_revision":marker,"state":null,"name":"example","body":"example"}))
        .send()
        .unwrap();
    assert_eq!(response.status(), 422);
    assert!(
        !response.text().unwrap().contains(marker),
        "type error quoted submitted text"
    );
}

#[test]
fn equal_prompt_names_keep_scope_and_position_order_after_edits_and_retirement() {
    let (_root, _server, instance) = named_fixture();
    let state = shunt::workflow::WorkflowStateId::IMPLEMENT;
    let ids: [Uuid; 4] = std::array::from_fn(|_| Uuid::new_v4());
    for (index, scope, position, text) in [
        (0, Some(state.as_str()), 0, "state"),
        (1, None, 10, "project first"),
        (2, None, 20, "retired"),
        (3, None, 30, "project last"),
    ] {
        put_named_prompt(&instance, ids[index], 0, scope, position, text);
    }
    put_named_prompt(&instance, ids[1], 1, None, 10, "project edited");
    delete_named_prompt(&instance, ids[2], 1);
    let url = &instance.origin;
    instance.configure_fixed_runner();
    named_new_issue(&instance, "check order");
    let (_stream, agent) = instance.launch_default_agent();
    let run = agent["run_id"].as_str().unwrap();
    let key = agent["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    start_agent(url, run, key, execution)
        .error_for_status()
        .unwrap();
    let inputs = ok(launch_inputs(url, run, key, execution));
    assert_eq!(
        inputs["context"]["instructions"],
        "project edited

project last

state"
    );
    let prompts = inputs["context"]["prompts"].as_array().unwrap();
    let sources: Vec<_> = prompts
        .iter()
        .map(|prompt| (&prompt["source"]["item_id"], &prompt["source"]["revision"]))
        .collect();
    assert_eq!(
        sources,
        vec![
            (&json!(ids[1]), &json!(2)),
            (&json!(ids[3]), &json!(1)),
            (&json!(ids[0]), &json!(1))
        ]
    );
}

#[test]
fn imported_activation_and_handoff_freeze_distinct_attempts_and_isolate_same_named_states() {
    use super::quarantine::proposal_command;

    let (root, server, instance) = named_fixture();
    let actor = super::activation::named_actor(&instance, root.path());
    let url = &instance.origin;
    let workflow = Uuid::new_v4();
    let intake = Uuid::new_v4();
    let implement = Uuid::new_v4();
    let shipped = Uuid::new_v4();
    let starter = instance.default_scope().workflow;
    instance.install_default_workflow(json!({
        "id":workflow, "name":"Imported guidance", "description":null, "revision":13,
        "initial_state_id":intake,
        "states":[
            {"id":intake,"name":"Intake","position":0,"category":"active"},
            {"id":implement,"name":"Implement","position":1,"category":"active"},
            {"id":shipped,"name":"Shipped","position":2,"category":"terminal"}
        ],
        "transitions":[
            {"id":Uuid::new_v4(),"action":"activate","source_state_id":intake,
             "destination_state_id":implement,"actors":[{"kind":"external","name":"tracer"}],"requirements":[]},
            {"id":Uuid::new_v4(),"action":"complete","source_state_id":implement,
             "destination_state_id":shipped,"actors":[{"kind":"agent"}],"requirements":[]}
        ]
    }));
    let item = Uuid::new_v4();
    instance.write_prompt(Uuid::new_v4(), 0, "base");
    put_named_prompt(&instance, Uuid::new_v4(), 0, None, 10, "shared context");
    put_named_prompt(
        &instance,
        item,
        0,
        Some(&implement.to_string()),
        0,
        "imported A",
    );
    put_named_prompt(
        &instance,
        Uuid::new_v4(),
        0,
        Some(shunt::workflow::WorkflowStateId::IMPLEMENT.as_str()),
        0,
        "starter only",
    );
    enable_named_pair(&instance, &implement.to_string());
    register_fixture_runner_as(url, &instance.owner, RUNNER).unwrap();
    instance.set_policy(
        1,
        &format!(
            r#"package shunt.routing
destination := {{"kind":"external_actor","actor":"tracer"}} if input.state.id == "{intake}"
destination := {{"kind":"agent","pairs":[{{"model":"local-command","effort":"fixed"}}]}} if input.state.id != "{intake}""#
        ),
    );
    let created = instance.issue(&["create", "--title", "imported"]);
    let issue = created["issue_id"].as_str().unwrap();
    let ready = super::activation::named_observation(&instance, &actor, issue);
    assert_eq!(
        instance.issue(&["show", issue])["workflow_state"],
        json!(intake)
    );
    let active = ok(post(
        &format!(
            "{}/v1/integration/projects/default/issues/{issue}/transition/activate",
            instance.url
        ),
        &actor,
        &json!({"base_version":ready["version"],"workflow_revision":ready["workflow_revision"]}),
    ));
    assert_eq!(active["workflow_state"], json!(implement));

    let (stream, first) = launch_named_at(&instance, &workflow.to_string(), &implement.to_string());
    let run = first["run_id"].as_str().unwrap();
    let key = first["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    let execution_text = execution.to_string();
    start_agent(url, run, key, execution)
        .error_for_status()
        .unwrap();
    let first_launch = ok(launch_inputs(url, run, key, execution));
    assert_eq!(
        first_launch["context"]["instructions"],
        "base\n\nshared context\n\nimported A"
    );
    claim_fixture(url, run, key, execution);
    let journal = format!("{url}/v1/agents/{run}/journal");
    assert_eq!(
        ok(post(
            &journal,
            key,
            &json!({"execution_id":execution,"request_id":Uuid::new_v4(),"entry":"remember handoff"})
        ))["version"],
        1
    );
    let output = proposal_command(url, key, run, &execution_text)
        .args(["--title", "proposed prerequisite", "--blocks", issue])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let child: Value = serde_json::from_slice(&output.stdout).unwrap();
    let child = child["issue_id"].as_str().unwrap();
    let parent = instance.issue(&["show", issue]);
    let receipt = super::quarantine::handoff_cli(
        url,
        key,
        run,
        &execution_text,
        issue,
        &parent["version"].to_string(),
    );
    assert_eq!(
        receipt["blockers"],
        json!([{"issue_id":child,"canonical_issue_id":child}])
    );
    let blocked = instance.issue(&["show", issue]);
    assert_eq!(blocked["status"], "blocked");
    assert_eq!(
        blocked["state_entry_version"],
        active["state_entry_version"]
    );
    finish_agent(url, run, key, execution);
    stop(url, run, &execution_text);
    drop(stream);
    let cutoff = put_named_prompt(
        &instance,
        item,
        1,
        Some(&implement.to_string()),
        0,
        "imported B",
    )["activity_sequence"]
        .as_i64()
        .unwrap();
    stop_server(server);
    let (_server, instance) = instance.reopen_on_same_origin();
    let url = &instance.origin;
    post(
        &format!("{}/v1/projects/default/issues/{child}/review", instance.url),
        &instance.owner,
        &json!({"base_version":1,"decision":"reject"}),
    )
    .send()
    .unwrap()
    .error_for_status()
    .unwrap();
    let (stream, second) =
        launch_named_at(&instance, &workflow.to_string(), &implement.to_string());
    let next = second["run_id"].as_str().unwrap();
    let next_key = second["run_key"].as_str().unwrap();
    let next_execution = Uuid::new_v4();
    assert_ne!(run, next);
    start_agent(url, next, next_key, next_execution)
        .error_for_status()
        .unwrap();
    let second_launch = ok(launch_inputs(url, next, next_key, next_execution));
    assert!(second_launch["activity_cutoff"].as_i64().unwrap() >= cutoff);
    assert_eq!(
        second_launch["context"]["instructions"],
        "base\n\nshared context\n\nimported B"
    );
    assert_eq!(
        instance.history(run)["launch_context"],
        first_launch["context"]
    );
    assert_eq!(
        ok(get(&format!("{url}/v1/agents/{next}/journal"), next_key)
            .query(&[("execution_id", next_execution)]))["body"],
        "remember handoff"
    );
    let claim = claim_fixture(url, next, next_key, next_execution);
    let current = instance.issue(&["show", issue]);
    assert_eq!(
        current["state_entry_version"],
        active["state_entry_version"]
    );
    ok(post(
        &format!("{url}/v1/agents/{next}/claims/{claim}/action"),
        next_key,
        &json!({"execution_id":next_execution,"action":"complete","body":{"base_version":current["version"],"workflow_revision":current["workflow_revision"]}}),
    ));
    finish_agent(url, next, next_key, next_execution);
    stop(url, next, &next_execution.to_string());
    drop(stream);

    select_fixture_workflow_as(&instance.url, &instance.owner, "default", &starter);
    named_new_issue(&instance, "starter");
    let (_stream, starter) = instance.launch_default_agent();
    let starter_run = starter["run_id"].as_str().unwrap();
    let starter_key = starter["run_key"].as_str().unwrap();
    let starter_execution = Uuid::new_v4();
    start_agent(url, starter_run, starter_key, starter_execution)
        .error_for_status()
        .unwrap();
    let starter_launch = ok(launch_inputs(
        url,
        starter_run,
        starter_key,
        starter_execution,
    ));
    assert_eq!(
        starter_launch["context"]["instructions"],
        "base\n\nshared context\n\nstarter only"
    );
    assert_eq!(
        ok(get(
            &format!("{url}/v1/agents/{starter_run}/journal"),
            starter_key
        )
        .query(&[("execution_id", starter_execution)]))["version"],
        0
    );
}

#[test]
fn owner_discovers_latest_prompt_metadata_in_stable_pages() {
    let (root, _server, instance) = named_fixture();
    let url = &instance.url;
    let owner = instance.owner.as_str();
    let actor = super::activation::named_actor(&instance, root.path());
    let index = format!("{url}/v1/prompts");
    assert_eq!(
        ok(get(&index, owner)),
        json!({"next_cursor":null,"items":[]})
    );

    let state_id = shunt::workflow::WorkflowStateId::IMPLEMENT;
    let ids: Vec<_> = (0..34).map(|_| Uuid::new_v4()).collect();
    let path = |item: Uuid| format!("{index}/{item}");
    for (i, item) in ids.iter().enumerate() {
        let state = (i >= 32).then_some(state_id.as_str());
        prompt(&path(*item), owner, 0, state, Some("private prompt text"))
            .error_for_status()
            .unwrap();
    }
    prompt(&path(ids[33]), owner, 1, Some(state_id.as_str()), None)
        .error_for_status()
        .unwrap();
    instance.configure_fixed_runner();
    named_new_issue(&instance, "prompt discovery");
    let (_stream, assignment) = instance.launch_default_agent();
    let run = assignment["run_id"].as_str().unwrap();
    let key = assignment["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    start_agent(&instance.origin, run, key, execution)
        .error_for_status()
        .unwrap();

    assert_eq!(http().get(&index).send().unwrap().status(), 403);
    for actor in [RUNNER, &actor, key] {
        assert_eq!(get(&index, actor).send().unwrap().status(), 403);
    }
    let first = ok(get(&index, owner));
    let items = first["items"].as_array().unwrap();
    assert_eq!(
        items
            .iter()
            .map(|entry| entry["item"].clone())
            .collect::<Vec<_>>(),
        ids[..32].iter().map(|item| json!(item)).collect::<Vec<_>>()
    );
    assert_eq!(
        items[0],
        json!({"item":ids[0],"revision":1,"workflow_revision":null,
        "state":null,"name":"same","retired":false})
    );

    let added = Uuid::new_v4();
    prompt(&path(ids[32]), owner, 1, None, Some("new project scope"))
        .error_for_status()
        .unwrap();
    prompt(&path(added), owner, 0, None, Some("new item"))
        .error_for_status()
        .unwrap();

    let cursor = first["next_cursor"].as_str().unwrap();
    let next = format!("{index}?cursor={cursor}");
    let second = ok(get(&next, owner));
    assert_eq!(
        second,
        json!({"next_cursor":null,"items":[
            {"item":ids[32],"revision":1,"workflow_revision":2,"state":state_id,"name":"same","retired":false},
            {"item":ids[33],"revision":2,"workflow_revision":2,"state":state_id,"name":"same","retired":true}
        ]})
    );
    let fresh = ok(get(&index, owner));
    let fresh_cursor = fresh["next_cursor"].as_str().unwrap();
    assert_ne!(cursor, fresh_cursor);
    let next = format!("{index}?cursor={fresh_cursor}");
    let second = ok(get(&next, owner));
    assert_eq!(
        second,
        json!({"next_cursor":null,"items":[
            {"item":ids[32],"revision":2,"workflow_revision":null,"state":null,"name":"same","retired":false},
            {"item":ids[33],"revision":2,"workflow_revision":2,"state":state_id,"name":"same","retired":true},
            {"item":added,"revision":1,"workflow_revision":null,"state":null,"name":"same","retired":false}
        ]})
    );
    for suffix in [
        "cursor=",
        "cursor=1",
        "cursor=1.2.3",
        "cursor=-1.35",
        "cursor=1.999999999999999999999",
        "cursor=35.32",
        "cursor=35.35",
        "cursor=35.37",
        "cursor=1.100",
    ] {
        assert_eq!(
            get(&format!("{index}?{suffix}"), owner)
                .send()
                .unwrap()
                .status(),
            422
        );
    }
    assert_eq!(ok(get(&path(ids[32]), owner))["body"], "new project scope");
    assert_eq!(
        ok(get(&format!("{}?revision=1", path(ids[32])), owner))["body"],
        "private prompt text"
    );
}

fn rename_named_state(instance: &NamedInstance, workflow: &str, state: &str) -> Value {
    let endpoint = format!("{}/v1/workflows/{workflow}", instance.url);
    let mut definition = ok(get(&endpoint, &instance.owner));
    let state = definition["states"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|entry| entry["id"] == state)
        .unwrap();
    state["name"] = json!("Build");
    ok(http()
        .put(endpoint)
        .bearer_auth(&instance.owner)
        .json(&definition))
}

fn launch_named_at(
    instance: &NamedInstance,
    workflow: &str,
    state: &str,
) -> (BufReader<Response>, Value) {
    let scope = shunt::runner_declaration::EnabledAgent {
        instance_id: Some("work".to_string()),
        project_id: "default".to_string(),
        workflow: workflow.to_string(),
        state: state.to_string(),
    };
    let declaration = shunt::runner_declaration::Declaration::local_command()
        .with_enabled_agents(Some(vec![scope]));
    let mut stream = BufReader::new(
        super::declarations::connect_work(&instance.origin, RUNNER, &json!(declaration), WAIT)
            .error_for_status()
            .unwrap(),
    );
    let offer = frame(&mut stream);
    assert_eq!(offer["workflow"], workflow);
    assert_eq!(offer["state"], state);
    let registration = super::declarations::register(&instance.origin, Uuid::new_v4(), &offer)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    (stream, registration)
}

fn enable_named_pair(instance: &NamedInstance, state: &str) {
    http()
        .put(format!(
            "{}/v1/projects/default/states/{state}/agent-pairs",
            instance.url
        ))
        .bearer_auth(&instance.owner)
        .json(&json!({"base_revision":0,"pairs":[shunt::protocol::FIXED_CHOICE]}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
}

#[test]
fn canonical_agent_inspects_frozen_context_and_the_live_journal_across_rename() {
    let (root, server, instance) = named_fixture();
    let url = &instance.origin;
    instance.configure_fixed_runner();
    let workflow = instance.default_scope().workflow;
    let state = shunt::workflow::WorkflowStateId::IMPLEMENT;
    let state = state.as_str();
    let other_state = shunt::workflow::WorkflowStateId::DONE;
    let item = Uuid::new_v4();
    let sequence_a =
        put_named_prompt(&instance, item, 0, Some(state), 0, "context A")["activity_sequence"]
            .as_i64()
            .unwrap();
    let graph = ok(get(
        &format!("{}/v1/workflows/{workflow}", instance.url),
        &instance.owner,
    ));
    ok(post(
        &format!("{}/v1/projects", instance.url),
        &instance.owner,
        &json!({"id":"other","name":"Other","workflow_id":workflow,"workflow_revision":graph["revision"]}),
    ));
    put_project_prompt(
        &instance,
        "other",
        Uuid::new_v4(),
        0,
        Some(state),
        0,
        "other project",
    );
    put_named_prompt(
        &instance,
        Uuid::new_v4(),
        0,
        Some(other_state.as_str()),
        0,
        "other state",
    );

    let issue = named_new_issue(&instance, "canonical context fixture");
    let initial = instance.issue(&["show", &issue]);
    assert_eq!(initial["workflow_state"], state);
    assert_eq!(initial["workflow_state_name"], "Implement");
    let (stream, first) = instance.launch_default_agent();
    let run = first["run_id"].as_str().unwrap();
    let key = first["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    let start = |url: &str, run: &str, key: &str, execution| {
        post(
            &format!("{url}/v1/runs/{run}/start"),
            key,
            &json!({"execution_id":execution}),
        )
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    };
    let launch = |url: &str, run: &str, key: &str, execution| {
        ok(get(&format!("{url}/v1/runs/{run}/launch"), key).query(&[("execution_id", execution)]))
    };
    let journal_url = |url: &str, run: &str| format!("{url}/v1/agents/{run}/journal");
    let journal = |url: &str, run: &str, key: &str, execution| {
        ok(get(&journal_url(url, run), key).query(&[("execution_id", execution)]))
    };
    start(url, run, key, execution);
    let a = launch(url, run, key, execution);
    assert_eq!(a["context"]["state_id"], state);
    assert_eq!(a["context"]["project_id"], "default");
    assert!(a["activity_cutoff"].as_i64().unwrap() >= sequence_a);
    assert!(
        a["context"]["instructions"]
            .as_str()
            .unwrap()
            .contains("context A")
    );
    assert!(!a.to_string().contains("other project"));
    assert!(!a.to_string().contains("other state"));
    assert_eq!(journal(url, run, key, execution)["version"], 0);
    let journal_write =
        json!({"execution_id":execution,"request_id":Uuid::new_v4(),"entry":"new live journal"});
    let mut wrong_scope = journal_write.clone();
    wrong_scope["state_id"] = json!(other_state.as_str());
    assert!(
        post(&journal_url(url, run), key, &wrong_scope)
            .send()
            .unwrap()
            .status()
            .is_client_error()
    );
    assert_eq!(
        post(&journal_url(url, run), RUNNER, &journal_write)
            .send()
            .unwrap()
            .status(),
        404
    );
    assert_eq!(
        ok(post(&journal_url(url, run), key, &journal_write))["version"],
        1
    );
    assert_eq!(
        journal(url, run, key, execution)["body"],
        "new live journal"
    );

    let sequence_b =
        put_named_prompt(&instance, item, 1, Some(state), 0, "context B")["activity_sequence"]
            .as_i64()
            .unwrap();
    assert!(sequence_b > a["activity_cutoff"].as_i64().unwrap());
    let edited = rename_named_state(&instance, &workflow, state);
    drop(stream);
    stop_server(server);

    let (server, instance) = instance.reopen_on_same_origin();
    let url = &instance.origin;
    let renamed = instance.issue(&["show", &issue]);
    assert_eq!(renamed["workflow_state"], state);
    assert_eq!(renamed["workflow_state_name"], "Build");
    let stream = instance.availability(RUNNER, WAIT);
    post(
        &format!("{url}/v1/runs/{run}/ownership"),
        RUNNER,
        &json!({"execution_id":execution,"observation":"live"}),
    )
    .send()
    .unwrap()
    .error_for_status()
    .unwrap();
    start(url, run, key, execution);
    assert_eq!(launch(url, run, key, execution), a);
    assert_eq!(
        journal(url, run, key, execution)["body"],
        "new live journal"
    );
    assert_eq!(instance.history(run)["launch_context"], a["context"]);
    post(&format!("{url}/v1/runs/{run}/finish"), key,
        &json!({"execution_id":execution,"report":{"process":{"status":"exited","code":0,"checkouts":[]},"usage":null}}))
        .send().unwrap().error_for_status().unwrap();
    stop(url, run, &execution.to_string());
    drop(stream);

    let (stream, second) = instance.launch_default_agent();
    let next = second["run_id"].as_str().unwrap();
    let next_key = second["run_key"].as_str().unwrap();
    let next_execution = Uuid::new_v4();
    start(url, next, next_key, next_execution);
    let b = launch(url, next, next_key, next_execution);
    assert_eq!(b["launch"]["workflow_revision"], edited["revision"]);
    assert_eq!(b["context"]["state_id"], state);
    assert!(
        b["context"]["instructions"]
            .as_str()
            .unwrap()
            .contains("context B")
    );
    assert!(
        !b["context"]["instructions"]
            .as_str()
            .unwrap()
            .contains("context A")
    );
    assert_eq!(
        journal(url, next, next_key, next_execution)["body"],
        "new live journal"
    );

    drop(stream);
    stop_server(server);
    let restored = root.path().join("restored-context");
    instance.restore_copy(&root.path().join("context-bundle"), &restored);
    let (_server, instance) = NamedInstance::open(restored, "work", instance.owner);
    let url = &instance.origin;
    assert_eq!(instance.history(run)["launch_context"], a["context"]);
    assert_eq!(instance.history(next)["launch_context"], b["context"]);
    let held = post(
        &journal_url(url, next),
        next_key,
        &json!({"execution_id":next_execution,"request_id":Uuid::new_v4(),"entry":"must be held"}),
    )
    .send()
    .unwrap();
    assert_eq!(held.status(), 409);
    assert_eq!(
        get(&format!("{url}/v1/runs/{next}/launch"), next_key)
            .query(&[("execution_id", next_execution)])
            .send()
            .unwrap()
            .status(),
        409
    );
}

#[test]
fn canonical_required_context_holds_admission_before_the_command_can_start() {
    let (_root, _server, instance) = named_fixture();
    let url = &instance.origin;
    let workflow = Uuid::new_v4();
    let state = Uuid::new_v4();
    instance.install_default_workflow(json!({
        "id":workflow,"name":"Fixture graph","description":null,
        "initial_state_id":state,
        "states":[{"id":state,"name":"Build fixture","position":0,"category":"active"}],
        "transitions":[]
    }));
    enable_named_pair(&instance, &state.to_string());
    for position in 0..2 {
        put_named_prompt(
            &instance,
            Uuid::new_v4(),
            0,
            Some(&state.to_string()),
            position,
            &"x".repeat(5000),
        );
    }
    instance.configure_fixed_runner();
    named_new_issue(&instance, "required context bounds");
    let (_stream, agent) = launch_named_at(&instance, &workflow.to_string(), &state.to_string());
    let run = agent["run_id"].as_str().unwrap();
    let key = agent["run_key"].as_str().unwrap();
    let execution_id = Uuid::new_v4();
    let rejected = post(
        &format!("{url}/v1/runs/{run}/start"),
        key,
        &json!({"execution_id":execution_id}),
    )
    .send()
    .unwrap();
    assert_eq!(rejected.status(), 409);
    assert!(rejected.text().unwrap().contains("required launch context"));
    let history = instance.history(run);
    assert!(history["activity_cutoff"].is_null());
    assert!(history["admitted_at"].is_null());
    assert!(history["launch_context"].is_null());
    assert_eq!(
        get(&format!("{url}/v1/runs/{run}/launch"), key)
            .query(&[("execution_id", execution_id)])
            .send()
            .unwrap()
            .status(),
        403
    );
}

#[test]
fn first_admission_rejects_a_registration_from_an_old_workflow_revision() {
    let (_root, server, instance) = named_fixture();
    let state = shunt::workflow::WorkflowStateId::IMPLEMENT;
    let item = Uuid::new_v4();
    put_named_prompt(&instance, item, 0, Some(state.as_str()), 0, "context A");
    instance.configure_fixed_runner();
    let workflow = instance.default_scope().workflow;
    let issue = named_new_issue(&instance, "reroute the pending agent's issue");
    let (stream, assignment) = instance.launch_default_agent();
    let run = assignment["run_id"].as_str().unwrap();
    let key = assignment["run_key"].as_str().unwrap();
    let original = instance.history(run);
    assert_eq!(
        original["workflow_revision"],
        shunt::workflow::WORKFLOW_REVISION
    );
    assert_eq!(original["phase"], "assigned");
    let context_b = put_named_prompt(&instance, item, 1, Some(state.as_str()), 0, "context B")
        ["activity_sequence"].as_i64().unwrap();
    let edited = rename_named_state(&instance, &workflow, state.as_str());
    drop(stream);
    stop_server(server);

    let (server, instance) = instance.reopen_on_same_origin();
    let url = &instance.origin;
    let stream = instance.availability(RUNNER, WAIT);
    wait_until_named("issue routed at the new workflow revision", || {
        let view = instance.issue(&["show", &issue]);
        view["workflow_revision"] == edited["revision"] && view["route"]["kind"] == "agent"
    });
    let start = |run: &str, key: &str, execution| {
        post(
            &format!("{url}/v1/runs/{run}/start"),
            key,
            &json!({"execution_id":execution}),
        )
        .send()
        .unwrap()
    };
    let stale_execution = Uuid::new_v4();
    let rejected = start(run, key, stale_execution);
    assert_eq!(rejected.status(), 409);
    assert!(
        rejected
            .text()
            .unwrap()
            .contains("registered workflow definition changed")
    );
    let rejected_history = instance.history(run);
    assert_eq!(rejected_history, original);
    post(
        &format!("{}/v1/agents/{run}/cancel", instance.url),
        &instance.owner,
        &Value::Null,
    )
    .send()
    .unwrap()
    .error_for_status()
    .unwrap();
    drop(stream);

    let (stream, fresh) = instance.launch_default_agent();
    let next = fresh["run_id"].as_str().unwrap();
    let next_key = fresh["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    assert_ne!(next, run);
    start(next, next_key, execution).error_for_status().unwrap();
    let inputs = ok(get(&format!("{url}/v1/runs/{next}/launch"), next_key)
        .query(&[("execution_id", execution)]));
    assert_eq!(inputs["launch"]["workflow_revision"], edited["revision"]);
    assert_eq!(inputs["context"]["state_id"], state.as_str());
    assert!(inputs["activity_cutoff"].as_i64().unwrap() >= context_b);
    assert_eq!(inputs["context"]["instructions"], "context B");
    drop(stream);
    stop_server(server);
    let db = Connection::open(instance.database()).unwrap();
    let starts: i64 = db
        .query_row(
            "SELECT count(*) FROM activity WHERE run_id=? AND kind='agent_started'",
            [run],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(starts, 0);
}
