use super::declarations::{agent_history, claim_fixture, install_routing_policy, launch_fixture};
use super::*;

const INTAKE: &str = "10000000-0000-4000-8000-000000000001";
const BUILD: &str = "10000000-0000-4000-8000-000000000002";
const SHIPPED: &str = "10000000-0000-4000-8000-000000000003";
const CHECK: &str = "10000000-0000-4000-8000-000000000004";
const ACCEPTED: &str = "10000000-0000-4000-8000-000000000005";

const DEFINITION: &str = r#"{
    "id": "10000000-0000-4000-8000-000000000020",
    "name": "Intake fixture",
    "revision": 13,
    "initial_state_id": "10000000-0000-4000-8000-000000000001",
    "states": [
        {"id": "10000000-0000-4000-8000-000000000001", "name": "Intake", "position": 0, "category": "active"},
        {"id": "10000000-0000-4000-8000-000000000002", "name": "Build", "position": 1, "category": "active"},
        {"id": "10000000-0000-4000-8000-000000000003", "name": "Shipped", "position": 2, "category": "terminal"}
    ],
    "transitions": [
        {"id": "10000000-0000-4000-8000-000000000021", "action": "activate",
         "source_state_id": "10000000-0000-4000-8000-000000000001",
         "destination_state_id": "10000000-0000-4000-8000-000000000002",
         "actors": [{"kind": "external", "name": "tracer"}]},
        {"id": "10000000-0000-4000-8000-000000000022", "action": "complete",
         "source_state_id": "10000000-0000-4000-8000-000000000002",
         "destination_state_id": "10000000-0000-4000-8000-000000000003",
         "actors": [{"kind": "agent"}]}
    ]
}"#;

fn route_wait_state(url: &str, state: &str) {
    install_routing_policy(
        url,
        &format!(
            r#"package shunt.routing
        destination := {{"kind":"external_actor","actor":"tracer"}} if input.state.id == "{state}"
        destination := {{"kind":"agent"}} if input.state.id != "{state}"
    "#
        ),
    );
}

fn actor_observation(url: &str, issue: &str) -> Value {
    let mut observation = Value::Null;
    wait_until(|| {
        let output = command()
            .env("SHUNT_API_KEY", EXTERNAL)
            .env("SHUNT_SERVER", url)
            .args(["issue", "actions", issue])
            .output()
            .unwrap();
        assert!(output.status.success());
        observation = serde_json::from_slice(&output.stdout).unwrap();
        observation["route_decision"].is_string()
    });
    observation
}

fn guarded(mut body: Value, observation: &Value) -> Value {
    body["workflow_revision"] = observation["workflow_revision"].clone();
    body
}

fn actor_take(
    url: &str,
    issue: &str,
    action: &str,
    version: i64,
    observation: &Value,
    extra: &[&str],
) -> std::process::Output {
    let mut args = vec!["transition", issue, action, "--base-version"];
    let base = version.to_string();
    let revision = observation["workflow_revision"].to_string();
    args.extend([&base, "--workflow-revision", &revision]);
    args.extend_from_slice(extra);
    command()
        .env("SHUNT_API_KEY", EXTERNAL)
        .env("SHUNT_SERVER", url)
        .args(["issue"])
        .args(&args)
        .output()
        .unwrap()
}

fn finish_agent(url: &str, run: &str, key: &str, execution: Uuid, code: i32) -> Value {
    super::quarantine::post(
        &format!("{url}/v1/runs/{run}/finish"),
        key, json!({"execution_id":execution,"report":{"process":{"status":"exited","code":code,"checkouts":[]}}}),
    ).error_for_status().unwrap().json().unwrap()
}

pub(super) fn installed(f: &Fixture) -> (Process, String) {
    let file = f.root.path().join("definition.json");
    fs::write(&file, DEFINITION).unwrap();
    let (server, url) = f.server_with_workflow("", "127.0.0.1:0", Some(&file));
    allow_fixed_pair(&url, "default", BUILD);
    (server, url)
}

