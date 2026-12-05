use super::blockers::{issue_activity, new_issue};
use super::declarations::{
    agent_history, claim_fixture, install_agent_policy, install_routing_policy, launch_fixture,
};
use super::quarantine::stop;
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

fn finish_agent(url: &str, run: &str, key: &str, execution: Uuid, revision: &str) -> Value {
    ok(post(
        &format!("{url}/v1/runs/{run}/finish"),
        key,
        &json!({"execution_id":execution,"report":{"process":{"status":"exited","code":0,"revision":revision},"usage":null}}),
    ))
}

#[test]
fn frozen_guidance_and_live_journal_survive_transition_retries_and_offline_restore() {
    let mut f = Fixture::new();
    let (server, _) = f.server("base");
    drop(server);
    let state = shunt::workflow::WorkflowStateId::IMPLEMENT;
    write_scoped_prompt(
        &f.db,
        &Uuid::new_v4().to_string(),
        1,
        Some("default"),
        None,
        0,
        Some("broad"),
    );
    let scoped = Uuid::new_v4().to_string();
    write_canonical_prompt(&f.db, &scoped, 1, "default", state.as_str(), "state one");
    let (server, url) = f.server("base");
    install_agent_policy(&url);
    let issue = new_issue(&url, "first");
    let (stream, assignment) = launch_fixture(&url);
    assert_eq!(assignment.as_object().unwrap().len(), 4);
    let run = assignment["run_id"].as_str().unwrap();
    let key = assignment["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    let journal = format!("{url}/v1/agents/{run}/journal");
    let request =
        |entry: &str| json!({"execution_id":execution,"request_id":Uuid::new_v4(),"entry":entry});
    let one = request("first contender");
    let two = request("second contender");
    assert_eq!(post(&journal, key, &one).send().unwrap().status(), 403);
    start_agent(&url, run, key, execution)
        .error_for_status()
        .unwrap();
    let launch = ok(launch_inputs(&url, run, key, execution));
    assert_eq!(
        launch["context"]["instructions"],
        "base\n\nbroad\n\nstate one"
    );
    assert_eq!(launch["context"]["prompts"][1]["source"]["item_id"], scoped);
    let claim = claim_fixture(&url, run, key, execution);
    let before = cli(&url, &["show", &issue]);
    let activity_before = issue_activity(&url, &issue, 0);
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
    for (credential, body) in [
        (key, &wrong_execution),
        (RUNNER, &one),
        (EXTERNAL, &one),
        (USER, &one),
    ] {
        assert_eq!(
            post(&journal, credential, body).send().unwrap().status(),
            403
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
    assert_eq!(cli(&url, &["show", &issue])["version"], before["version"]);
    assert_eq!(issue_activity(&url, &issue, 0), activity_before);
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
    let mut follower = super::activity::stream(&format!(
        "{url}/v1/issues/{issue}/activity?snapshot=true&after=0"
    ));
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
    let restored = super::restore::restore_copy(&f, server);
    f.db = restored.join("shunt.sqlite");
    let db = Connection::open(&f.db).unwrap();
    let versions = db
        .prepare("SELECT version FROM journal_versions WHERE state_id=? ORDER BY version")
        .unwrap()
        .query_map([state.as_str()], |row| row.get::<_, i64>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(versions, [1, 2, 3, 4]);
    drop(db);
    let (_server, url) = f.server("base");
    let journal = format!("{url}/v1/agents/{run}/journal");
    assert_eq!(
        agent_history(&url, run)["launch_context"],
        launch["context"]
    );
    assert_eq!(
        launch_inputs(&url, run, key, execution)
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
    let finish = finish_agent(&url, run, key, execution, &f.revision);
    assert_eq!(finish["outcome"], "progress");
    assert_eq!(finish_agent(&url, run, key, execution, &f.revision), finish);
    assert_eq!(post(&journal, key, &third).send().unwrap().status(), 403);
    assert_journal_denied(&journal, key, execution);
    stop(&url, run, &execution.to_string());

    let restore = format!("{url}/v1/restore");
    let hold = ok(get(&restore, USER));
    ok(post(
        &restore,
        USER,
        &json!({"restore_id":hold["restore_id"],"original_fenced":true}),
    ));
    new_issue(&url, "fresh work after restore");
    let (_stream, next) = launch_fixture(&url);
    let next_run = next["run_id"].as_str().unwrap();
    let next_key = next["run_key"].as_str().unwrap();
    let next_execution = Uuid::new_v4();
    assert_ne!(next_run, run);
    start_agent(&url, next_run, next_key, next_execution)
        .error_for_status()
        .unwrap();
    let next_launch = ok(launch_inputs(&url, next_run, next_key, next_execution));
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
    let f = Fixture::new();
    let (server, url) = f.server("");
    install_agent_policy(&url);
    new_issue(&url, "journal expiry");
    let (stream, agent) = launch_fixture(&url);
    let run = agent["run_id"].as_str().unwrap();
    let key = agent["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    start_agent(&url, run, key, execution)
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
    drop(server);

    // Place the real persisted deadline in the past without sleeping through the grace period.
    let db = Connection::open(&f.db).unwrap();
    assert_eq!(
        db.execute("UPDATE runs SET reconcile_deadline=1 WHERE id=?", [run])
            .unwrap(),
        1
    );
    drop(db);
    let (_server, url) = f.server("");
    let journal = format!("{url}/v1/agents/{run}/journal");
    assert_journal_denied(&journal, key, execution);
    let history = agent_history(&url, run);
    assert_eq!(history["recovery"], "interrupted");
    assert_eq!(history["stop_pending"], true);
    stop(&url, run, &execution.to_string());
}

#[test]
fn required_text_holds_then_releases_after_prompt_retirement() {
    let f = Fixture::new();
    let (server, _) = f.server("");
    drop(server);
    let state = shunt::workflow::WorkflowStateId::IMPLEMENT;
    let exact = "é".repeat(4096);
    write_scoped_prompt(
        &f.db,
        &Uuid::new_v4().to_string(),
        1,
        Some("default"),
        None,
        0,
        Some(&exact),
    );
    let excess = Uuid::new_v4().to_string();
    write_canonical_prompt(&f.db, &excess, 1, "default", state.as_str(), "x");
    let (server, url) = f.server("");
    install_agent_policy(&url);
    new_issue(&url, "oversize");
    let (stream, agent) = launch_fixture(&url);
    let run = agent["run_id"].as_str().unwrap();
    let key = agent["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    let rejected = start_agent(&url, run, key, execution);
    assert_eq!(rejected.status(), 409);
    assert!(rejected.text().unwrap().contains("required launch context"));
    assert!(agent_history(&url, run)["activity_cutoff"].is_null());
    assert_eq!(
        launch_inputs(&url, run, key, execution)
            .send()
            .unwrap()
            .status(),
        403
    );
    drop(stream);
    drop(server);
    let retirement = write_scoped_prompt(
        &f.db,
        &excess,
        2,
        Some("default"),
        Some(state.as_str()),
        0,
        None,
    );
    let (_server, url) = f.server("");
    let _stream = super::declarations::availability_stream(&url, WAIT);
    start_agent(&url, run, key, execution)
        .error_for_status()
        .unwrap();
    let launch = ok(launch_inputs(&url, run, key, execution));
    assert_eq!(launch["context"]["instructions"], exact);
    assert_eq!(launch["context"]["prompts"].as_array().unwrap().len(), 1);
    assert!(launch["activity_cutoff"].as_i64().unwrap() >= retirement);
}

#[test]
fn live_journal_limits_writes_and_preserves_exact_version_receipts() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    install_agent_policy(&url);
    let issue = new_issue(&url, "contribute");
    let (stream, agent) = launch_fixture(&url);
    let run = agent["run_id"].as_str().unwrap();
    let key = agent["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    start_agent(&url, run, key, execution)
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
    let before = cli(&url, &["show", &issue]);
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
    assert_eq!(cli(&url, &["show", &issue]), before);
    assert!(
        read()
            .query(&[("after", 1)])
            .send()
            .unwrap()
            .status()
            .is_client_error()
    );
    drop(stream);
    drop(server);
    let db = Connection::open(&f.db).unwrap();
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
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let route = format!("{url}/v1/prompts/{}", Uuid::new_v4());
    let state = shunt::workflow::WorkflowStateId::DONE;
    prompt(
        &route,
        USER,
        0,
        Some(state.as_str()),
        Some("handover checklist"),
    )
    .error_for_status()
    .unwrap();
    let oversized = prompt(
        &route,
        USER,
        1,
        Some(state.as_str()),
        Some(&"é".repeat(4097)),
    );
    assert_eq!(oversized.status(), 422);
    assert!(!oversized.text().unwrap().contains('é'));
    let missing_scope = http()
        .put(&route)
        .bearer_auth(USER)
        .json(&json!({
            "base_revision":1,"name":"same","body":"edited handover checklist"
        }))
        .send()
        .unwrap();
    let stored = ok(get(&route, USER));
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
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let marker = "synthetic packing checklist";
    let response = http()
        .put(format!("{url}/v1/prompts/{}", Uuid::new_v4()))
        .bearer_auth(USER)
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
    let f = Fixture::new();
    let (server, _) = f.server("");
    drop(server);
    let state = shunt::workflow::WorkflowStateId::IMPLEMENT;
    let ids: [String; 4] = std::array::from_fn(|_| Uuid::new_v4().to_string());
    for (index, scope, position, text) in [
        (0, Some(state.as_str()), 0, "state"),
        (1, None, 10, "project first"),
        (2, None, 20, "retired"),
        (3, None, 30, "project last"),
    ] {
        write_scoped_prompt(
            &f.db,
            &ids[index],
            1,
            Some("default"),
            scope,
            position,
            Some(text),
        );
    }
    write_scoped_prompt(
        &f.db,
        &ids[1],
        2,
        Some("default"),
        None,
        10,
        Some("project edited"),
    );
    write_scoped_prompt(&f.db, &ids[2], 2, Some("default"), None, 20, None);
    let (_server, url) = f.server("");
    install_agent_policy(&url);
    new_issue(&url, "check order");
    let (_stream, agent) = launch_fixture(&url);
    let run = agent["run_id"].as_str().unwrap();
    let key = agent["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    start_agent(&url, run, key, execution)
        .error_for_status()
        .unwrap();
    let inputs = ok(launch_inputs(&url, run, key, execution));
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
    use super::transitions::{actor_write, observed};

    let f = Fixture::new();
    let workflow = Uuid::new_v4();
    let intake = Uuid::new_v4();
    let implement = Uuid::new_v4();
    let shipped = Uuid::new_v4();
    let definition = f.root.path().join("workflow.json");
    fs::write(&definition, json!({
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
    }).to_string()).unwrap();
    let (server, _) = f.server_with_workflow("base", "127.0.0.1:0", Some(&definition));
    drop(server);
    let item = Uuid::new_v4().to_string();
    write_scoped_prompt(
        &f.db,
        &Uuid::new_v4().to_string(),
        1,
        Some("default"),
        None,
        0,
        Some("shared context"),
    );
    write_canonical_prompt(
        &f.db,
        &item,
        1,
        "default",
        &implement.to_string(),
        "imported A",
    );
    write_canonical_prompt(
        &f.db,
        &Uuid::new_v4().to_string(),
        1,
        "default",
        shunt::workflow::WorkflowStateId::IMPLEMENT.as_str(),
        "starter only",
    );

    let (server, url) = f.server("base");
    allow_fixed_pair(&url, "default", &implement.to_string());
    install_routing_policy(
        &url,
        &format!(
            r#"package shunt.routing
destination := {{"kind":"external_actor","actor":"tracer"}} if input.state.id == "{intake}"
destination := {{"kind":"agent"}} if input.state.id != "{intake}""#
        ),
    );
    let created = cli(
        &url,
        &["create", "--task", "imported", "--workflow-revision", "13"],
    );
    let issue = created["issue_id"].as_str().unwrap();
    let ready = observed(&url, issue);
    assert_eq!(cli(&url, &["show", issue])["workflow_state"], json!(intake));
    let active = actor_write(
        &url,
        issue,
        "activate",
        EXTERNAL,
        &ready,
        json!({"base_version":ready["version"]}),
    )
    .error_for_status()
    .unwrap()
    .json::<Value>()
    .unwrap();
    assert_eq!(active["workflow_state"], json!(implement));

    let (stream, first) = launch_fixture(&url);
    let run = first["run_id"].as_str().unwrap();
    let key = first["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    let execution_text = execution.to_string();
    start_agent(&url, run, key, execution)
        .error_for_status()
        .unwrap();
    let first_launch = ok(launch_inputs(&url, run, key, execution));
    assert_eq!(
        first_launch["context"]["instructions"],
        "base\n\nshared context\n\nimported A"
    );
    claim_fixture(&url, run, key, execution);
    let journal = format!("{url}/v1/agents/{run}/journal");
    assert_eq!(
        ok(post(
            &journal,
            key,
            &json!({"execution_id":execution,"request_id":Uuid::new_v4(),"entry":"remember handoff"})
        ))["version"],
        1
    );
    let version = cli(&url, &["show", issue])["version"].to_string();
    let output = proposal_command(&url, key, run, &execution_text, issue, &version)
        .args(["--task", "proposed prerequisite", "--blocks-parent"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let child: Value = serde_json::from_slice(&output.stdout).unwrap();
    let child = child["issue_id"].as_str().unwrap();
    let parent = cli(&url, &["show", issue]);
    let receipt = super::quarantine::handoff_cli(
        &url,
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
    let blocked = cli(&url, &["show", issue]);
    assert_eq!(blocked["status"], "blocked");
    assert_eq!(
        blocked["state_entry_version"],
        active["state_entry_version"]
    );
    finish_agent(&url, run, key, execution, &f.revision);
    stop(&url, run, &execution_text);
    drop(stream);
    drop(server);

    let cutoff = write_canonical_prompt(
        &f.db,
        &item,
        2,
        "default",
        &implement.to_string(),
        "imported B",
    );
    let (_server, url) = f.server("base");
    post(
        &format!("{url}/v1/issues/{child}/review"),
        USER,
        &json!({"base_version":1,"decision":"reject"}),
    )
    .send()
    .unwrap()
    .error_for_status()
    .unwrap();
    let (stream, second) = launch_fixture(&url);
    let next = second["run_id"].as_str().unwrap();
    let next_key = second["run_key"].as_str().unwrap();
    let next_execution = Uuid::new_v4();
    assert_ne!(run, next);
    start_agent(&url, next, next_key, next_execution)
        .error_for_status()
        .unwrap();
    let second_launch = ok(launch_inputs(&url, next, next_key, next_execution));
    assert!(second_launch["activity_cutoff"].as_i64().unwrap() >= cutoff);
    assert_eq!(
        second_launch["context"]["instructions"],
        "base\n\nshared context\n\nimported B"
    );
    assert_eq!(
        agent_history(&url, run)["launch_context"],
        first_launch["context"]
    );
    assert_eq!(
        ok(get(&format!("{url}/v1/agents/{next}/journal"), next_key)
            .query(&[("execution_id", next_execution)]))["body"],
        "remember handoff"
    );
    let claim = claim_fixture(&url, next, next_key, next_execution);
    let current = cli(&url, &["show", issue]);
    assert_eq!(
        current["state_entry_version"],
        active["state_entry_version"]
    );
    ok(post(
        &format!("{url}/v1/agents/{next}/claims/{claim}/action"),
        next_key,
        &json!({"execution_id":next_execution,"action":"complete","body":{"base_version":current["version"],"workflow_revision":current["workflow_revision"]}}),
    ));
    finish_agent(&url, next, next_key, next_execution, &f.revision);
    stop(&url, next, &next_execution.to_string());
    drop(stream);

    new_issue(&url, "starter");
    let (_stream, starter) = launch_fixture(&url);
    let starter_run = starter["run_id"].as_str().unwrap();
    let starter_key = starter["run_key"].as_str().unwrap();
    let starter_execution = Uuid::new_v4();
    start_agent(&url, starter_run, starter_key, starter_execution)
        .error_for_status()
        .unwrap();
    let starter_launch = ok(launch_inputs(
        &url,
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
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let index = format!("{url}/v1/prompts");
    assert_eq!(
        ok(get(&index, USER)),
        json!({"next_cursor":null,"items":[]})
    );

    let state_id = shunt::workflow::WorkflowStateId::IMPLEMENT;
    let ids: Vec<_> = (0..34).map(|_| Uuid::new_v4()).collect();
    let path = |item: Uuid| format!("{index}/{item}");
    for (i, item) in ids.iter().enumerate() {
        let state = (i >= 32).then_some(state_id.as_str());
        prompt(&path(*item), USER, 0, state, Some("private prompt text"))
            .error_for_status()
            .unwrap();
    }
    prompt(&path(ids[33]), USER, 1, Some(state_id.as_str()), None)
        .error_for_status()
        .unwrap();
    install_agent_policy(&url);
    new_issue(&url, "prompt discovery");
    let (_stream, assignment) = launch_fixture(&url);
    let run = assignment["run_id"].as_str().unwrap();
    let key = assignment["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    start_agent(&url, run, key, execution)
        .error_for_status()
        .unwrap();

    assert_eq!(http().get(&index).send().unwrap().status(), 403);
    for actor in [RUNNER, EXTERNAL, key] {
        assert_eq!(get(&index, actor).send().unwrap().status(), 403);
    }
    let first = ok(get(&index, USER));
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
    prompt(&path(ids[32]), USER, 1, None, Some("new project scope"))
        .error_for_status()
        .unwrap();
    prompt(&path(added), USER, 0, None, Some("new item"))
        .error_for_status()
        .unwrap();

    let cursor = first["next_cursor"].as_str().unwrap();
    let next = format!("{index}?cursor={cursor}");
    let second = ok(get(&next, USER));
    assert_eq!(
        second,
        json!({"next_cursor":null,"items":[
            {"item":ids[32],"revision":1,"workflow_revision":2,"state":state_id,"name":"same","retired":false},
            {"item":ids[33],"revision":2,"workflow_revision":2,"state":state_id,"name":"same","retired":true}
        ]})
    );
    let fresh = ok(get(&index, USER));
    let fresh_cursor = fresh["next_cursor"].as_str().unwrap();
    assert_ne!(cursor, fresh_cursor);
    let next = format!("{index}?cursor={fresh_cursor}");
    let second = ok(get(&next, USER));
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
            get(&format!("{index}?{suffix}"), USER)
                .send()
                .unwrap()
                .status(),
            422
        );
    }
    assert_eq!(ok(get(&path(ids[32]), USER))["body"], "new project scope");
    assert_eq!(
        ok(get(&format!("{}?revision=1", path(ids[32])), USER))["body"],
        "private prompt text"
    );
}

// Canonical context has no operator writer on this checkpoint. Seed the same
// version and activity rows the canonical store writer commits atomically.
fn write_canonical_prompt(
    db_path: &Path,
    id: &str,
    revision: i64,
    project: &str,
    state: &str,
    body: &str,
) -> i64 {
    write_scoped_prompt(
        db_path,
        id,
        revision,
        Some(project),
        Some(state),
        0,
        Some(body),
    )
}

fn write_scoped_prompt(
    db_path: &Path,
    id: &str,
    revision: i64,
    project: Option<&str>,
    state: Option<&str>,
    position: i64,
    body: Option<&str>,
) -> i64 {
    let mut db = Connection::open(db_path).unwrap();
    let tx = db.transaction().unwrap();
    if revision == 1 {
        tx.execute("INSERT INTO context_items VALUES (?,'prompt')", [id])
            .unwrap();
    }
    let kind = if body.is_some() {
        "context_item_updated"
    } else {
        "context_item_deleted"
    };
    tx.execute("INSERT INTO activity(kind,actor) VALUES(?,'user')", [kind])
        .unwrap();
    let sequence = tx.last_insert_rowid();
    tx.execute(
        "INSERT INTO context_item_versions(item_id,revision,activity_sequence,project_id,state_id,
                                             position,name,required,content_bytes,payload)
         VALUES(?,?,?,?,?,?,'fixture',1,?,?)",
        rusqlite::params![
            id,
            revision,
            sequence,
            project,
            state,
            position,
            body.map(str::len),
            body.map(|body| json!({"body":body,"required":true}).to_string())
        ],
    )
    .unwrap();
    tx.commit().unwrap();
    sequence
}

fn rename_canonical_state(db_path: &Path) {
    Connection::open(db_path).unwrap().execute_batch(
        "BEGIN;
        INSERT INTO workflow_states(revision,id,kind,name,position)
        SELECT 3,id,kind,CASE kind WHEN 'active' THEN 'Build' ELSE name END,position FROM workflow_states WHERE revision=2;
        INSERT INTO workflow_definitions(revision,initial,workflow_id,name,description)
        SELECT 3,initial,workflow_id,name,description FROM workflow_definitions WHERE revision=2;
        INSERT INTO workflow_edges(revision,source,action,destination,id,actors_unrestricted,run,external,user_action)
        SELECT 3,source,action,destination,id,actors_unrestricted,run,external,user_action
        FROM workflow_edges WHERE revision=2;
        UPDATE workflow_heads SET revision=3 WHERE revision=2;
        INSERT INTO activity(kind,actor,definition_revision) VALUES('workflow_definition_published','user',3);
        COMMIT;",
    ).unwrap();
}

#[test]
fn canonical_agent_inspects_frozen_context_and_the_live_journal_across_rename() {
    use super::declarations::{agent_history, availability_stream, install_agent_policy, register};
    use super::quarantine::stop;

    let mut f = Fixture::new();
    let (server, _) = f.server("base");
    drop(server);
    let state = shunt::workflow::WorkflowStateId::IMPLEMENT;
    let state = state.as_str();
    let other_state = shunt::workflow::WorkflowStateId::DONE;
    let item = Uuid::new_v4().to_string();
    let sequence_a = write_canonical_prompt(&f.db, &item, 1, "default", state, "context A");
    write_canonical_prompt(
        &f.db,
        &Uuid::new_v4().to_string(),
        1,
        "other",
        state,
        "other project",
    );
    write_canonical_prompt(
        &f.db,
        &Uuid::new_v4().to_string(),
        1,
        "default",
        other_state.as_str(),
        "other state",
    );

    let (server, url) = f.server("base");
    install_agent_policy(&url);
    let issue = new_issue(&url, "canonical context fixture");
    let initial = cli(&url, &["show", &issue]);
    assert_eq!(initial["workflow_state"], state);
    assert_eq!(initial["workflow_state_name"], "Implement");
    let mut stream = availability_stream(&url, WAIT);
    let offer = frame(&mut stream);
    assert_eq!(offer["state"], state);
    let first: Value = register(&url, Uuid::new_v4(), &offer)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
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
    start(&url, run, key, execution);
    let a = launch(&url, run, key, execution);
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
    assert_eq!(journal(&url, run, key, execution)["version"], 0);
    let journal_write =
        json!({"execution_id":execution,"request_id":Uuid::new_v4(),"entry":"new live journal"});
    let mut wrong_scope = journal_write.clone();
    wrong_scope["state_id"] = json!(other_state.as_str());
    assert!(
        post(&journal_url(&url, run), key, &wrong_scope)
            .send()
            .unwrap()
            .status()
            .is_client_error()
    );
    assert_eq!(
        post(&journal_url(&url, run), RUNNER, &journal_write)
            .send()
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        ok(post(&journal_url(&url, run), key, &journal_write))["version"],
        1
    );
    assert_eq!(
        journal(&url, run, key, execution)["body"],
        "new live journal"
    );

    drop(stream);
    drop(server);
    let sequence_b = write_canonical_prompt(&f.db, &item, 2, "default", state, "context B");
    assert!(sequence_b > a["activity_cutoff"].as_i64().unwrap());
    rename_canonical_state(&f.db);

    let (server, url) = f.server("base");
    let renamed = cli(&url, &["show", &issue]);
    assert_eq!(renamed["workflow_state"], state);
    assert_eq!(renamed["workflow_state_name"], "Build");
    let stream = availability_stream(&url, WAIT);
    post(
        &format!("{url}/v1/runs/{run}/ownership"),
        RUNNER,
        &json!({"execution_id":execution,"observation":"live"}),
    )
    .send()
    .unwrap()
    .error_for_status()
    .unwrap();
    start(&url, run, key, execution);
    assert_eq!(launch(&url, run, key, execution), a);
    assert_eq!(
        journal(&url, run, key, execution)["body"],
        "new live journal"
    );
    assert_eq!(agent_history(&url, run)["launch_context"], a["context"]);
    post(&format!("{url}/v1/runs/{run}/finish"), key,
        &json!({"execution_id":execution,"report":{"process":{"status":"exited","code":0,"revision":"fixture"},"usage":null}}))
        .send().unwrap().error_for_status().unwrap();
    stop(&url, run, &execution.to_string());
    drop(stream);

    let (stream, second) = super::declarations::launch_fixture(&url);
    let next = second["run_id"].as_str().unwrap();
    let next_key = second["run_key"].as_str().unwrap();
    let next_execution = Uuid::new_v4();
    start(&url, next, next_key, next_execution);
    let b = launch(&url, next, next_key, next_execution);
    assert_eq!(b["launch"]["workflow_revision"], 3);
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
        journal(&url, next, next_key, next_execution)["body"],
        "new live journal"
    );

    drop(stream);
    let restored = super::restore::restore_copy(&f, server);
    f.db = restored.join("shunt.sqlite");
    let (_server, url) = f.server("base");
    assert_eq!(agent_history(&url, run)["launch_context"], a["context"]);
    assert_eq!(agent_history(&url, next)["launch_context"], b["context"]);
    let held = post(
        &journal_url(&url, next),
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
    use super::declarations::{availability_stream, install_agent_policy, register};
    let f = Fixture::new();
    let definition = f.root.path().join("canonical.json");
    let workflow = Uuid::new_v4();
    let state = Uuid::new_v4();
    fs::write(
        &definition,
        json!({
            "id": workflow,"revision":80,"name":"Fixture graph","description":null,
            "initial_state_id":state,
            "states":[{"id":state,"name":"Build fixture","position":0,"category":"active"}],
            "transitions":[]
        })
        .to_string(),
    )
    .unwrap();
    let (server, _) = f.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    drop(server);
    {
        let db = Connection::open(&f.db).unwrap();
        let body = "x".repeat(5000);
        let payload = json!({"body":body,"required":true}).to_string();
        for position in 0..2 {
            let item = Uuid::new_v4().to_string();
            db.execute("INSERT INTO context_items VALUES(?,'prompt')", [&item])
                .unwrap();
            db.execute(
                "INSERT INTO activity(kind,actor) VALUES('context_item_updated','user')",
                [],
            )
            .unwrap();
            let sequence = db.last_insert_rowid();
            db.execute(
                "INSERT INTO context_item_versions(item_id,revision,activity_sequence,project_id,state_id,
                                                  position,name,required,content_bytes,payload)
                 VALUES(?,1,?,'default',?,?,'required',1,?,?)",
                rusqlite::params![item,sequence,state.to_string(),position,body.len(),payload],
            ).unwrap();
        }
    }
    let (_server, url) = f.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    allow_fixed_pair(&url, "default", &state.to_string());
    install_agent_policy(&url);
    cli(
        &url,
        &[
            "create",
            "--task",
            "required context bounds",
            "--workflow-revision",
            "80",
        ],
    );
    let mut stream = availability_stream(&url, WAIT);
    let offer = frame(&mut stream);
    assert_eq!(offer["workflow"], workflow.to_string());
    assert_eq!(offer["state"], state.to_string());
    let agent: Value = register(&url, Uuid::new_v4(), &offer)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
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
    let history = super::declarations::agent_history(&url, run);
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
    use super::declarations::{
        agent_history, availability_stream, install_agent_policy, launch_fixture,
    };

    let f = Fixture::new();
    let (server, _) = f.server("");
    drop(server);
    let state = shunt::workflow::WorkflowStateId::IMPLEMENT;
    let item = Uuid::new_v4().to_string();
    write_canonical_prompt(&f.db, &item, 1, "default", state.as_str(), "context A");
    let (server, url) = f.server("");
    install_agent_policy(&url);
    let issue = new_issue(&url, "reroute the pending agent's issue");
    let (stream, assignment) = launch_fixture(&url);
    let run = assignment["run_id"].as_str().unwrap();
    let key = assignment["run_key"].as_str().unwrap();
    let original = agent_history(&url, run);
    assert_eq!(original["workflow_revision"], 2);
    assert_eq!(original["phase"], "assigned");
    drop(stream);
    drop(server);

    let context_b = write_canonical_prompt(&f.db, &item, 2, "default", state.as_str(), "context B");
    rename_canonical_state(&f.db);
    let (server, url) = f.server("");
    let stream = availability_stream(&url, WAIT);
    wait_until(|| {
        let view = cli(&url, &["show", &issue]);
        view["workflow_revision"] == 3 && view["hold_reason"].is_null()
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
    let rejected_history = agent_history(&url, run);
    assert_eq!(rejected_history, original);
    post(&format!("{url}/v1/agents/{run}/cancel"), USER, &Value::Null)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    drop(stream);

    let (stream, fresh) = launch_fixture(&url);
    let next = fresh["run_id"].as_str().unwrap();
    let next_key = fresh["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    assert_ne!(next, run);
    start(next, next_key, execution).error_for_status().unwrap();
    let inputs = ok(get(&format!("{url}/v1/runs/{next}/launch"), next_key)
        .query(&[("execution_id", execution)]));
    assert_eq!(inputs["launch"]["workflow_revision"], 3);
    assert_eq!(inputs["context"]["state_id"], state.as_str());
    assert!(inputs["activity_cutoff"].as_i64().unwrap() >= context_b);
    assert_eq!(inputs["context"]["instructions"], "context B");
    drop(stream);
    drop(server);
    let db = Connection::open(&f.db).unwrap();
    let starts: i64 = db
        .query_row(
            "SELECT count(*) FROM activity WHERE run_id=? AND kind='agent_started'",
            [run],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(starts, 0);
}