pub(super) fn imported(url: &str, task: &str) -> String {
    cli(url, &["create", "--title", task])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn backup(action: &str, paths: &[&Path]) {
    let output = command()
        .args(["backup", action])
        .args(paths)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn local_command_decomposes_then_owner_activates_and_actor_accepts() {
    const ACCEPTANCE: &str = "10000000-0000-4000-8000-000000000006";
    let fixture = Fixture::new();
    let definition = fixture.root.path().join("decomposition.json");
    let mut graph: Value = serde_json::from_str(DEFINITION).unwrap();
    graph["states"][0]["category"] = json!("backlog");
    graph["states"].as_array_mut().unwrap().extend([
        json!({"id":CHECK,"name":"Assess","position":3,"category":"active"}),
        json!({"id":ACCEPTANCE,"name":"Acceptance","position":4,"category":"active"}),
    ]);
    graph["transitions"][0]["actors"] = json!([{"kind":"user"}]);
    graph["transitions"][0]["destination_state_id"] = json!(CHECK);
    graph["transitions"].as_array_mut().unwrap().push(json!({
        "id": Uuid::new_v4(), "action": "start-parent",
        "source_state_id": INTAKE, "destination_state_id": BUILD,
        "actors": [{"kind":"user"}]
    }));
    for (action, source, destination) in [
        ("assess", CHECK, ACCEPTANCE),
        ("accept", ACCEPTANCE, SHIPPED),
    ] {
        graph["transitions"].as_array_mut().unwrap().push(json!({
            "id":Uuid::new_v4(),"action":action,
            "source_state_id":source,"destination_state_id":destination,
            "actors":[{"kind":"external","name":"tracer"}],
            "requirements":[{"kind":"file","name":"assessment"}]
        }));
    }
    fs::write(&definition, graph.to_string()).unwrap();
    let (_server, url) = fixture.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    select_fixture_definition(&url, &definition);
    allow_fixed_pair(&url, "default", BUILD);
    install_routing_policy(
        &url,
        &format!(
            r#"package shunt.routing
            destination := {{"kind":"agent"}} if input.state.id == "{BUILD}"
            destination := {{"kind":"external_actor","actor":"tracer"}} if input.state.id != "{BUILD}""#
        ),
    );
    let parent = imported(&url, "decompose");
    super::quarantine::post(
        &format!("{url}/v1/issues/{parent}/workflow/start-parent"),
        USER,
        json!({"base_version":1,"workflow_revision":13}),
    )
    .error_for_status()
    .unwrap();
    let marker = fixture.root.path().join("handoff");
    let runner = run_runner(
        &url,
        r#"
        cat >/dev/null
        candidate=$("$SHUNT_AGENT_CLI" issue queue | jq -ce --arg issue "$2" '.[] | select(.issue == $issue)')
        "$SHUNT_AGENT_CLI" issue claim --candidate "$candidate" >/dev/null
        child=$("$SHUNT_AGENT_CLI" issue create --blocks "$2" --title 'Assess prerequisite' | jq -er .issue_id)
        version=$("$SHUNT_AGENT_CLI" issue actions "$2" | jq -er .version)
        "$SHUNT_AGENT_CLI" issue handoff "$2" --base-version "$version" >/dev/null
        printf '%s\n%s\n' "$SHUNT_AGENT_RUN" "$child" > "$1.tmp"
        mv "$1.tmp" "$1"
        "#,
        &[&marker, Path::new(&parent)],
    );
    wait_until(|| marker.exists());
    let ids = fs::read_to_string(marker).unwrap();
    let mut ids = ids.lines();
    let run = ids.next().unwrap();
    let child = ids.next().unwrap();
    wait_until(|| {
        let history = agent_history(&url, run);
        history["settlement"]["outcome"] == "progress" && history["stop_pending"] == false
    });
    let history = agent_history(&url, run);
    assert_eq!(history["claims"][0]["issue_id"], parent);
    assert_eq!(history["claims"][0]["outcome"], "handed_off");
    assert_eq!(
        history["claims"][0]["handoff"]["blockers"][0]["issue_id"],
        child
    );
    drop(runner);

    let show = |issue: &str| cli(&url, &["show", issue]);
    assert_eq!(show(&parent)["status"], "blocked");
    assert_eq!(show(child)["status"], "quarantined");
    super::quarantine::post(
        &format!("{url}/v1/issues/{child}/review"),
        USER,
        json!({"decision":"approve","base_version":1}),
    )
    .error_for_status()
    .unwrap();
    let backlog = show(child);
    assert_eq!(backlog["workflow_state"], INTAKE);
    assert_eq!(backlog["status"], "backlog");
    assert!(backlog["claim"].is_null());
    super::blockers::assert_no_available_work(&url);
    let (watch, frames) = super::activity::actor_queue(&url, &["--snapshot"]);
    assert_eq!(super::activity::queue_frame(&frames)["issues"], json!([]));
    super::quarantine::post(
        &format!("{url}/v1/issues/{child}/workflow/activate"),
        USER,
        json!({"base_version":backlog["version"],"workflow_revision":backlog["workflow_revision"]}),
    )
    .error_for_status()
    .unwrap();
    drop(watch);

    let publish = |text| {
        publish_gate_artifact(
            &url,
            child,
            show(child)["version"].as_i64().unwrap(),
            "assessment",
            "file",
            text,
        )
    };
    let take = |action, evidence: &str| {
        let observed = actor_observation(&url, child);
        actor_take(
            &url,
            child,
            action,
            observed["version"].as_i64().unwrap(),
            &observed,
            &["--evidence-version", evidence],
        )
    };
    let assessment = publish("assessment visit");
    let succeeded = |output: std::process::Output| -> Value {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    };
    assert_eq!(
        succeeded(take("assess", &assessment))["workflow_state"],
        ACCEPTANCE
    );
    let before = show(child);
    assert_eq!(
        before["transition_evidence"]["artifacts"][0]["version_id"],
        assessment
    );
    let stale = take("accept", &assessment);
    assert!(!stale.status.success());
    assert!(String::from_utf8_lossy(&stale.stderr).contains("HTTP 409"));
    assert_eq!(show(child), before);
    assert_eq!(show(&parent)["status"], "blocked");

    let evidence = publish("acceptance visit");
    assert_eq!(
        succeeded(take("accept", &evidence))["workflow_state"],
        SHIPPED
    );
    let pin = &show(child)["transition_evidence"];
    assert_eq!(pin["action"], "accept");
    assert_eq!(pin["actor"], "external:tracer");
    assert_eq!(pin["from_entry_version"], before["state_entry_version"]);
    assert_eq!(pin["artifacts"][0]["version_id"], evidence);
    let unblocked = show(&parent);
    assert_eq!(unblocked["blockers"][0]["issue_id"], child);
    assert_eq!(unblocked["blockers"][0]["complete"], true);
    let mut available = super::declarations::availability_stream(&url, WAIT);
    let offer = frame(&mut available);
    assert_eq!(offer["project_id"], "default");
    assert_eq!(offer["state"], BUILD);
}

#[test]
fn only_explicit_activation_routes_the_pinned_entry_and_survives_restore() {
    let mut f = Fixture::new();
    let (mut server, url) = installed(&f);
    route_wait_state(&url, INTAKE);
    select_fixture_workflow(&url, "default", "10000000-0000-4000-8000-000000000020");
    let issue = imported(&url, "wait for assessment");
    select_fixture_workflow(&url, "default", "66978f1f-b3c7-4f83-8af8-a5a69c2b8b0d");
    let dependent = cli(
        &url,
        &[
            "create",
            "--title",
            "after completion",
            "--blocked-by",
            &issue,
        ],
    );
    let dependent = dependent["issue_id"].as_str().unwrap();
    let before = cli(&url, &["show", dependent]);
    let marker = f.root.path().join("agent-run");
    let gate = f.root.path().join("release");
    let runner = run_runner(
        &url,
        r#"
        cat >/dev/null
        candidate=$("$SHUNT_AGENT_CLI" issue queue | jq -ce '.[0]')
        "$SHUNT_AGENT_CLI" issue claim --candidate "$candidate" >/dev/null
        version=$(printf '%s' "$candidate" | jq -er .version)
        id=$(printf '%s' "$candidate" | jq -er .issue)
        if test "$id" = "$3"; then
            echo "$SHUNT_AGENT_RUN" > "$1.imported.tmp"
            mv "$1.imported.tmp" "$1.imported"
            for attempt in $(seq 1 300); do
                test ! -e "$2" || exit 0
                sleep .05
            done
            exit 97
        fi
        "$SHUNT_AGENT_CLI" issue transition "$id" complete --base-version "$version" --workflow-revision 2 >/dev/null
        echo "$SHUNT_AGENT_RUN" > "$1.control.tmp"
        mv "$1.control.tmp" "$1.control"
    "#,
        &[&marker, &gate, Path::new(&issue)],
    );
    // A younger eligible issue traverses the runner while intake is still routed to the actor.
    let control = cli(&url, &["create", "--title", "prove runner capacity"]);
    select_fixture_workflow(&url, "default", "10000000-0000-4000-8000-000000000020");
    let recorded = |suffix| {
        let path = marker.with_extension(suffix);
        wait_until(|| path.exists());
        fs::read_to_string(path).unwrap().trim().to_owned()
    };
    let control_run = recorded("control");
    wait_until(|| agent_history(&url, &control_run)["stop_pending"] == false);
    assert_eq!(
        agent_history(&url, &control_run)["claims"][0]["issue_id"],
        control["issue_id"]
    );
    let initial = cli(&url, &["show", &issue]);
    assert_eq!(initial["status"], "waiting");
    assert!(initial["claim"].is_null());
    let observed = actor_observation(&url, &issue);
    let route = format!("{url}/v1/issues/{issue}/activity");
    let mut stream = activity::stream(&format!(
        "{route}?state={INTAKE}&snapshot=true&kind=log_appended"
    ));
    let snapshot = frame(&mut stream);
    assert_eq!(snapshot["issue"]["available_actions"], json!(["activate"]));
    let base = snapshot["issue"]["version"].as_i64().unwrap();
    let barrier = std::sync::Barrier::new(2);
    let results = thread::scope(|scope| {
        let call = || {
            barrier.wait();
            actor_take(&url, &issue, "activate", base, &observed, &[])
        };
        let first = scope.spawn(call);
        [call(), first.join().unwrap()]
    });
    assert_eq!(results.iter().filter(|r| r.status.success()).count(), 1);
    let rejected = results.iter().find(|r| !r.status.success()).unwrap();
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("HTTP 409"));
    let response: Value =
        serde_json::from_slice(&results.iter().find(|r| r.status.success()).unwrap().stdout)
            .unwrap();
    assert_eq!(response["available_actions"], json!([]));
    let exit = frame(&mut stream);
    assert_eq!(exit["type"], "tail");
    let change = &exit["event"];
    assert_eq!(change["membership"], "exited");
    assert_eq!(change["actor"], "external:tracer");
    assert_eq!(change["action"], "activate");
    assert_eq!(change["from_entry_version"], 1);
    assert_eq!(change["issue_version"], base + 1);
    assert!(change["run_id"].is_null());
    drop(stream);
    let mut replay = activity::stream(&format!(
        "{route}?state={BUILD}&kind=run_finished&after={}",
        snapshot["high_water"]
    ));
    assert_eq!(frame(&mut replay)["type"], "opened");
    let entered = frame(&mut replay);
    assert_eq!(entered["type"], "replay");
    assert_eq!(entered["event"]["membership"], "entered");
    assert_eq!(entered["event"]["sequence"], change["sequence"]);
    drop(replay);
    let imported_run = recorded("imported");
    http().put(format!("{url}/v1/policy")).bearer_auth(USER)
        .json(&json!({"base_revision":2,"source":"package shunt.routing\ndestination := {\"kind\":\"external_actor\",\"actor\":\"tracer\"}"}))
        .send().unwrap().error_for_status().unwrap();
    fs::write(&gate, "").unwrap();
    wait_until(|| agent_history(&url, &imported_run)["stop_pending"] == false);
    let mut settled = cli(&url, &["show", &issue]);
    assert_eq!(settled["pickup_hold_reason"], Value::Null);
    let history = agent_history(&url, &imported_run);
    assert_eq!(history["state"], BUILD);
    assert_eq!(settled["workflow_revision"], 13);
    assert_eq!(history["claims"][0]["state_entry"], base + 1);
    assert_eq!(history["claims"][0]["issue_id"], issue);
    assert_eq!(history["settlement"]["outcome"], "stalled");
    assert_eq!(cli(&url, &["show", dependent]), before);
    drop(runner);
    rustix::process::kill_process(
        rustix::process::Pid::from_child(&server.0),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(server.wait_for_exit().success());
    let dir = f.root.path().join("bundle");
    let restored = f.root.path().join("restored");
    backup("create", &[&f.db, &dir]);
    backup("verify", &[&dir]);
    backup("restore", &[&dir, &restored]);
    f.db = restored.join("shunt.sqlite");
    let (_server, url) = f.server("");
    settled["pickup_hold_reason"] = json!("restore_hold");
    assert_eq!(cli(&url, &["show", &issue]), settled);
    assert_eq!(agent_history(&url, &imported_run), history);
    let fresh = imported(&url, "use restored revision");
    assert_eq!(cli(&url, &["show", &fresh])["workflow_state"], INTAKE);
}

#[test]
fn only_an_admitted_run_completes_imported_work_and_releases_its_dependents() {
    let f = Fixture::new();
    let (server, url) = installed(&f);
    route_wait_state(&url, INTAKE);
    select_fixture_workflow(&url, "default", "10000000-0000-4000-8000-000000000020");
    let issue = imported(&url, "wait");
    let dep = cli(
        &url,
        &["create", "--title", "dependent", "--blocked-by", &issue],
    );
    let dep = dep["issue_id"].as_str().unwrap();
    let path = format!("{url}/v1/integration/issues/{issue}/transition");
    let base = cli(&url, &["show", &issue])["version"].as_i64().unwrap();
    let post = |path: &str, key: &str, body: Value| {
        http()
            .post(path)
            .bearer_auth(key)
            .json(&body)
            .send()
            .unwrap()
    };
    let observed = actor_observation(&url, &issue);
    for key in [USER, RUNNER] {
        assert_eq!(
            post(
                &format!("{path}/activate"),
                key,
                guarded(json!({"base_version":base}), &observed)
            )
            .status(),
            403
        );
    }
    assert_eq!(
        post(
            &format!("{path}/activate"),
            EXTERNAL,
            guarded(json!({"base_version":base-1}), &observed)
        )
        .status(),
        409
    );
    assert_eq!(
        post(
            &format!("{path}/activate"),
            EXTERNAL,
            guarded(json!({"base_version":base}), &observed)
        )
        .status(),
        200
    );
    let (assignment_stream, a) = launch_fixture(&url);
    let run = a["run_id"].as_str().unwrap();
    let key = a["run_key"].as_str().unwrap();
    let owner = Uuid::new_v4();
    let run_url = format!("{url}/v1/runs/{run}");
    post(
        &format!("{run_url}/start"),
        key,
        json!({"execution_id":owner}),
    )
    .error_for_status()
    .unwrap();
    let claim = claim_fixture(&url, run, key, owner);
    let before = cli(&url, &["show", &issue]);
    assert_eq!(before["claim"]["id"], claim);
    let version = before["version"].as_i64().unwrap();
    let body = json!({"base_version":version});
    assert_eq!(
        post(
            &format!("{path}/complete"),
            EXTERNAL,
            guarded(body.clone(), &observed)
        )
        .status(),
        409
    );
    let complete_url = format!("{url}/v1/agents/{run}/claims/{claim}/action");
    let report = json!({"execution_id":owner,"action":"complete","body":{"base_version":version,"workflow_revision":before["workflow_revision"]}});
    let mut wrong = report.clone();
    wrong["execution_id"] = json!(Uuid::new_v4());
    assert_eq!(post(&complete_url, key, wrong).status(), 403);
    assert_eq!(cli(&url, &["show", &issue]), before);
    let terminal: Value = post(&complete_url, key, report.clone())
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(terminal["state"], SHIPPED);
    assert!(cli(&url, &["show", &issue])["claim"].is_null());
    drop(assignment_stream);
    drop(server);
    let (server, restarted) = f.server_at("", url.strip_prefix("http://").unwrap());
    assert_eq!(restarted, url);
    let replay: Value = post(&complete_url, key, report.clone())
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(replay, terminal);
    let mut changed = report;
    changed["body"]["base_version"] = json!(version + 1);
    assert_eq!(post(&complete_url, key, changed).status(), 409);
    let after_retry = cli(&url, &["show", &issue]);
    assert_eq!(after_retry["version"], terminal["version"]);
    assert_eq!(after_retry["workflow_state"], SHIPPED);
    assert_eq!(cli(&url, &["show", dep])["blockers"][0]["complete"], true);
    let receipt = finish_agent(&url, run, key, owner, 7);
    assert_eq!(receipt["outcome"], "progress");
    drop(server);
    let db = Connection::open(&f.db).unwrap();
    let effects:Vec<String>=db.prepare("SELECT a.action FROM activity_related r JOIN activity a USING(sequence) WHERE r.issue_id=? AND r.kind='blocker_completed'").unwrap().query_map([dep],|r|r.get(0)).unwrap().collect::<Result<_,_>>().unwrap();
    assert_eq!(effects, ["complete"]);
}

#[test]
fn imported_work_resumes_after_rejection_and_preserves_history_through_restore() {
    use super::blockers::{issue_activity, set};
    use super::quarantine::{post, proposal_command, stop};
    use reqwest::Method;
    let mut f = Fixture::new();
    let (mut server, url) = installed(&f);
    route_wait_state(&url, INTAKE);
    select_fixture_workflow(&url, "default", "10000000-0000-4000-8000-000000000020");
    let parent = imported(&url, "activated parent");
    let wait = imported(&url, "waiting for assessment");
    let observed = actor_observation(&url, &parent);
    assert!(
        actor_take(&url, &parent, "activate", 1, &observed, &[])
            .status
            .success()
    );
    let (_a_stream, a) = launch_fixture(&url);
    let run = a["run_id"].as_str().unwrap();
    let key = a["run_key"].as_str().unwrap();
    let owner = Uuid::new_v4().to_string();
    let route = format!("{url}/v1/runs/{run}");
    post(
        &format!("{route}/start"),
        key,
        json!({"execution_id":owner}),
    )
    .error_for_status()
    .unwrap();
    let claim = claim_fixture(&url, run, key, Uuid::parse_str(&owner).unwrap());
    assert_eq!(cli(&url, &["show", &parent])["claim"]["id"], claim);
    let output = proposal_command(&url, key, run, &owner)
        .args(["--title", "proposed", "--blocks", &parent])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let created: Value = serde_json::from_slice(&output.stdout).unwrap();
    let child = created["issue_id"].as_str().unwrap();
    assert!(set(&url, Method::PUT, &wait, child, USER).is_success());
    assert_eq!(cli(&url, &["show", &wait])["status"], "blocked");
    let base = command()
        .env("SHUNT_API_KEY", key)
        .env("SHUNT_AGENT_RUN", run)
        .env("SHUNT_AGENT_EXECUTION", &owner)
        .env("SHUNT_SERVER", &url)
        .args(["issue", "actions", &parent])
        .output()
        .unwrap();
    assert!(
        base.status.success(),
        "{}",
        String::from_utf8_lossy(&base.stderr)
    );
    let base = serde_json::from_slice::<Value>(&base.stdout).unwrap()["version"].to_string();
    let confirmed = super::quarantine::handoff_cli(&url, key, run, &owner, &parent, &base);
    let ver = cli(&url, &["show", child])["version"].to_string();
    let reject = command()
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", &url)
        .args(["issue", "reject", child, "--base-version", &ver])
        .output()
        .unwrap();
    assert!(reject.status.success());
    let rejected = cli(&url, &["show", child]);
    assert_eq!(rejected["status"], "rejected");
    assert_eq!(rejected["workflow_revision"], 13);
    assert!(rejected["workflow_state"].is_null());
    let rejected_event = issue_activity(&url, child, 0)
        .into_iter()
        .find(|event| event["kind"] == "proposal_rejected")
        .unwrap();
    let related = issue_activity(&url, &wait, 0)
        .into_iter()
        .find(|event| event["sequence"] == rejected_event["sequence"])
        .unwrap();
    assert_eq!(related["kind"], "blocker_resolution_changed");
    assert_eq!(related["workflow_state"], INTAKE);
    let observation = actor_observation(&url, &wait);
    assert_eq!(observation["version"], related["issue_version"]);
    let waiting = cli(&url, &["show", &wait]);
    assert_eq!(waiting["status"], "waiting");
    assert_eq!(waiting["state_entry_version"], 1);
    assert!(waiting["run"].is_null());
    assert_eq!(waiting["version"], observation["version"]);
    post(
        &format!("{route}/finish"),
        key,
        json!({"execution_id":owner,"report":{"process":{"status":"exited","code":7,"checkouts":[]}}}),
    )
    .error_for_status()
    .unwrap();
    stop(&url, run, &owner);
    let history = cli(&url, &["show", &parent, "--run", run]);
    assert_eq!(history["run"]["claims"][0]["handoff"], confirmed);
    assert_eq!(history["run"]["settlement"]["outcome"], "progress");
    assert_eq!(history["run"]["workflow_revision"], 13);
    let (_next_stream, next) = launch_fixture(&url);
    assert!(set(&url, Method::PUT, &parent, &wait, USER).is_success());
    let next_id = next["run_id"].as_str().unwrap();
    let execution = Uuid::new_v4();
    let next_key = next["run_key"].as_str().unwrap();
    let denied = post(
        &format!("{url}/v1/runs/{next_id}/start"),
        next_key,
        json!({"execution_id":execution}),
    );
    assert_eq!(denied.status(), 503);
    assert_eq!(
        http()
            .get(format!("{url}/v1/agents/{next_id}/queue"))
            .query(&[("execution_id", execution)])
            .bearer_auth(next_key)
            .send()
            .unwrap()
            .status(),
        403,
    );
    let mut fenced = cli(&url, &["show", &parent]);
    assert_eq!(fenced["status"], "blocked");
    assert_eq!(fenced["pickup_hold_reason"], Value::Null);
    assert!(fenced["claim"].is_null());
    assert_eq!(
        fenced["state_entry_version"],
        history["run"]["claims"][0]["state_entry"]
    );
    post(
        &format!("{url}/v1/agents/{next_id}/cancel"),
        USER,
        Value::Null,
    )
    .error_for_status()
    .unwrap();
    rustix::process::kill_process(
        rustix::process::Pid::from_child(&server.0),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(server.wait_for_exit().success());
    let bundle = f.root.path().join("bundle");
    let restored = f.root.path().join("restored");
    backup("create", &[&f.db, &bundle]);
    backup("verify", &[&bundle]);
    backup("restore", &[&bundle, &restored]);
    f.db = restored.join("shunt.sqlite");
    let (_server, url) = f.server("");
    assert_eq!(cli(&url, &["show", child]), rejected);
    assert_eq!(cli(&url, &["show", &parent, "--run", run]), history);
    fenced["pickup_hold_reason"] = json!("restore_hold");
    assert_eq!(cli(&url, &["show", &parent]), fenced);
    assert!(set(&url, Method::DELETE, &parent, &wait, USER).is_success());
    let manifest: Value =
        serde_json::from_slice(&fs::read(restored.join("restore-manifest.json")).unwrap()).unwrap();
    let restore_id = manifest["restore"]["restore_id"].as_str().unwrap();
    assert!(
        command()
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", &url)
            .args(["restore", "activate", restore_id, "--original-fenced"])
            .status()
            .unwrap()
            .success()
    );
    let (_fresh_stream, fresh) = launch_fixture(&url);
    let key = fresh["run_key"].as_str().unwrap();
    let route = format!("{url}/v1/runs/{}", fresh["run_id"].as_str().unwrap());
    let fresh_owner = Uuid::new_v4();
    post(
        &format!("{route}/start"),
        key,
        json!({"execution_id":fresh_owner}),
    )
    .error_for_status()
    .unwrap();
    let id = fresh["run_id"].as_str().unwrap();
    let claim = claim_fixture(&url, id, key, fresh_owner);
    let base = cli(&url, &["show", &parent])["version"].clone();
    let terminal: Value = post(
        &format!("{url}/v1/agents/{id}/claims/{claim}/action"),
        key,
        json!({"execution_id":fresh_owner,"action":"complete","body":{"base_version":base,"workflow_revision":13}}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    assert_eq!(terminal["state"], SHIPPED);
}

fn refused_start(f: &Fixture, listen: &str, definition: &Path) -> String {
    let mut failed = Process(
        command()
            .env("SHUNT_SERVER_SEED", SEED)
            .env("SHUNT_USER_KEY", USER)
            .args(["serve", "--listen", listen])
            .arg("--database")
            .arg(&f.db)
            .arg("--workflow-definition")
            .arg(definition)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    assert!(!failed.wait_for_exit().success());
    assert!(
        std::io::read_to_string(failed.0.stdout.take().unwrap())
            .unwrap()
            .is_empty()
    );
    std::io::read_to_string(failed.0.stderr.take().unwrap()).unwrap()
}

#[test]
fn rejected_startup_cannot_begin_recovery_or_replace_a_pinned_definition() {
    const NEXT_INTAKE: &str = "10000000-0000-4000-8000-000000000101";
    const NEXT_BUILD: &str = "10000000-0000-4000-8000-000000000102";
    const NEXT_SHIPPED: &str = "10000000-0000-4000-8000-000000000103";
    let f = Fixture::new();
    let (mut server, url) = installed(&f);
    install_routing_policy(
        &url,
        &format!(
            r#"package shunt.routing
        intake if input.state.id in ["{INTAKE}", "{NEXT_INTAKE}"]
        destination := {{"kind":"agent"}} if not intake
        destination := {{"kind":"external_actor","actor":"tracer"}} if intake
    "#
        ),
    );
    select_fixture_workflow(&url, "default", "10000000-0000-4000-8000-000000000020");
    let id = imported(&url, "retained entry");
    let observation = actor_observation(&url, &id);
    let activated = actor_take(&url, &id, "activate", 1, &observation, &[]);
    assert!(
        activated.status.success(),
        "{}",
        String::from_utf8_lossy(&activated.stderr)
    );
    let (_availability, registered) = launch_fixture(&url);
    let run = registered["run_id"].as_str().unwrap();
    let execution = Uuid::new_v4();
    let key = registered["run_key"].as_str().unwrap();
    super::quarantine::post(
        &format!("{url}/v1/runs/{run}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    let claim = claim_fixture(&url, run, key, execution);
    let launch = |url: &str| -> Value {
        http()
            .get(format!("{url}/v1/runs/{run}/launch"))
            .query(&[("execution_id", execution)])
            .bearer_auth(key)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    let view = cli(&url, &["show", &id]);
    assert_eq!(view["claim"]["id"], claim);
    let frozen = launch(&url);
    let history = agent_history(&url, run);
    for action in ["activate", "complete"] {
        let rejected = actor_take(
            &url,
            &id,
            action,
            view["version"].as_i64().unwrap(),
            &observation,
            &[],
        );
        assert!(!rejected.status.success());
        assert!(String::from_utf8_lossy(&rejected.stderr).contains("HTTP 409"));
    }
    assert_eq!(cli(&url, &["show", &id]), view);
    rustix::process::kill_process(
        rustix::process::Pid::from_child(&server.0),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(server.wait_for_exit().success());
    let deadline = || {
        Connection::open(&f.db)
            .unwrap()
            .query_row(
                "SELECT reconcile_deadline FROM runs WHERE id=?",
                [run],
                |r| r.get::<_, Option<i64>>(0),
            )
            .unwrap()
    };
    assert_eq!(deadline(), None);
    let definition = f.root.path().join("definition.json");
    let original: Value = serde_json::from_str(DEFINITION).unwrap();
    let mut unsupported_actor = original.clone();
    unsupported_actor["transitions"][0]["actors"][0]["name"] = json!("other");
    let mut revision_collision = original.clone();
    revision_collision["revision"] = json!(2);
    let mut duplicate = original.clone();
    duplicate["states"][1]["id"] = json!(INTAKE);
    let mut invalid_identity = original.clone();
    invalid_identity["states"][1]["id"] = json!("two words");
    let mut missing_destination = original.clone();
    missing_destination["transitions"][0]["destination_state_id"] = json!(Uuid::new_v4());
    let mut changed_revision = original.clone();
    changed_revision["states"][1]["name"] = json!("Revised");
    let mut invalid_definitions = [
        unsupported_actor,
        revision_collision,
        duplicate,
        invalid_identity,
        missing_destination,
        changed_revision,
    ]
    .map(|spec| spec.to_string())
    .to_vec();
    invalid_definitions.push(" ".repeat(shunt::workflow_graph::MAX_DEFINITION_BYTES + 1));
    for invalid in invalid_definitions {
        fs::write(&definition, invalid).unwrap();
        refused_start(&f, "127.0.0.1:0", &definition);
        assert_eq!(deadline(), None, "failed startup changed the active run");
    }
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let listen = occupied.local_addr().unwrap().to_string();
    let mut next: Value = serde_json::from_str(
        &DEFINITION
            .replace(INTAKE, NEXT_INTAKE)
            .replace(BUILD, NEXT_BUILD)
            .replace(SHIPPED, NEXT_SHIPPED),
    )
    .unwrap();
    next["id"] = json!(Uuid::new_v4());
    next["name"] = json!("Second intake workflow");
    next["revision"] = json!(14);
    next["states"][1]["name"] = json!("Revised");
    for transition in next["transitions"].as_array_mut().unwrap() {
        transition["id"] = json!(Uuid::new_v4());
    }
    fs::write(&definition, next.to_string()).unwrap();
    let before = fs::read(&f.db).unwrap();
    assert!(refused_start(&f, &listen, &definition).contains("bind Shunt server"));
    let installed: i64 = Connection::open(&f.db)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM workflow_states WHERE revision=14",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!((installed, deadline()), (0, None));
    assert!(
        fs::read(&f.db).unwrap() == before,
        "failed bind changed database bytes"
    );
    drop(occupied);
    let (mut restarted, url) = f.server_at("", &listen);
    assert_eq!(launch(&url), frozen);
    assert_eq!(agent_history(&url, run), history);
    assert_eq!(cli(&url, &["show", &id])["workflow_state"], BUILD);
    rustix::process::kill_process(
        rustix::process::Pid::from_child(&restarted.0),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(restarted.wait_for_exit().success());
    let (_server, url) = f.server_with_workflow("", &listen, Some(&definition));
    assert_eq!(launch(&url), frozen);
    assert_eq!(agent_history(&url, run), history);
    select_fixture_definition(&url, &definition);
    let fresh = cli(&url, &["create", "--title", "new revision"]);
    let fresh = fresh["issue_id"].as_str().unwrap();
    let observation = actor_observation(&url, fresh);
    let changed = actor_take(&url, fresh, "activate", 1, &observation, &[]);
    assert!(changed.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&changed.stdout).unwrap()["workflow_state"],
        NEXT_BUILD
    );
}

#[test]
fn activation_commits_only_explicit_exact_evidence_and_restores_the_pin() {
    for kind in ["file", "folder"] {
        let mut f = Fixture::new();
        let definition = f.root.path().join("evidence.json");
        let mut spec: Value = serde_json::from_str(DEFINITION).unwrap();
        spec["transitions"][0]["requirements"] = json!([{"kind":kind,"name":"assessment"}]);
        fs::write(&definition, spec.to_string()).unwrap();
        let (server, url) = f.server_with_workflow("", "127.0.0.1:0", Some(&definition));
        select_fixture_definition(&url, &definition);
        route_wait_state(&url, INTAKE);
        let issue = imported(&url, "assess");
        let other = imported(&url, "other");
        let publish = |url: &str, id: &str, base, name: &str, kind: &str| {
            publish_gate_artifact(url, id, base, name, kind, "a")
        };
        let old = publish(&url, &issue, 1, "assessment", kind);
        let fresh = publish(&url, &issue, 2, "assessment", kind);
        let wrong_name = publish(&url, &issue, 3, "other", kind);
        let wrong_kind = publish(
            &url,
            &issue,
            4,
            "assessment",
            if kind == "file" { "folder" } else { "file" },
        );
        let foreign = publish(&url, &other, 1, "assessment", kind);
        let take = |url: &str, key: &str, body: Value| {
            let observation = actor_observation(url, &issue);
            http()
                .post(format!(
                    "{url}/v1/integration/issues/{issue}/transition/activate"
                ))
                .bearer_auth(key)
                .json(&guarded(body, &observation))
                .send()
                .unwrap()
                .status()
        };
        assert_eq!(take(&url, EXTERNAL, json!({"base_version":5})), 409);
        for v in [&old, &fresh, &wrong_name, &wrong_kind, &foreign] {
            assert_eq!(
                take(
                    &url,
                    EXTERNAL,
                    json!({"base_version":5,"evidence_versions":[v]})
                ),
                409
            );
        }
        assert_eq!(
            take(
                &url,
                USER,
                json!({"base_version":5,"evidence_versions":[old]})
            ),
            403
        );
        assert_eq!(cli(&url, &["show", &issue])["version"], 5);
        let selected = publish(&url, &issue, 5, "assessment", kind);
        actor_observation(&url, &issue);
        let before = cli(&url, &["show", &issue]);
        assert_eq!(before["workflow_state"], INTAKE);
        assert_eq!(before["version"], 6);
        // Reject the stale issue observation even with the current evidence.
        assert_eq!(
            take(
                &url,
                EXTERNAL,
                json!({"base_version":5,"evidence_versions":[selected]})
            ),
            409
        );
        assert_eq!(cli(&url, &["show", &issue]), before);
        assert_eq!(
            take(
                &url,
                EXTERNAL,
                json!({"base_version":6,"evidence_versions":[fresh]})
            ),
            409
        );
        assert_eq!(cli(&url, &["show", &issue]), before);
        drop(server);
        let db = Connection::open(&f.db).unwrap();
        db.execute_batch("CREATE TRIGGER fail_pin BEFORE INSERT ON transition_evidence BEGIN SELECT RAISE(ABORT,'fixture'); END").unwrap();
        drop(db);
        let (server, url) = f.server("");
        assert_eq!(
            take(
                &url,
                EXTERNAL,
                json!({"base_version":6,"evidence_versions":[selected]})
            ),
            500
        );
        assert_eq!(cli(&url, &["show", &issue]), before);
        drop(server);
        let db = Connection::open(&f.db).unwrap();
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM activity WHERE action='activate'",
                [],
                |r| r.get::<_, u32>(0)
            )
            .unwrap(),
            0
        );
        db.execute_batch("DROP TRIGGER fail_pin").unwrap();
        drop(db);
        let (server, url) = f.server("");
        let observation = actor_observation(&url, &issue);
        let activated = actor_take(
            &url,
            &issue,
            "activate",
            6,
            &observation,
            &["--evidence-version", &selected],
        );
        assert!(
            activated.status.success(),
            "{}",
            String::from_utf8_lossy(&activated.stderr)
        );
        let expected = json!({"action":"activate","actor":"external:tracer","artifacts":[{"kind":kind,"content_type":null,"name":"assessment","version_id":selected}],"workflow_revision":13,"issue_version":7,"from_entry_version":1});
        assert_eq!(
            cli(&url, &["show", &issue])["transition_evidence"],
            expected
        );
        let later = publish(&url, &issue, 7, "assessment", kind);
        assert_ne!(later, selected);
        let mut server = server;
        rustix::process::kill_process(
            rustix::process::Pid::from_child(&server.0),
            rustix::process::Signal::TERM,
        )
        .unwrap();
        assert!(server.wait_for_exit().success());
        let bundle = f.root.path().join("bundle");
        let restore = f.root.path().join("restored");
        let source = fs::read(&f.db).unwrap();
        backup("create", &[&f.db, &bundle]);
        backup("verify", &[&bundle]);
        backup("restore", &[&bundle, &restore]);
        let image = bundle.join("shunt.sqlite");
        let pristine = fs::read(&image).unwrap();
        let manifest = bundle.join("manifest.json");
        let (table, pin) = if kind == "file" {
            ("artifact_versions", "file_id")
        } else {
            ("artifact_folders", "folder_id")
        };
        let rejected = f.root.path().join("rejected-restore");
        for defect in [
            "superseded",
            "wrong entry",
            "published later",
            "opposite kind supersedes",
        ] {
            fs::write(&image, &pristine).unwrap();
            let mut db = Connection::open(&image).unwrap();
            db.pragma_update(None, "foreign_keys", true).unwrap();
            let tx = db.transaction().unwrap();
            match defect {
                "superseded" | "published later" => {
                    let wrong = if defect == "superseded" { &old } else { &later };
                    assert_eq!(
                        tx.execute(
                            &format!("UPDATE transition_evidence SET {pin}=? WHERE issue=?"),
                            rusqlite::params![wrong, issue]
                        )
                        .unwrap(),
                        1
                    );
                    if defect == "published later" {
                        // Isolate the publication cutoff from the source-entry check.
                        assert_eq!(
                            tx.execute(
                                &format!("UPDATE {table} SET state_entry_version=1 WHERE id=?"),
                                [&later]
                            )
                            .unwrap(),
                            1
                        );
                    }
                }
                "wrong entry" => {
                    assert_eq!(
                        tx.execute(
                            &format!("UPDATE {table} SET state_entry_version=NULL WHERE id=?"),
                            [&selected]
                        )
                        .unwrap(),
                        1
                    );
                }
                "opposite kind supersedes" => {
                    let opposite = if kind == "file" {
                        "artifact_folders"
                    } else {
                        "artifact_versions"
                    };
                    // Preserve the combined name's version sequence while backdating the pin.
                    assert_eq!(
                        tx.execute(
                            &format!("UPDATE {table} SET base_version=3,version=3 WHERE id=?"),
                            [&selected]
                        )
                        .unwrap(),
                        1
                    );
                    assert_eq!(
                        tx.execute(
                            &format!("UPDATE {opposite} SET version=4 WHERE id=?"),
                            [&wrong_kind]
                        )
                        .unwrap(),
                        1
                    );
                }
                _ => unreachable!(),
            }
            tx.commit().unwrap();
            drop(db);

            let changed = fs::read(&image).unwrap();
            let mut metadata: Value =
                serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
            metadata["bytes"] = json!(changed.len());
            metadata["sha256"] = json!(hex::encode(ring::digest::digest(
                &ring::digest::SHA256,
                &changed
            )));
            let metadata = serde_json::to_vec(&metadata).unwrap();
            fs::write(&manifest, &metadata).unwrap();
            for (op, args) in [
                ("verify", vec![&bundle]),
                ("restore", vec![&bundle, &rejected]),
            ] {
                let result = command().args(["backup", op]).args(args).output().unwrap();
                assert!(!result.status.success(), "{kind} {defect}: {op} succeeded");
                assert!(
                    String::from_utf8_lossy(&result.stderr)
                        .contains("inconsistent configured action evidence"),
                    "{kind} {defect}: {op}: {}",
                    String::from_utf8_lossy(&result.stderr)
                );
            }
            assert!(!rejected.exists());
            assert_eq!(fs::read(&image).unwrap(), changed);
            assert_eq!(fs::read(&manifest).unwrap(), metadata);
        }
        assert_eq!(fs::read(&f.db).unwrap(), source);
        f.db = restore.join("shunt.sqlite");
        let (_server, url) = f.server("");
        let restored = cli(&url, &["show", &issue]);
        assert_eq!(restored["transition_evidence"], expected);
        let hold = command()
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", &url)
            .args(["restore", "status"])
            .output()
            .unwrap();
        assert!(serde_json::from_slice::<Value>(&hold.stdout).unwrap()["restore_id"].is_string());
    }
}

#[test]
fn configured_submit_and_evidenced_accept_share_the_pinned_workflow() {
    let f = Fixture::new();
    let path = f.root.path().join("check.json");
    fs::write(
        &path,
        r#"{
    "id": "10000000-0000-4000-8000-000000000030",
    "name": "Review fixture",
    "revision": 13,
    "initial_state_id": "10000000-0000-4000-8000-000000000002",
    "states": [
        {"id": "10000000-0000-4000-8000-000000000002", "name": "Build", "position": 0, "category": "active"},
        {"id": "10000000-0000-4000-8000-000000000004", "name": "Check", "position": 1, "category": "active"},
        {"id": "10000000-0000-4000-8000-000000000005", "name": "Accepted", "position": 2, "category": "terminal"}
    ],
    "transitions": [
        {"id": "10000000-0000-4000-8000-000000000031", "action": "submit",
         "source_state_id": "10000000-0000-4000-8000-000000000002",
         "destination_state_id": "10000000-0000-4000-8000-000000000004",
         "actors": [{"kind": "agent"}]},
        {"id": "10000000-0000-4000-8000-000000000032", "action": "accept",
         "source_state_id": "10000000-0000-4000-8000-000000000004",
         "destination_state_id": "10000000-0000-4000-8000-000000000005",
         "actors": [{"kind": "external", "name": "tracer"}],
         "requirements": [{"kind": "file", "name": "proof"}]}
    ]
}"#,
    )
    .unwrap();
    let (_server, url) = f.server_with_workflow("", "127.0.0.1:0", Some(&path));
    select_fixture_definition(&url, &path);
    allow_fixed_pair(&url, "default", BUILD);
    route_wait_state(&url, CHECK);
    let issue = imported(&url, "ordinary decision");
    let (mut stream, assignment) = launch_fixture(&url);
    let run = assignment["run_id"].as_str().unwrap();
    let key = assignment["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    let route = format!("{url}/v1/runs/{run}");
    let post = |route: &str, key: &str, body: Value| {
        http()
            .post(route)
            .bearer_auth(key)
            .json(&body)
            .send()
            .unwrap()
    };
    let queued = imported(&url, "eligible next issue");
    assert_eq!(
        post(
            &format!("{route}/start"),
            key,
            json!({"execution_id":execution})
        )
        .status(),
        204
    );
    let claim = claim_fixture(&url, run, key, execution);
    let current = cli(&url, &["show", &issue]);
    assert_eq!(current["claim"]["id"], claim);
    let base = current["version"].as_i64().unwrap();
    let issue_action =
        |name: &str| format!("{url}/v1/integration/issues/{issue}/transition/{name}");
    assert_eq!(
        post(
            &issue_action("submit"),
            EXTERNAL,
            json!({"base_version":base,"workflow_revision":13})
        )
        .status(),
        409
    );
    let claim_action = format!("{url}/v1/agents/{run}/claims/{claim}/action");
    assert_eq!(
        post(
            &claim_action,
            key,
            json!({"execution_id":execution,"action":"complete","body":{"base_version":base,"workflow_revision":13}})
        )
        .status(),
        409
    );
    let submit = command()
        .env("SHUNT_API_KEY", key)
        .env("SHUNT_AGENT_RUN", run)
        .env("SHUNT_AGENT_EXECUTION", execution.to_string())
        .env("SHUNT_SERVER", &url)
        .args([
            "issue",
            "transition",
            &issue,
            "submit",
            "--base-version",
            &base.to_string(),
            "--workflow-revision",
            "13",
        ])
        .output()
        .unwrap();
    assert!(
        submit.status.success(),
        "{}",
        String::from_utf8_lossy(&submit.stderr)
    );
    let receipt: Value = serde_json::from_slice(&submit.stdout).unwrap();
    assert_eq!(receipt["state"], CHECK);
    let observed = actor_observation(&url, &issue);
    let mut changes = activity::stream(&format!("{url}/v1/issues/{issue}/activity?snapshot=true"));
    assert_eq!(
        frame(&mut changes)["issue"]["available_actions"],
        json!(["accept"])
    );
    drop(changes);
    let exit_entry = observed["state_entry_version"].as_i64().unwrap();
    assert_eq!(
        post(
            &claim_action,
            key,
            json!({"execution_id":execution,"action":"accept","body":{"base_version":exit_entry,"workflow_revision":13}})
        )
        .status(),
        409
    );
    let report = json!({"execution_id":execution,"report":{"process":{"status":"exited","code":0,"checkouts":[]}}});
    let finish = || {
        post(&format!("{route}/finish"), key, report.clone())
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap()
    };
    let receipt = finish();
    assert_eq!(receipt["outcome"], "progress");
    assert_eq!(finish(), receipt);
    let current = cli(&url, &["show", &issue]);
    assert_eq!(current["status"], "waiting");
    assert_eq!(agent_history(&url, run)["stop_pending"], true);
    let version = current["version"].as_i64().unwrap();
    let digest = hex::encode(ring::digest::digest(&ring::digest::SHA256, b"evidence"));
    let proof: Value = http()
        .post(format!("{url}/v1/issues/{issue}/artifacts"))
        .bearer_auth(USER)
        .query(&[
            ("name", "proof".to_owned()),
            ("base_version", version.to_string()),
            ("request_id", Uuid::new_v4().to_string()),
            ("sha256", digest),
        ])
        .body("evidence")
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let evidence = proof["version_id"].as_str().unwrap();
    assert_eq!(
        post(
            &issue_action("accept"),
            EXTERNAL,
            guarded(
                json!({"base_version":version,"evidence_versions":[evidence]}),
                &observed
            )
        )
        .status(),
        409
    );
    let current_observation = actor_observation(&url, &issue);
    let current_body =
        json!({"base_version":current_observation["version"],"evidence_versions":[evidence]});
    let mut stale_revision = current_observation.clone();
    stale_revision["workflow_revision"] = json!(12);
    assert_eq!(
        post(
            &issue_action("accept"),
            EXTERNAL,
            guarded(current_body, &stale_revision),
        )
        .status(),
        409
    );
    let missing_proof = post(
        &issue_action("accept"),
        EXTERNAL,
        guarded(
            json!({"base_version":current_observation["version"]}),
            &current_observation,
        ),
    );
    assert_eq!(missing_proof.status(), 409);
    assert!(missing_proof.json::<Value>().unwrap()["artifact_gates"].is_array());
    let accept = actor_take(
        &url,
        &issue,
        "accept",
        version + 1,
        &current_observation,
        &["--evidence-version", evidence],
    );
    assert!(
        accept.status.success(),
        "{}",
        String::from_utf8_lossy(&accept.stderr)
    );
    let done = cli(&url, &["show", &issue]);
    assert_eq!(done["workflow_state"], ACCEPTED);
    assert_eq!(done["transition_evidence"]["actor"], "external:tracer");
    assert_eq!(
        done["transition_evidence"]["artifacts"][0]["version_id"],
        evidence
    );
    assert_eq!(
        done["transition_evidence"]["from_entry_version"],
        exit_entry
    );
    assert!(cli(&url, &["show", &queued])["claim"].is_null());
    post(
        &format!("{route}/ownership"),
        RUNNER,
        json!({"execution_id":Uuid::new_v4(),"observation":"stopped"}),
    )
    .error_for_status()
    .unwrap();
    assert!(cli(&url, &["show", &queued])["claim"].is_null());
    post(
        &format!("{route}/ownership"),
        RUNNER,
        json!({"execution_id":execution,"observation":"stopped"}),
    )
    .error_for_status()
    .unwrap();
    let next = frame(&mut stream);
    let next: Value = super::declarations::register(&url, Uuid::new_v4(), &next)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let id = next["run_id"].as_str().unwrap();
    let key = next["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    post(
        &format!("{url}/v1/runs/{id}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    let claim = claim_fixture(&url, id, key, execution);
    assert_eq!(cli(&url, &["show", &queued])["claim"]["id"], claim);
}

pub(super) fn publish_gate_artifact(
    url: &str,
    id: &str,
    base: i64,
    name: &str,
    kind: &str,
    text: &str,
) -> String {
    let query = [
        ("name", name.to_string()),
        ("base_version", base.to_string()),
        ("request_id", Uuid::new_v4().to_string()),
    ];
    let digest = hex::encode(ring::digest::digest(&ring::digest::SHA256, text.as_bytes()));
    let request = if kind == "file" {
        http()
            .post(format!("{url}/v1/issues/{id}/artifacts"))
            .query(&[("sha256", &digest)])
            .body(text.to_owned())
    } else {
        http().post(format!("{url}/v1/issues/{id}/folders")).json(&json!({"files":[{"entry":{"path":"a","bytes":text.len(),"sha256":digest},"content_base64":base64::Engine::encode(&base64::engine::general_purpose::STANDARD,text)}]}))
    };
    let receipt: Value = request
        .bearer_auth(USER)
        .query(&query)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    receipt["version_id"].as_str().unwrap().to_owned()
}

#[test]
fn mixed_artifact_gates_require_the_exact_set_for_all_callers_and_survive_restore() {
    use super::blockers::issue_activity;
    use super::quarantine::{post, stop};

    let mut f = Fixture::new();
    let definition = f.root.path().join("mixed-gates.json");
    let mut graph: Value = serde_json::from_str(DEFINITION).unwrap();
    let both = json!([{"name":"trace","kind":"file"},{"name":"results","kind":"folder"}]);
    graph["states"][0]["category"] = json!("backlog");
    graph["states"].as_array_mut().unwrap().push(json!({
        "id":CHECK,"name":"Check","position":3,"category":"active"
    }));
    graph["transitions"][0]["actors"] = json!([{"kind":"user"}]);
    graph["transitions"][0]["requirements"] = both.clone();
    graph["transitions"][1]["destination_state_id"] = json!(CHECK);
    graph["transitions"][1]["requirements"] = both.clone();
    graph["transitions"].as_array_mut().unwrap().push(json!({
        "id":Uuid::new_v4(),"action":"accept","source_state_id":CHECK,"destination_state_id":SHIPPED,
        "actors":[{"kind":"external","name":"tracer"}],"requirements":both
    }));
    fs::write(&definition, graph.to_string()).unwrap();
    let (server, url) = f.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    select_fixture_definition(&url, &definition);
    allow_fixed_pair(&url, "default", BUILD);
    route_wait_state(&url, CHECK);
    let issue = imported(&url, "mixed gate trace");
    let owner_inspect = |url: &str| -> Value {
        http()
            .get(format!("{url}/v1/issues/{issue}/workflow"))
            .bearer_auth(USER)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    let show = |url: &str| cli(url, &["show", &issue]);
    let publish = |url: &str, name: &str, kind: &str, text: &str| {
        let version = show(url)["version"].as_i64().unwrap();
        publish_gate_artifact(url, &issue, version, name, kind, text)
    };
    let publish_both = |url: &str, file: &str, folder: &str| {
        [
            publish(url, "trace", "file", file),
            publish(url, "results", "folder", folder),
        ]
    };
    let statuses = |view: &Value, action: &str| -> Vec<Value> {
        view["artifact_gates"][action]
            .as_array()
            .unwrap()
            .iter()
            .map(|gate| gate["status"].clone())
            .collect()
    };
    assert_eq!(
        statuses(&owner_inspect(&url), "activate"),
        [json!("missing"), json!("missing")]
    );
    publish(&url, "trace", "folder", "wrong kind");
    assert_eq!(
        statuses(&owner_inspect(&url), "activate"),
        [json!("type_mismatch"), json!("missing")]
    );
    let first = publish_both(&url, "owner file", "owner folder");
    let before = owner_inspect(&url);
    let workflow_id = graph["id"].as_str().unwrap();
    let definition_route = |url: &str| format!("{url}/v1/workflows/{workflow_id}");
    let read_definition = |url: &str, revision: u32| -> Value {
        http()
            .get(definition_route(url))
            .bearer_auth(USER)
            .query(&[("revision", revision)])
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    let frozen_definition = read_definition(&url, 13);
    let activate_edge = frozen_definition["transitions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|edge| edge["action"] == "activate")
        .unwrap();
    assert_eq!(activate_edge["requirements"], both);
    let owner_action = |observation: &Value, ids: Value| {
        post(
            &format!("{url}/v1/issues/{issue}/workflow/activate"),
            USER,
            json!({
                "base_version":observation["version"], "workflow_revision":observation["workflow_revision"],
                "evidence_versions":ids
            }),
        )
    };
    assert_eq!(
        owner_action(&before, json!(vec![first[0].clone(); 17])).status(),
        422
    );
    let incomplete = owner_action(&before, json!([first[0]]));
    assert_eq!(incomplete.status(), 409);
    assert_eq!(
        incomplete.json::<Value>().unwrap()["artifact_gates"],
        before["artifact_gates"]["activate"]
    );
    assert_eq!(owner_inspect(&url), before);
    owner_action(&before, json!(first))
        .error_for_status()
        .unwrap();
    assert_eq!(show(&url)["transition_evidence"]["actor"], "user");

    let (stream, launch) = launch_fixture(&url);
    let run = launch["run_id"].as_str().unwrap();
    let key = launch["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    post(
        &format!("{url}/v1/runs/{run}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    let claim = claim_fixture(&url, run, key, execution);
    let claim_route = format!("{url}/v1/agents/{run}/claims/{claim}");
    let inspect_claim = || -> Value {
        http()
            .get(format!("{claim_route}/workflow"))
            .bearer_auth(key)
            .query(&[("execution_id", execution)])
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    assert_eq!(
        statuses(&inspect_claim(), "complete"),
        [json!("stale"), json!("stale")]
    );
    let second = publish_both(&url, "agent file", "agent folder");
    let ready = inspect_claim();
    let claim_body = json!({"execution_id":execution,"action":"complete","body":{
        "base_version":ready["version"],"workflow_revision":ready["workflow_revision"],
        "evidence_versions":second
    }});
    let mut stale = claim_body.clone();
    stale["body"]["workflow_revision"] = json!(12);
    assert_eq!(
        post(&format!("{claim_route}/action"), key, stale).status(),
        409
    );
    let ack = post(&format!("{claim_route}/action"), key, claim_body.clone())
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .unwrap();
    assert_eq!(
        post(&format!("{claim_route}/action"), key, claim_body)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        ack
    );
    assert_eq!(show(&url)["transition_evidence"]["actor"], run);
    assert_eq!(
        finish_agent(&url, run, key, execution, 0)["outcome"],
        "progress"
    );
    stop(&url, run, &execution.to_string());
    drop(stream);

    let before = actor_observation(&url, &issue);
    assert_eq!(
        statuses(&before, "accept"),
        [json!("stale"), json!("stale")]
    );
    let third = publish_both(&url, "saved file", "saved folder");
    let mut server = server;
    let shutdown = |server: &mut Process| {
        rustix::process::kill_process(
            rustix::process::Pid::from_child(&server.0),
            rustix::process::Signal::TERM,
        )
        .unwrap();
        assert!(server.wait_for_exit().success());
    };
    shutdown(&mut server);
    Connection::open(&f.db)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_second_pin BEFORE INSERT ON transition_evidence
         WHEN NEW.position=1 BEGIN SELECT RAISE(ABORT,'fixture'); END;",
        )
        .unwrap();
    let (mut server, url) = f.server("");
    let observed = actor_observation(&url, &issue);
    let action = |url: &str, observation: &Value, base: &Value, versions: Value| {
        post(
            &format!("{url}/v1/integration/issues/{issue}/transition/accept"),
            EXTERNAL,
            guarded(
                json!({"base_version":base,"evidence_versions":versions}),
                observation,
            ),
        )
    };
    assert_eq!(
        action(&url, &observed, &before["version"], json!(third)).status(),
        409
    );
    assert_ne!(observed["route_decision"], before["route_decision"]);
    let stale_evidence = action(&url, &observed, &observed["version"], json!(second));
    assert_eq!(stale_evidence.status(), 409);
    assert!(stale_evidence.json::<Value>().unwrap()["artifact_gates"].is_array());
    let duplicate = [third[0].clone(), third[0].clone()];
    assert_eq!(
        action(&url, &observed, &observed["version"], json!(duplicate)).status(),
        409
    );
    let old_history = show(&url)["transition_evidence"].clone();
    let old_events = issue_activity(&url, &issue, 0);
    assert_eq!(
        action(&url, &observed, &observed["version"], json!(third)).status(),
        500
    );
    assert_eq!(show(&url)["version"], observed["version"]);
    assert_eq!(show(&url)["transition_evidence"], old_history);
    assert_eq!(issue_activity(&url, &issue, 0), old_events);
    shutdown(&mut server);
    let db = Connection::open(&f.db).unwrap();
    let count: i64 = db
        .query_row("SELECT count(*) FROM transition_evidence", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 4);
    db.execute_batch("DROP TRIGGER fail_second_pin;").unwrap();
    drop(db);

    let (mut server, url) = f.server("");
    let observed = actor_observation(&url, &issue);
    let incomplete = actor_take(
        &url,
        &issue,
        "accept",
        observed["version"].as_i64().unwrap(),
        &observed,
        &["--evidence-version", &third[0]],
    );
    assert!(!incomplete.status.success());
    let diagnostic = String::from_utf8(incomplete.stderr).unwrap();
    assert!(diagnostic.contains("HTTP 409"), "{diagnostic}");
    assert!(
        diagnostic.contains(r#""status":"satisfied""#),
        "{diagnostic}"
    );
    assert!(diagnostic.contains(&third[1]), "{diagnostic}");

    let completed = actor_take(
        &url,
        &issue,
        "accept",
        observed["version"].as_i64().unwrap(),
        &observed,
        &[
            "--evidence-version",
            &third[0],
            "--evidence-version",
            &third[1],
        ],
    );
    assert!(
        completed.status.success(),
        "{}",
        String::from_utf8_lossy(&completed.stderr)
    );
    let pins = show(&url)["transition_evidence"].clone();
    assert_eq!(pins["actor"], "external:tracer");
    assert_eq!(
        pins["artifacts"],
        json!([
            {"name":"trace","kind":"file","content_type":null,"version_id":third[0]},
            {"name":"results","kind":"folder","content_type":null,"version_id":third[1]}
        ])
    );
    let later = publish_both(&url, "replacement file", "replacement folder");
    let other = imported(&url, "unrelated evidence");
    let foreign = publish_gate_artifact(&url, &other, 1, "results", "folder", "foreign");
    let mut edited = frozen_definition.clone();
    let transition = edited["transitions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|edge| edge["action"] == "accept")
        .unwrap();
    transition["requirements"] = json!([{"kind":"folder","name":"replacement"}]);
    let edited: Value = http()
        .put(definition_route(&url))
        .bearer_auth(USER)
        .json(&edited)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert!(edited["revision"].as_u64().unwrap() > 13);
    assert_eq!(read_definition(&url, 13), frozen_definition);
    assert_eq!(show(&url)["transition_evidence"], pins);
    shutdown(&mut server);
    let bundle = f.root.path().join("mixed-bundle");
    let restored = f.root.path().join("mixed-restored");
    backup("create", &[&f.db, &bundle]);
    backup("verify", &[&bundle]);
    backup("restore", &[&bundle, &restored]);
    let image = bundle.join("shunt.sqlite");
    let manifest = bundle.join("manifest.json");
    let original = fs::read(&image).unwrap();
    let mut metadata: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    let rejected = f.root.path().join("must-not-restore");
    for (sql, id) in [
        (
            "DELETE FROM transition_evidence WHERE sequence=(SELECT max(sequence) FROM transition_evidence) AND position=1 AND issue=?1",
            issue.as_str(),
        ),
        (
            "INSERT INTO transition_evidence SELECT sequence,2,issue,file_id,folder_id FROM transition_evidence WHERE sequence=(SELECT max(sequence) FROM transition_evidence) AND position=1 AND issue=?1",
            issue.as_str(),
        ),
        (
            "UPDATE transition_evidence SET folder_id=?1 WHERE sequence=(SELECT max(sequence) FROM transition_evidence) AND position=1",
            later[1].as_str(),
        ),
        (
            "UPDATE transition_evidence SET folder_id=?1 WHERE sequence=(SELECT max(sequence) FROM transition_evidence) AND position=1",
            foreign.as_str(),
        ),
    ] {
        fs::write(&image, &original).unwrap();
        assert_eq!(
            Connection::open(&image)
                .unwrap()
                .execute(sql, [id])
                .unwrap(),
            1
        );
        let changed = fs::read(&image).unwrap();
        metadata["bytes"] = json!(changed.len());
        metadata["sha256"] = json!(hex::encode(ring::digest::digest(
            &ring::digest::SHA256,
            &changed
        )));
        fs::write(&manifest, serde_json::to_vec(&metadata).unwrap()).unwrap();
        for (op, args) in [
            ("verify", vec![&bundle]),
            ("restore", vec![&bundle, &rejected]),
        ] {
            let output = command().args(["backup", op]).args(args).output().unwrap();
            assert!(!output.status.success());
            assert!(
                String::from_utf8_lossy(&output.stderr)
                    .contains("inconsistent configured action evidence")
            );
        }
        assert!(!rejected.exists());
    }
    f.db = restored.join("shunt.sqlite");
    let (_server, url) = f.server("");
    assert_eq!(show(&url)["transition_evidence"], pins);
    let read = |path: &str| {
        http()
            .get(format!("{url}/v1/issues/{issue}/{path}"))
            .bearer_auth(USER)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
    };
    assert_eq!(
        read(&format!("artifacts/{}", third[0])).bytes().unwrap(),
        "saved file"
    );
    let folder = read(&format!("folders/{}/member?path=a", third[1]))
        .bytes()
        .unwrap();
    assert_eq!(folder, "saved folder");
    let hold: Value = http()
        .get(format!("{url}/v1/restore"))
        .bearer_auth(USER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert!(hold["restore_id"].is_string());
}

#[test]
fn backup_rejects_gated_transition_beyond_current_issue_version() {
    let f = Fixture::new();
    let definition = f.root.path().join("gate-cutoff.json");
    let mut graph: Value = serde_json::from_str(DEFINITION).unwrap();
    graph["transitions"][0]["requirements"] = json!([{"kind":"file","name":"assessment"}]);
    fs::write(&definition, graph.to_string()).unwrap();
    let (mut server, url) = f.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    select_fixture_definition(&url, &definition);
    route_wait_state(&url, INTAKE);
    let issue = imported(&url, "gated cutoff");
    let evidence = publish_gate_artifact(&url, &issue, 1, "assessment", "file", "saved");
    let observation = actor_observation(&url, &issue);
    let output = actor_take(
        &url,
        &issue,
        "activate",
        2,
        &observation,
        &["--evidence-version", &evidence],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let snapshot = cli(&url, &["show", &issue]);
    assert_eq!(snapshot["version"], 3);
    assert_eq!(
        snapshot["transition_evidence"]["artifacts"][0]["version_id"],
        evidence
    );
    rustix::process::kill_process(
        rustix::process::Pid::from_child(&server.0),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(server.wait_for_exit().success());

    let bundle = f.root.path().join("cutoff-bundle");
    let control = f.root.path().join("control");
    let rejected = f.root.path().join("rejected");
    backup("create", &[&f.db, &bundle]);
    backup("verify", &[&bundle]);
    backup("restore", &[&bundle, &control]);
    let source = fs::read(&f.db).unwrap();
    let image = bundle.join("shunt.sqlite");
    let manifest = bundle.join("manifest.json");
    assert_eq!(
        Connection::open(&image)
            .unwrap()
            .execute(
                "UPDATE activity SET issue_version=4
                 WHERE issue_id=? AND issue_version=3 AND kind='issue_transitioned'",
                [&issue],
            )
            .unwrap(),
        1
    );
    let changed = fs::read(&image).unwrap();
    let mut metadata: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    metadata["bytes"] = json!(changed.len());
    metadata["sha256"] = json!(hex::encode(ring::digest::digest(
        &ring::digest::SHA256,
        &changed
    )));
    let manifest_bytes = serde_json::to_vec(&metadata).unwrap();
    fs::write(&manifest, &manifest_bytes).unwrap();

    let outputs = [
        command()
            .args(["backup", "verify"])
            .arg(&bundle)
            .output()
            .unwrap(),
        command()
            .args(["backup", "restore"])
            .args([&bundle, &rejected])
            .output()
            .unwrap(),
    ];
    assert!(
        outputs.iter().all(|out| !out.status.success()),
        "verify and restore must reject a future cutoff: {:?}",
        outputs.each_ref().map(|out| out.status)
    );
    for output in outputs {
        assert!(output.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("inconsistent configured action evidence"),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert!(!rejected.exists());
    assert_eq!(fs::read(&f.db).unwrap(), source);
    assert_eq!(fs::read(&image).unwrap(), changed);
    assert_eq!(fs::read(&manifest).unwrap(), manifest_bytes);
}
