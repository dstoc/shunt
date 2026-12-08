use super::declarations::claim_fixture;
use super::*;

const INTAKE: &str = "10000000-0000-4000-8000-000000000001";
const BUILD: &str = "10000000-0000-4000-8000-000000000002";
const SHIPPED: &str = "10000000-0000-4000-8000-000000000003";
const CHECK: &str = "10000000-0000-4000-8000-000000000004";
const ACCEPTED: &str = "10000000-0000-4000-8000-000000000005";

pub(super) const DEFINITION: &str = r#"{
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

fn guarded(mut body: Value, observation: &Value) -> Value {
    body["workflow_revision"] = observation["workflow_revision"].clone();
    body
}

fn actor_take(
    instance: &deployment::NamedInstance,
    actor: &str,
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
        .env("SHUNT_API_KEY", actor)
        .env("SHUNT_SERVER", &instance.origin)
        .args(["--project", "work/default", "issue"])
        .args(args)
        .output()
        .unwrap()
}

fn finish_agent(url: &str, run: &str, key: &str, execution: Uuid, code: i32) -> Value {
    super::quarantine::post(
        &format!("{url}/v1/runs/{run}/finish"),
        key, json!({"execution_id":execution,"report":{"process":{"status":"exited","code":code,"checkouts":[]}}}),
    ).error_for_status().unwrap().json().unwrap()
}

fn named_routing(instance: &deployment::NamedInstance, state: &str) {
    instance.set_policy(
        2,
        &format!(
            r#"package shunt.routing
        destination := {{"kind":"external_actor","actor":"tracer"}} if input.state.id == "{state}"
        destination := {{"kind":"agent","pairs":[{{"model":"local-command","effort":"fixed"}}]}} if input.state.id != "{state}""#
        ),
    );
}

fn create_named(instance: &deployment::NamedInstance, title: &str) -> String {
    instance.issue(&["create", "--title", title])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn issue_path(url: &str, id: &str) -> String {
    format!("{url}/v1/projects/default/issues/{id}")
}

pub(super) fn publish_named(
    instance: &deployment::NamedInstance,
    id: &str,
    base: i64,
    name: &str,
    kind: &str,
    text: &str,
) -> String {
    publish_at(
        &issue_path(&instance.url, id),
        &instance.owner,
        base,
        name,
        kind,
        text,
    )
}

pub(super) fn named_actor(instance: &deployment::NamedInstance, root: &Path) -> String {
    let (_, key) = integration_key::register_actor_with(
        instance.instance_cli(),
        &instance.url,
        &instance.owner,
        "tracer",
        &root.join("integration.key"),
    );
    integration_key::grant_actor_projects_with(
        &instance.url,
        &instance.owner,
        "tracer",
        &["default"],
    );
    key
}

pub(super) fn named_observation(
    instance: &deployment::NamedInstance,
    actor: &str,
    issue: &str,
) -> Value {
    let mut observation = Value::Null;
    let path = format!(
        "{}/v1/integration/projects/default/issues/{issue}/workflow",
        instance.url
    );
    wait_until(|| {
        let response = http().get(&path).bearer_auth(actor).send().unwrap();
        if response.status() == 403 {
            return false;
        }
        observation = response.error_for_status().unwrap().json().unwrap();
        observation["route_decision"].is_string()
    });
    observation
}

fn agent_scope(workflow: &str) -> String {
    format!("work/default/{workflow}/{BUILD}")
}

fn activation_declaration(workflow: &str) -> Value {
    use shunt::runner_declaration::Declaration;
    serde_json::to_value(
        Declaration::local_command()
            .with_enabled_agents(Some(vec![agent_scope(workflow).parse().unwrap()])),
    )
    .unwrap()
}

fn configure_build(instance: &deployment::NamedInstance) {
    http()
        .put(format!(
            "{}/v1/projects/default/states/{BUILD}/agent-pairs",
            instance.url
        ))
        .bearer_auth(&instance.owner)
        .json(&json!({"base_revision":0,"pairs":[shunt::protocol::FIXED_CHOICE]}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
}

fn scoped_availability(
    instance: &deployment::NamedInstance,
    workflow: &str,
    deadline: Duration,
) -> BufReader<reqwest::blocking::Response> {
    BufReader::new(
        declarations::connect_work(
            &instance.origin,
            RUNNER,
            &activation_declaration(workflow),
            deadline,
        )
        .error_for_status()
        .unwrap(),
    )
}

#[test]
fn local_command_decomposes_then_owner_activates_and_actor_accepts() {
    const ACCEPTANCE: &str = "10000000-0000-4000-8000-000000000006";
    let root = tempfile::tempdir().unwrap();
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
    let (_server, instance) = deployment::NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let graph = instance.install_default_workflow(graph);
    let workflow = graph["id"].as_str().unwrap();
    let actor = named_actor(&instance, root.path());
    let url = &instance.url;
    let origin = &instance.origin;
    let owner = &instance.owner;
    configure_build(&instance);
    instance.set_policy(2,
        &format!(
            r#"package shunt.routing
            destination := {{"kind":"agent","pairs":[{{"model":"local-command","effort":"fixed"}}]}} if input.state.id == "{BUILD}"
            destination := {{"kind":"external_actor","actor":"tracer"}} if input.state.id != "{BUILD}""#
        ),
    );
    let parent = instance.issue(&["create", "--title", "decompose"]);
    let parent = parent["issue_id"].as_str().unwrap();
    super::quarantine::post(
        &format!("{url}/v1/projects/default/issues/{parent}/transition/start-parent"),
        owner,
        json!({"base_version":1,"workflow_revision":graph["revision"]}),
    )
    .error_for_status()
    .unwrap();
    let marker = root.path().join("handoff");
    let runner = Process(runner_command(origin)
        .args(["--enable-agent", "work/default"])
        .args(["--", "/bin/sh", "-ec",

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
        "fixture"])
        .args([marker.as_path(), Path::new(parent)]).spawn().unwrap());
    wait_until(|| marker.exists());
    let ids = fs::read_to_string(marker).unwrap();
    let mut ids = ids.lines();
    let run = ids.next().unwrap();
    let child = ids.next().unwrap();
    wait_until(|| {
        let history = instance.history(run);
        history["settlement"]["outcome"] == "progress" && history["stop_pending"] == false
    });
    let history = instance.history(run);
    assert_eq!(history["claims"][0]["issue_id"], parent);
    assert_eq!(history["claims"][0]["outcome"], "handed_off");
    assert_eq!(
        history["claims"][0]["handoff"]["blockers"][0]["issue_id"],
        child
    );
    drop(runner);

    let show = |issue: &str| instance.issue(&["show", issue]);
    assert_eq!(show(parent)["status"], "blocked");
    assert_eq!(show(child)["status"], "quarantined");
    super::quarantine::post(
        &format!("{url}/v1/projects/default/issues/{child}/review"),
        owner,
        json!({"decision":"approve","base_version":1}),
    )
    .error_for_status()
    .unwrap();
    let backlog = show(child);
    assert_eq!(backlog["workflow_state"], INTAKE);
    assert_eq!(backlog["status"], "backlog");
    assert!(backlog["claim"].is_null());
    blockers::assert_no_offer(scoped_availability(
        &instance,
        workflow,
        Duration::from_millis(250),
    ));
    let mut watch = sse_stream(&format!("{url}/v1/projects/default/activity"), &actor, WAIT);
    assert_eq!(frame(&mut watch)["issues"], json!([]));
    super::quarantine::post(
        &format!("{url}/v1/projects/default/issues/{child}/transition/activate"),
        owner,
        json!({"base_version":backlog["version"],"workflow_revision":backlog["workflow_revision"]}),
    )
    .error_for_status()
    .unwrap();
    drop(watch);

    let file = root.path().join("assessment.txt");
    let reference = format!("work/default/{}", backlog["number"]);
    let publish = |text: &str| {
        fs::write(&file, text).unwrap();
        deployment::success(instance.cli().args([
            "artifact",
            "attach",
            &reference,
            "assessment",
            "--file",
            file.to_str().unwrap(),
            "--base-version",
            &show(child)["version"].to_string(),
        ]))["version_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let take = |action, evidence: &str| {
        let observed = named_observation(&instance, &actor, child);
        command()
            .env("SHUNT_API_KEY", &actor)
            .env("SHUNT_SERVER", origin)
            .args([
                "issue",
                "transition",
                &reference,
                action,
                "--base-version",
                &observed["version"].to_string(),
                "--workflow-revision",
                &observed["workflow_revision"].to_string(),
                "--evidence-version",
                evidence,
            ])
            .output()
            .unwrap()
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
    assert_eq!(show(parent)["status"], "blocked");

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
    let unblocked = show(parent);
    assert_eq!(unblocked["blockers"][0]["issue_id"], child);
    assert_eq!(unblocked["blockers"][0]["complete"], true);
    let mut available = scoped_availability(&instance, workflow, WAIT);
    let offer = frame(&mut available);
    assert_eq!(offer["project_id"], "default");
    assert_eq!(offer["state"], BUILD);
}

#[test]
fn only_explicit_activation_routes_the_pinned_entry_and_survives_restore() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = deployment::NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let starter = instance.default_scope();
    let graph = instance.install_default_workflow(serde_json::from_str(DEFINITION).unwrap());
    let workflow = graph["id"].as_str().unwrap();
    configure_build(&instance);
    let actor = named_actor(&instance, root.path());
    let url = &instance.url;
    let origin = &instance.origin;
    let owner = &instance.owner;
    instance.set_policy(
        2,
        &format!(
            r#"package shunt.routing
        destination := {{"kind":"external_actor","actor":"tracer"}} if input.state.id == "{INTAKE}"
        destination := {{"kind":"agent","pairs":[{{"model":"local-command","effort":"fixed"}}]}} if input.state.id != "{INTAKE}""#
        ),
    );
    let issue = instance.issue(&["create", "--title", "wait for assessment"])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    select_fixture_workflow_as(url, owner, "default", &starter.workflow);
    let dependent = instance.issue(&[
        "create",
        "--title",
        "after completion",
        "--blocked-by",
        &issue,
    ]);
    let dependent = dependent["issue_id"].as_str().unwrap();
    let before = instance.issue(&["show", dependent]);
    let marker = root.path().join("agent-run");
    let gate = root.path().join("release");
    let runner = Process(runner_command(origin)
        .args(["--enable-agent", "work/default"])
        .args(["--", "/bin/sh", "-ec",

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
        "fixture"])
        .args([marker.as_path(), gate.as_path(), Path::new(&issue)])
        .spawn().unwrap());
    // A younger eligible issue traverses the runner while intake is still routed to the actor.
    let control = instance.issue(&["create", "--title", "prove runner capacity"]);
    select_fixture_workflow_as(url, owner, "default", workflow);
    let recorded = |suffix| {
        let path = marker.with_extension(suffix);
        wait_until(|| path.exists());
        fs::read_to_string(path).unwrap().trim().to_owned()
    };
    let control_run = recorded("control");
    wait_until(|| instance.history(&control_run)["stop_pending"] == false);
    assert_eq!(
        instance.history(&control_run)["claims"][0]["issue_id"],
        control["issue_id"]
    );
    let initial = instance.issue(&["show", &issue]);
    assert_eq!(initial["status"], "waiting");
    assert!(initial["claim"].is_null());
    let observed = named_observation(&instance, &actor, &issue);
    let route = format!("{url}/v1/projects/default/issues/{issue}/activity");
    let mut stream = sse_stream(
        &format!("{route}?state={INTAKE}&snapshot=true&kind=log_appended"),
        owner,
        WAIT,
    );
    let snapshot = frame(&mut stream);
    assert_eq!(observed["available_actions"], json!(["activate"]));
    assert_eq!(snapshot["issue"]["available_actions"], json!([]));
    assert_eq!(snapshot["issue"]["version"], observed["version"]);
    let base = snapshot["issue"]["version"].as_i64().unwrap();
    let barrier = std::sync::Barrier::new(2);
    let results = thread::scope(|scope| {
        let call = || {
            barrier.wait();
            command()
                .env("SHUNT_API_KEY", &actor)
                .env("SHUNT_SERVER", origin)
                .args([
                    "issue",
                    "transition",
                    "work/default/1",
                    "activate",
                    "--base-version",
                    &base.to_string(),
                    "--workflow-revision",
                    &observed["workflow_revision"].to_string(),
                ])
                .output()
                .unwrap()
        };
        let first = scope.spawn(call);
        [call(), first.join().unwrap()]
    });
    assert_eq!(results.iter().filter(|r| r.status.success()).count(), 1);
    let rejected = results.iter().find(|r| !r.status.success()).unwrap();
    let diagnostic = String::from_utf8_lossy(&rejected.stderr);
    assert!(
        diagnostic.contains("HTTP 409") || diagnostic.contains("HTTP 403"),
        "{diagnostic}"
    );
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
    let mut replay = sse_stream(
        &format!(
            "{route}?state={BUILD}&kind=run_finished&after={}",
            snapshot["high_water"]
        ),
        owner,
        WAIT,
    );
    assert_eq!(frame(&mut replay)["type"], "opened");
    let entered = frame(&mut replay);
    assert_eq!(entered["type"], "replay");
    assert_eq!(entered["event"]["membership"], "entered");
    assert_eq!(entered["event"]["sequence"], change["sequence"]);
    drop(replay);
    let imported_run = recorded("imported");
    instance.set_policy(
        3,
        "package shunt.routing\ndestination := {\"kind\":\"external_actor\",\"actor\":\"tracer\"}",
    );
    fs::write(&gate, "").unwrap();
    wait_until(|| instance.history(&imported_run)["stop_pending"] == false);
    let mut settled = instance.issue(&["show", &issue]);
    assert_eq!(settled["pickup_hold_reason"], Value::Null);
    let history = instance.history(&imported_run);
    assert_eq!(history["state"], BUILD);
    assert_eq!(settled["workflow_revision"], graph["revision"]);
    assert_eq!(history["claims"][0]["state_entry"], base + 1);
    assert_eq!(history["claims"][0]["issue_id"], issue);
    assert_eq!(history["settlement"]["outcome"], "stalled");
    assert_eq!(instance.issue(&["show", dependent]), before);
    drop(runner);
    restore::stop_server(server);
    let restored = root.path().join("restored");
    instance.restore_copy(&root.path().join("bundle"), &restored);
    let (_server, instance) = deployment::NamedInstance::open(restored, "work", instance.owner);
    settled["pickup_hold_reason"] = json!("restore_hold");
    assert_eq!(instance.issue(&["show", &issue]), settled);
    assert_eq!(instance.history(&imported_run), history);
    let fresh = instance.issue(&["create", "--title", "use restored revision"]);
    let fresh = fresh["issue_id"].as_str().unwrap();
    assert_eq!(instance.issue(&["show", fresh])["workflow_state"], INTAKE);
}

#[test]
fn only_an_admitted_run_completes_imported_work_and_releases_its_dependents() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = deployment::NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let graph = instance.install_default_workflow(serde_json::from_str(DEFINITION).unwrap());
    let workflow = graph["id"].as_str().unwrap();
    let actor = named_actor(&instance, root.path());
    let url = &instance.url;
    let origin = &instance.origin;
    let owner_key = &instance.owner;
    instance.set_policy(
        2,
        &format!(
            r#"package shunt.routing
        destination := {{"kind":"external_actor","actor":"tracer"}} if input.state.id == "{INTAKE}"
        destination := {{"kind":"agent","pairs":[{{"model":"local-command","effort":"fixed"}}]}} if input.state.id != "{INTAKE}""#
        ),
    );
    let issue = instance.issue(&["create", "--title", "wait"])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let dep = instance.issue(&["create", "--title", "dependent", "--blocked-by", &issue]);
    let dep = dep["issue_id"].as_str().unwrap();
    let path = format!("{url}/v1/integration/projects/default/issues/{issue}/transition");
    let base = instance.issue(&["show", &issue])["version"]
        .as_i64()
        .unwrap();
    let post = |path: &str, key: &str, body: Value| {
        http()
            .post(path)
            .bearer_auth(key)
            .json(&body)
            .send()
            .unwrap()
    };
    let observed = named_observation(&instance, &actor, &issue);
    for key in [owner_key.as_str(), RUNNER] {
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
            &actor,
            guarded(json!({"base_version":base-1}), &observed)
        )
        .status(),
        409
    );
    assert_eq!(
        post(
            &format!("{path}/activate"),
            &actor,
            guarded(json!({"base_version":base}), &observed)
        )
        .status(),
        200
    );
    let (assignment_stream, a) = quarantine::register_scope(&instance, "default", workflow, BUILD);
    let run = a["run_id"].as_str().unwrap();
    let key = a["run_key"].as_str().unwrap();
    let owner = Uuid::new_v4();
    let run_url = format!("{origin}/v1/runs/{run}");
    post(
        &format!("{run_url}/start"),
        key,
        json!({"execution_id":owner}),
    )
    .error_for_status()
    .unwrap();
    let claim = claim_fixture(origin, run, key, owner);
    let before = instance.issue(&["show", &issue]);
    assert_eq!(before["claim"]["id"], claim);
    let version = before["version"].as_i64().unwrap();
    let body = json!({"base_version":version});
    assert_eq!(
        post(
            &format!("{path}/complete"),
            &actor,
            guarded(body.clone(), &observed)
        )
        .status(),
        403
    );
    let complete_url = format!("{origin}/v1/agents/{run}/claims/{claim}/action");
    let report = json!({"execution_id":owner,"action":"complete","body":{"base_version":version,"workflow_revision":before["workflow_revision"]}});
    let mut wrong = report.clone();
    wrong["execution_id"] = json!(Uuid::new_v4());
    assert_eq!(post(&complete_url, key, wrong).status(), 403);
    assert_eq!(instance.issue(&["show", &issue]), before);
    let terminal: Value = post(&complete_url, key, report.clone())
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(terminal["state"], SHIPPED);
    assert!(instance.issue(&["show", &issue])["claim"].is_null());
    drop(assignment_stream);
    restore::stop_server(server);
    let (server, instance) = instance.reopen_on_same_origin();
    let stream = scoped_availability(&instance, workflow, WAIT);
    post(
        &format!("{run_url}/ownership"),
        RUNNER,
        json!({"execution_id":owner,"observation":"live"}),
    )
    .error_for_status()
    .unwrap();
    let replay: Value = post(&complete_url, key, report.clone())
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(replay, terminal);
    let mut changed = report;
    changed["body"]["base_version"] = json!(version + 1);
    assert_eq!(post(&complete_url, key, changed).status(), 409);
    let after_retry = instance.issue(&["show", &issue]);
    assert_eq!(after_retry["version"], terminal["version"]);
    assert_eq!(after_retry["workflow_state"], SHIPPED);
    assert_eq!(
        instance.issue(&["show", dep])["blockers"][0]["complete"],
        true
    );
    let receipt = finish_agent(&instance.origin, run, key, owner, 7);
    assert_eq!(receipt["outcome"], "progress");
    drop(stream);
    restore::stop_server(server);
    let db = Connection::open(instance.database()).unwrap();
    let effects:Vec<String>=db.prepare("SELECT a.action FROM activity_related r JOIN activity a USING(sequence) WHERE r.issue_id=? AND r.kind='blocker_completed'").unwrap().query_map([dep],|r|r.get(0)).unwrap().collect::<Result<_,_>>().unwrap();
    assert_eq!(effects, ["complete"]);
}

#[test]
fn imported_work_resumes_after_rejection_and_preserves_history_through_restore() {
    use super::blockers::{issue_activity_at, set};
    use super::quarantine::{post, proposal_command, stop};
    use reqwest::Method;
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = deployment::NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let graph = instance.install_default_workflow(serde_json::from_str(DEFINITION).unwrap());
    let workflow = graph["id"].as_str().unwrap();
    let actor = named_actor(&instance, root.path());
    let url = &instance.url;
    let origin = &instance.origin;
    let owner_key = &instance.owner;
    instance.set_policy(
        2,
        &format!(
            r#"package shunt.routing
        destination := {{"kind":"external_actor","actor":"tracer"}} if input.state.id == "{INTAKE}"
        destination := {{"kind":"agent","pairs":[{{"model":"local-command","effort":"fixed"}}]}} if input.state.id != "{INTAKE}""#
        ),
    );
    let create = |title: &str| {
        instance.issue(&["create", "--title", title])["issue_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let parent = create("activated parent");
    let wait = create("waiting for assessment");
    let observed = named_observation(&instance, &actor, &parent);
    post(
        &format!("{url}/v1/integration/projects/default/issues/{parent}/transition/activate"),
        &actor,
        guarded(json!({"base_version":1}), &observed),
    )
    .error_for_status()
    .unwrap();
    configure_build(&instance);
    let launch = |instance: &deployment::NamedInstance| {
        let mut stream = scoped_availability(instance, workflow, WAIT);
        let offer = frame(&mut stream);
        let assignment: Value = declarations::register(&instance.origin, Uuid::new_v4(), &offer)
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        (stream, assignment)
    };
    let (stream, a) = launch(&instance);
    let run = a["run_id"].as_str().unwrap();
    let key = a["run_key"].as_str().unwrap();
    let owner = Uuid::new_v4().to_string();
    let route = format!("{origin}/v1/runs/{run}");
    post(
        &format!("{route}/start"),
        key,
        json!({"execution_id":owner}),
    )
    .error_for_status()
    .unwrap();
    let claim = claim_fixture(origin, run, key, Uuid::parse_str(&owner).unwrap());
    assert_eq!(instance.issue(&["show", &parent])["claim"]["id"], claim);
    let output = proposal_command(origin, key, run, &owner)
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
    assert!(set(url, Method::PUT, &wait, child, owner_key).is_success());
    assert_eq!(instance.issue(&["show", &wait])["status"], "blocked");
    let base = command()
        .env("SHUNT_API_KEY", key)
        .env("SHUNT_AGENT_RUN", run)
        .env("SHUNT_AGENT_EXECUTION", &owner)
        .env("SHUNT_SERVER", origin)
        .args(["issue", "actions", &parent])
        .output()
        .unwrap();
    assert!(
        base.status.success(),
        "{}",
        String::from_utf8_lossy(&base.stderr)
    );
    let base = serde_json::from_slice::<Value>(&base.stdout).unwrap()["version"].to_string();
    let confirmed = super::quarantine::handoff_cli(origin, key, run, &owner, &parent, &base);
    let ver = instance.issue(&["show", child])["version"].to_string();
    let reject = command()
        .env("SHUNT_API_KEY", owner_key)
        .env("SHUNT_SERVER", origin)
        .env("SHUNT_PROJECT", "work/default")
        .args(["issue", "reject", child, "--base-version", &ver])
        .output()
        .unwrap();
    assert!(reject.status.success());
    let rejected = instance.issue(&["show", child]);
    assert_eq!(rejected["status"], "rejected");
    assert_eq!(rejected["workflow_revision"], graph["revision"]);
    assert!(rejected["workflow_state"].is_null());
    let rejected_event = issue_activity_at(
        &format!("{url}/v1/projects/default/issues/{child}/activity"),
        0,
        owner_key,
    )
    .into_iter()
    .find(|event| event["kind"] == "proposal_rejected")
    .unwrap();
    let related = issue_activity_at(
        &format!("{url}/v1/projects/default/issues/{wait}/activity"),
        0,
        owner_key,
    )
    .into_iter()
    .find(|event| event["sequence"] == rejected_event["sequence"])
    .unwrap();
    assert_eq!(related["kind"], "blocker_resolution_changed");
    assert_eq!(related["workflow_state"], INTAKE);
    let observation = named_observation(&instance, &actor, &wait);
    assert_eq!(observation["version"], related["issue_version"]);
    let waiting = instance.issue(&["show", &wait]);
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
    stop(origin, run, &owner);
    let history = instance.issue(&["show", &parent, "--run", run]);
    assert_eq!(history["run"]["claims"][0]["handoff"], confirmed);
    assert_eq!(history["run"]["settlement"]["outcome"], "progress");
    assert_eq!(history["run"]["workflow_revision"], graph["revision"]);
    drop(stream);
    let (next_stream, next) = launch(&instance);
    assert!(set(url, Method::PUT, &parent, &wait, owner_key).is_success());
    let next_id = next["run_id"].as_str().unwrap();
    let execution = Uuid::new_v4();
    let next_key = next["run_key"].as_str().unwrap();
    let denied = post(
        &format!("{origin}/v1/runs/{next_id}/start"),
        next_key,
        json!({"execution_id":execution}),
    );
    assert_eq!(denied.status(), 503);
    assert_eq!(
        http()
            .get(format!("{origin}/v1/agents/{next_id}/queue"))
            .query(&[("execution_id", execution)])
            .bearer_auth(next_key)
            .send()
            .unwrap()
            .status(),
        403,
    );
    let mut fenced = instance.issue(&["show", &parent]);
    assert_eq!(fenced["status"], "blocked");
    assert_eq!(fenced["pickup_hold_reason"], Value::Null);
    assert!(fenced["claim"].is_null());
    assert_eq!(
        fenced["state_entry_version"],
        history["run"]["claims"][0]["state_entry"]
    );
    post(
        &format!("{url}/v1/agents/{next_id}/cancel"),
        owner_key,
        Value::Null,
    )
    .error_for_status()
    .unwrap();
    drop(next_stream);
    restore::stop_server(server);
    let restored = root.path().join("restored");
    instance.restore_copy(&root.path().join("bundle"), &restored);
    let (_server, instance) = deployment::NamedInstance::open(restored, "work", instance.owner);
    let url = &instance.url;
    let origin = &instance.origin;
    let owner_key = &instance.owner;
    assert_eq!(instance.issue(&["show", child]), rejected);
    assert_eq!(instance.issue(&["show", &parent, "--run", run]), history);
    fenced["pickup_hold_reason"] = json!("restore_hold");
    assert_eq!(instance.issue(&["show", &parent]), fenced);
    assert!(set(url, Method::DELETE, &parent, &wait, owner_key).is_success());
    let hold: Value = http()
        .get(format!("{url}/v1/restore"))
        .bearer_auth(owner_key)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    deployment::success(instance.instance_cli().args([
        "restore",
        "activate",
        hold["restore_id"].as_str().unwrap(),
        "--original-fenced",
    ]));
    let (_fresh_stream, fresh) = launch(&instance);
    let key = fresh["run_key"].as_str().unwrap();
    let route = format!("{origin}/v1/runs/{}", fresh["run_id"].as_str().unwrap());
    let fresh_owner = Uuid::new_v4();
    post(
        &format!("{route}/start"),
        key,
        json!({"execution_id":fresh_owner}),
    )
    .error_for_status()
    .unwrap();
    let id = fresh["run_id"].as_str().unwrap();
    let claim = claim_fixture(origin, id, key, fresh_owner);
    let base = instance.issue(&["show", &parent])["version"].clone();
    let terminal: Value = post(
        &format!("{origin}/v1/agents/{id}/claims/{claim}/action"),
        key,
        json!({"execution_id":fresh_owner,"action":"complete","body":{"base_version":base,"workflow_revision":graph["revision"]}}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    assert_eq!(terminal["state"], SHIPPED);
}

fn refused_start(command: &mut Command) -> String {
    let failed = command.output().unwrap();
    assert!(
        !failed.status.success() && failed.stdout.is_empty(),
        "{failed:?}"
    );
    String::from_utf8(failed.stderr).unwrap()
}

#[test]
fn rejected_startup_cannot_begin_recovery_or_replace_a_pinned_definition() {
    const NEXT_INTAKE: &str = "10000000-0000-4000-8000-000000000101";
    const NEXT_BUILD: &str = "10000000-0000-4000-8000-000000000102";
    const NEXT_SHIPPED: &str = "10000000-0000-4000-8000-000000000103";
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = deployment::NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let graph = instance.install_default_workflow(serde_json::from_str(DEFINITION).unwrap());
    let workflow = graph["id"].as_str().unwrap();
    let actor = named_actor(&instance, root.path());
    let database = instance.database();
    let url = &instance.url;
    let origin = &instance.origin;
    let activate = |instance: &deployment::NamedInstance, id: &str| {
        let observed = named_observation(instance, &actor, id);
        quarantine::post(
            &format!(
                "{}/v1/integration/projects/default/issues/{id}/transition/activate",
                instance.url
            ),
            &actor,
            guarded(json!({"base_version":1}), &observed),
        )
    };
    instance.set_policy(
        2,
        &format!(
            r#"package shunt.routing
        intake if input.state.id in ["{INTAKE}", "{NEXT_INTAKE}"]
        destination := {{"kind":"agent","pairs":[{{"model":"local-command","effort":"fixed"}}]}} if not intake
        destination := {{"kind":"external_actor","actor":"tracer"}} if intake
    "#
        ),
    );
    let id = instance.issue(&["create", "--title", "retained entry"]);
    let id = id["issue_id"].as_str().unwrap();
    activate(&instance, id).error_for_status().unwrap();
    let (availability, registration) =
        quarantine::register_scope(&instance, "default", workflow, BUILD);
    let run = transitions::Agent::registered(&registration);
    run.start(origin).error_for_status().unwrap();
    let claim = claim_fixture(origin, &run.id, &run.key, run.execution);
    let launch = |origin: &str| -> Value {
        http()
            .get(format!("{origin}/v1/runs/{}/launch", run.id))
            .query(&[("execution_id", run.execution)])
            .bearer_auth(&run.key)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    let original_view = instance.issue(&["show", id]);
    assert_eq!(original_view["claim"]["id"], claim);
    let frozen = launch(origin);
    let history = instance.history(&run.id);
    for action in ["activate", "complete"] {
        assert_eq!(quarantine::post(
            &format!("{url}/v1/integration/projects/default/issues/{id}/transition/{action}"),
            &actor,
            json!({"base_version":original_view["version"],"workflow_revision":graph["revision"]}),
        ).status(), 403);
    }
    assert_eq!(instance.issue(&["show", id]), original_view);
    drop(availability);
    restore::stop_server(server);
    let deadline = || {
        Connection::open(&database)
            .unwrap()
            .query_row(
                "SELECT reconcile_deadline FROM runs WHERE id=?",
                [&run.id],
                |row| row.get::<_, Option<i64>>(0),
            )
            .unwrap()
    };
    assert_eq!(deadline(), None);
    let deployment = root.path().join("deployment");
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let listen = occupied.local_addr().unwrap().to_string();
    let before = fs::read(&database).unwrap();
    let registry_before = fs::read(deployment.join("registry.sqlite3")).unwrap();
    assert!(
        refused_start(&mut deployment::serve_command(&deployment, &listen))
            .contains("bind Shunt server")
    );
    let file = root.path().join("removed-startup-definition.json");
    fs::write(&file, DEFINITION).unwrap();
    assert!(
        refused_start(
            deployment::serve_command(&deployment, "127.0.0.1:0")
                .arg("--workflow-definition")
                .arg(&file)
        )
        .contains("unexpected argument")
    );
    assert_eq!(deadline(), None);
    assert_eq!(fs::read(&database).unwrap(), before);
    assert_eq!(
        fs::read(deployment.join("registry.sqlite3")).unwrap(),
        registry_before
    );
    drop(occupied);

    let (_server, instance) = instance.reopen();
    let origin = &instance.origin;
    let stream = scoped_availability(&instance, workflow, WAIT);
    quarantine::post(
        &format!("{origin}/v1/runs/{}/ownership", run.id),
        RUNNER,
        json!({"execution_id":run.execution,"observation":"live"}),
    )
    .error_for_status()
    .unwrap();
    assert_eq!(launch(origin), frozen);
    assert_eq!(instance.history(&run.id), history);
    assert_eq!(instance.issue(&["show", id])["workflow_state"], BUILD);

    // Workflow changes use authenticated imports, not server startup.
    let mut next: Value = serde_json::from_str(
        &DEFINITION
            .replace(INTAKE, NEXT_INTAKE)
            .replace(BUILD, NEXT_BUILD)
            .replace(SHIPPED, NEXT_SHIPPED),
    )
    .unwrap();
    next["id"] = json!(Uuid::new_v4());
    next["name"] = json!("Second intake workflow");
    next["states"][1]["name"] = json!("Revised");
    for transition in next["transitions"].as_array_mut().unwrap() {
        transition["id"] = json!(Uuid::new_v4());
    }
    instance.install_default_workflow(next);
    let fresh = instance.issue(&["create", "--title", "new revision"]);
    let response: Value = activate(&instance, fresh["issue_id"].as_str().unwrap())
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(response["workflow_state"], NEXT_BUILD);
    assert_eq!(launch(origin), frozen);
    assert_eq!(instance.history(&run.id), history);
    drop(stream);
}

#[test]
fn activation_commits_only_explicit_exact_evidence_and_restores_the_pin() {
    for kind in ["file", "folder"] {
        let root = tempfile::tempdir().unwrap();
        let mut spec: Value = serde_json::from_str(DEFINITION).unwrap();
        spec["transitions"][0]["requirements"] = json!([{"kind":kind,"name":"assessment"}]);
        let (server, instance) = deployment::NamedInstance::start(root.path(), "work");
        instance.configure_fixed_runner();
        let graph = instance.install_default_workflow(spec);
        named_routing(&instance, INTAKE);
        let actor = named_actor(&instance, root.path());
        let database = instance.database();
        let issue = create_named(&instance, "assess");
        let other = create_named(&instance, "other");
        let publish =
            |instance: &deployment::NamedInstance, id: &str, base, name: &str, kind: &str| {
                publish_named(instance, id, base, name, kind, "a")
            };
        let old = publish(&instance, &issue, 1, "assessment", kind);
        let fresh = publish(&instance, &issue, 2, "assessment", kind);
        let wrong_name = publish(&instance, &issue, 3, "other", kind);
        let wrong_kind = publish(
            &instance,
            &issue,
            4,
            "assessment",
            if kind == "file" { "folder" } else { "file" },
        );
        let foreign = publish(&instance, &other, 1, "assessment", kind);
        let take = |instance: &deployment::NamedInstance, key: &str, body: Value| {
            let observation = named_observation(instance, &actor, &issue);
            http()
                .post(format!(
                    "{}/v1/integration/projects/default/issues/{issue}/transition/activate",
                    instance.url
                ))
                .bearer_auth(key)
                .json(&guarded(body, &observation))
                .send()
                .unwrap()
                .status()
        };
        assert_eq!(take(&instance, &actor, json!({"base_version":5})), 409);
        for v in [&old, &fresh, &wrong_name, &wrong_kind, &foreign] {
            assert_eq!(
                take(
                    &instance,
                    &actor,
                    json!({"base_version":5,"evidence_versions":[v]})
                ),
                409
            );
        }
        assert_eq!(
            take(
                &instance,
                &instance.owner,
                json!({"base_version":5,"evidence_versions":[old]})
            ),
            403
        );
        assert_eq!(instance.issue(&["show", &issue])["version"], 5);
        let selected = publish(&instance, &issue, 5, "assessment", kind);
        named_observation(&instance, &actor, &issue);
        let before = instance.issue(&["show", &issue]);
        assert_eq!(before["workflow_state"], INTAKE);
        assert_eq!(before["version"], 6);
        // Reject the stale issue observation even with the current evidence.
        assert_eq!(
            take(
                &instance,
                &actor,
                json!({"base_version":5,"evidence_versions":[selected]})
            ),
            409
        );
        assert_eq!(instance.issue(&["show", &issue]), before);
        assert_eq!(
            take(
                &instance,
                &actor,
                json!({"base_version":6,"evidence_versions":[fresh]})
            ),
            409
        );
        assert_eq!(instance.issue(&["show", &issue]), before);
        restore::stop_server(server);
        let db = Connection::open(&database).unwrap();
        db.execute_batch("CREATE TRIGGER fail_pin BEFORE INSERT ON transition_evidence BEGIN SELECT RAISE(ABORT,'fixture'); END").unwrap();
        drop(db);
        let (server, instance) = instance.reopen();
        assert_eq!(
            take(
                &instance,
                &actor,
                json!({"base_version":6,"evidence_versions":[selected]})
            ),
            500
        );
        assert_eq!(instance.issue(&["show", &issue]), before);
        restore::stop_server(server);
        let db = Connection::open(&database).unwrap();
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
        let (server, instance) = instance.reopen();
        let observation = named_observation(&instance, &actor, &issue);
        let activated = actor_take(
            &instance,
            &actor,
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
        let expected = json!({"action":"activate","actor":"external:tracer","artifacts":[{"kind":kind,"content_type":null,"name":"assessment","version_id":selected}],"workflow_revision":graph["revision"],"issue_version":7,"from_entry_version":1});
        assert_eq!(
            instance.issue(&["show", &issue])["transition_evidence"],
            expected
        );
        let later = publish(&instance, &issue, 7, "assessment", kind);
        assert_ne!(later, selected);
        restore::stop_server(server);
        let restored = root.path().join("restored");
        let snapshot = named_backup::Snapshot::new(root.path(), &instance).unwrap();
        snapshot.verify_and_restore(&restored);
        let (table, pin) = if kind == "file" {
            ("artifact_versions", "file_id")
        } else {
            ("artifact_folders", "folder_id")
        };
        let rejected = root.path().join("rejected-restore");
        for defect in [
            "superseded",
            "wrong entry",
            "published later",
            "opposite kind supersedes",
        ] {
            snapshot
                .reject_corruption(
                    defect,
                    |tx| {
                        match defect {
                            "superseded" | "published later" => {
                                let wrong = if defect == "superseded" { &old } else { &later };
                                assert_eq!(
                                    tx.execute(
                                        &format!(
                                            "UPDATE transition_evidence SET {pin}=? WHERE issue=?"
                                        ),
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
                                        &format!(
                                            "UPDATE {table} SET state_entry_version=NULL WHERE id=?"
                                        ),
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
                                        &format!(
                                            "UPDATE {table} SET base_version=3,version=3 WHERE id=?"
                                        ),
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
                        Ok(())
                    },
                    false,
                    "inconsistent configured action evidence",
                    &rejected,
                )
                .unwrap();
        }
        let (_server, instance) = deployment::NamedInstance::open(restored, "work", instance.owner);
        let restored = instance.issue(&["show", &issue]);
        assert_eq!(restored["transition_evidence"], expected);
        let hold = deployment::success(instance.instance_cli().args(["restore", "status"]));
        assert!(hold["restore_id"].is_string());
    }
}

#[test]
fn configured_submit_and_evidenced_accept_share_the_pinned_workflow() {
    let root = tempfile::tempdir().unwrap();
    let graph = serde_json::from_str(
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
    let (_server, instance) = deployment::NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let graph = instance.install_default_workflow(graph);
    let workflow = graph["id"].as_str().unwrap();
    let revision = graph["revision"].as_i64().unwrap();
    let actor = named_actor(&instance, root.path());
    named_routing(&instance, CHECK);
    let url = &instance.url;
    let origin = &instance.origin;
    let owner = &instance.owner;
    let issue = create_named(&instance, "ordinary decision");
    let (mut stream, assignment) =
        quarantine::register_scope(&instance, "default", workflow, BUILD);
    let run = assignment["run_id"].as_str().unwrap();
    let key = assignment["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    let route = format!("{origin}/v1/runs/{run}");
    let post = |route: &str, key: &str, body: Value| {
        http()
            .post(route)
            .bearer_auth(key)
            .json(&body)
            .send()
            .unwrap()
    };
    let queued = create_named(&instance, "eligible next issue");
    assert_eq!(
        post(
            &format!("{route}/start"),
            key,
            json!({"execution_id":execution})
        )
        .status(),
        204
    );
    let claim = claim_fixture(origin, run, key, execution);
    let current = instance.issue(&["show", &issue]);
    assert_eq!(current["claim"]["id"], claim);
    let base = current["version"].as_i64().unwrap();
    let issue_action = |name: &str| {
        format!("{url}/v1/integration/projects/default/issues/{issue}/transition/{name}")
    };
    assert_eq!(
        post(
            &issue_action("submit"),
            &actor,
            json!({"base_version":base,"workflow_revision":revision})
        )
        .status(),
        403
    );
    let claim_action = format!("{origin}/v1/agents/{run}/claims/{claim}/action");
    assert_eq!(
        post(
            &claim_action,
            key,
            json!({"execution_id":execution,"action":"complete","body":{"base_version":base,"workflow_revision":revision}})
        )
        .status(),
        409
    );
    let submit = command()
        .env("SHUNT_API_KEY", key)
        .env("SHUNT_AGENT_RUN", run)
        .env("SHUNT_AGENT_EXECUTION", execution.to_string())
        .env("SHUNT_SERVER", origin)
        .args([
            "issue",
            "transition",
            &issue,
            "submit",
            "--base-version",
            &base.to_string(),
            "--workflow-revision",
            &revision.to_string(),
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
    let observed = named_observation(&instance, &actor, &issue);
    assert_eq!(observed["available_actions"], json!(["accept"]));
    let exit_entry = observed["state_entry_version"].as_i64().unwrap();
    assert_eq!(
        post(
            &claim_action,
            key,
            json!({"execution_id":execution,"action":"accept","body":{"base_version":exit_entry,"workflow_revision":revision}})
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
    let current = instance.issue(&["show", &issue]);
    assert_eq!(current["status"], "waiting");
    assert_eq!(instance.history(run)["stop_pending"], true);
    let version = current["version"].as_i64().unwrap();
    let digest = hex::encode(ring::digest::digest(&ring::digest::SHA256, b"evidence"));
    let proof: Value = http()
        .post(format!(
            "{url}/v1/projects/default/issues/{issue}/artifacts"
        ))
        .bearer_auth(owner)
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
    let current_observation = named_observation(&instance, &actor, &issue);
    assert_eq!(
        post(
            &issue_action("accept"),
            &actor,
            guarded(
                json!({"base_version":version,"evidence_versions":[evidence]}),
                &observed
            )
        )
        .status(),
        409
    );
    let current_body =
        json!({"base_version":current_observation["version"],"evidence_versions":[evidence]});
    let mut stale_revision = current_observation.clone();
    stale_revision["workflow_revision"] = json!(revision + 1);
    assert_eq!(
        post(
            &issue_action("accept"),
            &actor,
            guarded(current_body, &stale_revision),
        )
        .status(),
        409
    );
    let missing_proof = post(
        &issue_action("accept"),
        &actor,
        guarded(
            json!({"base_version":current_observation["version"]}),
            &current_observation,
        ),
    );
    assert_eq!(missing_proof.status(), 409);
    assert!(missing_proof.json::<Value>().unwrap()["artifact_gates"].is_array());
    let accept = actor_take(
        &instance,
        &actor,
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
    let done = instance.issue(&["show", &issue]);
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
    assert!(instance.issue(&["show", &queued])["claim"].is_null());
    post(
        &format!("{route}/ownership"),
        RUNNER,
        json!({"execution_id":Uuid::new_v4(),"observation":"stopped"}),
    )
    .error_for_status()
    .unwrap();
    assert!(instance.issue(&["show", &queued])["claim"].is_null());
    post(
        &format!("{route}/ownership"),
        RUNNER,
        json!({"execution_id":execution,"observation":"stopped"}),
    )
    .error_for_status()
    .unwrap();
    let next = frame(&mut stream);
    let next: Value = super::declarations::register(origin, Uuid::new_v4(), &next)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let id = next["run_id"].as_str().unwrap();
    let key = next["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    post(
        &format!("{origin}/v1/runs/{id}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    let claim = claim_fixture(origin, id, key, execution);
    assert_eq!(instance.issue(&["show", &queued])["claim"]["id"], claim);
}

fn publish_at(path: &str, owner: &str, base: i64, name: &str, kind: &str, text: &str) -> String {
    let query = [
        ("name", name.to_string()),
        ("base_version", base.to_string()),
        ("request_id", Uuid::new_v4().to_string()),
    ];
    let digest = hex::encode(ring::digest::digest(&ring::digest::SHA256, text.as_bytes()));
    let request = if kind == "file" {
        http()
            .post(format!("{path}/artifacts"))
            .query(&[("sha256", &digest)])
            .body(text.to_owned())
    } else {
        http().post(format!("{path}/folders")).json(&json!({"files":[{"entry":{"path":"a","bytes":text.len(),"sha256":digest},"content_base64":base64::Engine::encode(&base64::engine::general_purpose::STANDARD,text)}]}))
    };
    let receipt: Value = request
        .bearer_auth(owner)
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
    use super::blockers::issue_activity_at;
    use super::quarantine::{post, stop};

    let root = tempfile::tempdir().unwrap();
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
    let (server, instance) = deployment::NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let graph = instance.install_default_workflow(graph);
    let revision = graph["revision"].as_u64().unwrap() as u32;
    let actor = named_actor(&instance, root.path());
    let url = &instance.url;
    let owner = &instance.owner;
    let origin = &instance.origin;
    let database = instance.database();
    named_routing(&instance, CHECK);
    let issue = create_named(&instance, "mixed gate trace");
    let owner_inspect = |url: &str| -> Value {
        http()
            .get(format!("{url}/v1/projects/default/issues/{issue}/workflow"))
            .bearer_auth(owner)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    let show = |instance: &deployment::NamedInstance| instance.issue(&["show", &issue]);
    let publish = |instance: &deployment::NamedInstance, name: &str, kind: &str, text: &str| {
        let version = show(instance)["version"].as_i64().unwrap();
        publish_named(instance, &issue, version, name, kind, text)
    };
    let publish_both = |instance: &deployment::NamedInstance, file: &str, folder: &str| {
        [
            publish(instance, "trace", "file", file),
            publish(instance, "results", "folder", folder),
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
        statuses(&owner_inspect(url), "activate"),
        [json!("missing"), json!("missing")]
    );
    publish(&instance, "trace", "folder", "wrong kind");
    assert_eq!(
        statuses(&owner_inspect(url), "activate"),
        [json!("type_mismatch"), json!("missing")]
    );
    let first = publish_both(&instance, "owner file", "owner folder");
    let before = owner_inspect(url);
    let workflow_id = graph["id"].as_str().unwrap();
    let definition_route = |url: &str| format!("{url}/v1/workflows/{workflow_id}");
    let read_definition = |url: &str, owner: &str, revision: u32| -> Value {
        http()
            .get(definition_route(url))
            .bearer_auth(owner)
            .query(&[("revision", revision)])
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    let frozen_definition = read_definition(url, owner, revision);
    let activate_edge = frozen_definition["transitions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|edge| edge["action"] == "activate")
        .unwrap();
    assert_eq!(activate_edge["requirements"], both);
    let owner_action = |observation: &Value, ids: Value| {
        post(
            &format!("{url}/v1/projects/default/issues/{issue}/transition/activate"),
            owner,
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
    assert_eq!(owner_inspect(url), before);
    owner_action(&before, json!(first))
        .error_for_status()
        .unwrap();
    assert_eq!(show(&instance)["transition_evidence"]["actor"], "user");

    let (stream, launch) = quarantine::register_scope(&instance, "default", workflow_id, BUILD);
    let run = launch["run_id"].as_str().unwrap();
    let key = launch["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    post(
        &format!("{origin}/v1/runs/{run}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    let claim = claim_fixture(origin, run, key, execution);
    let claim_route = format!("{origin}/v1/agents/{run}/claims/{claim}");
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
    let second = publish_both(&instance, "agent file", "agent folder");
    let ready = inspect_claim();
    let claim_body = json!({"execution_id":execution,"action":"complete","body":{
        "base_version":ready["version"],"workflow_revision":ready["workflow_revision"],
        "evidence_versions":second
    }});
    let mut stale = claim_body.clone();
    stale["body"]["workflow_revision"] = json!(revision + 1);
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
    assert_eq!(show(&instance)["transition_evidence"]["actor"], run);
    assert_eq!(
        finish_agent(origin, run, key, execution, 0)["outcome"],
        "progress"
    );
    stop(origin, run, &execution.to_string());
    drop(stream);

    let before = named_observation(&instance, &actor, &issue);
    assert_eq!(
        statuses(&before, "accept"),
        [json!("stale"), json!("stale")]
    );
    let third = publish_both(&instance, "saved file", "saved folder");
    restore::stop_server(server);
    Connection::open(&database)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_second_pin BEFORE INSERT ON transition_evidence
         WHEN NEW.position=1 BEGIN SELECT RAISE(ABORT,'fixture'); END;",
        )
        .unwrap();
    let (server, instance) = instance.reopen();
    let url = &instance.url;
    let owner = &instance.owner;
    let observed = named_observation(&instance, &actor, &issue);
    let action = |url: &str, observation: &Value, base: &Value, versions: Value| {
        post(
            &format!("{url}/v1/integration/projects/default/issues/{issue}/transition/accept"),
            &actor,
            guarded(
                json!({"base_version":base,"evidence_versions":versions}),
                observation,
            ),
        )
    };
    assert_eq!(
        action(url, &observed, &before["version"], json!(third)).status(),
        409
    );
    assert!(observed["version"].as_i64().unwrap() > before["version"].as_i64().unwrap());
    assert_ne!(observed["route_decision"], before["route_decision"]);
    let stale_evidence = action(url, &observed, &observed["version"], json!(second));
    assert_eq!(stale_evidence.status(), 409);
    assert!(stale_evidence.json::<Value>().unwrap()["artifact_gates"].is_array());
    let duplicate = [third[0].clone(), third[0].clone()];
    assert_eq!(
        action(url, &observed, &observed["version"], json!(duplicate)).status(),
        409
    );
    let old_history = show(&instance)["transition_evidence"].clone();
    let old_events = issue_activity_at(&format!("{}/activity", issue_path(url, &issue)), 0, owner);
    assert_eq!(
        action(url, &observed, &observed["version"], json!(third)).status(),
        500
    );
    assert_eq!(show(&instance)["version"], observed["version"]);
    assert_eq!(show(&instance)["transition_evidence"], old_history);
    assert_eq!(
        issue_activity_at(&format!("{}/activity", issue_path(url, &issue)), 0, owner),
        old_events
    );
    restore::stop_server(server);
    let db = Connection::open(&database).unwrap();
    let count: i64 = db
        .query_row("SELECT count(*) FROM transition_evidence", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 4);
    db.execute_batch("DROP TRIGGER fail_second_pin;").unwrap();
    drop(db);

    let (server, instance) = instance.reopen();
    let url = &instance.url;
    let owner = &instance.owner;
    let observed = named_observation(&instance, &actor, &issue);
    let incomplete = actor_take(
        &instance,
        &actor,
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
        &instance,
        &actor,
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
    let pins = show(&instance)["transition_evidence"].clone();
    assert_eq!(pins["actor"], "external:tracer");
    assert_eq!(
        pins["artifacts"],
        json!([
            {"name":"trace","kind":"file","content_type":null,"version_id":third[0]},
            {"name":"results","kind":"folder","content_type":null,"version_id":third[1]}
        ])
    );
    let later = publish_both(&instance, "replacement file", "replacement folder");
    let other = create_named(&instance, "unrelated evidence");
    let foreign = publish_named(&instance, &other, 1, "results", "folder", "foreign");
    let mut edited = frozen_definition.clone();
    let transition = edited["transitions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|edge| edge["action"] == "accept")
        .unwrap();
    transition["requirements"] = json!([{"kind":"folder","name":"replacement"}]);
    let edited: Value = http()
        .put(definition_route(url))
        .bearer_auth(owner)
        .json(&edited)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert!(edited["revision"].as_u64().unwrap() > u64::from(revision));
    assert_eq!(read_definition(url, owner, revision), frozen_definition);
    assert_eq!(show(&instance)["transition_evidence"], pins);
    restore::stop_server(server);
    let restored = root.path().join("restored");
    let snapshot = named_backup::Snapshot::new(root.path(), &instance).unwrap();
    snapshot.verify_and_restore(&restored);
    let rejected = root.path().join("must-not-restore");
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
        snapshot
            .reject_with(
                sql,
                [id],
                "inconsistent configured action evidence",
                &rejected,
            )
            .unwrap();
    }
    let (_server, instance) = deployment::NamedInstance::open(restored, "work", instance.owner);
    let url = &instance.url;
    let owner = &instance.owner;
    assert_eq!(show(&instance)["transition_evidence"], pins);
    let read = |path: &str| {
        http()
            .get(format!("{url}/v1/projects/default/issues/{issue}/{path}"))
            .bearer_auth(owner)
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
        .bearer_auth(owner)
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
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = deployment::NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let mut graph: Value = serde_json::from_str(DEFINITION).unwrap();
    graph["transitions"][0]["requirements"] = json!([{"kind":"file","name":"assessment"}]);
    instance.install_default_workflow(graph);
    named_routing(&instance, INTAKE);
    let actor = named_actor(&instance, root.path());
    let issue = create_named(&instance, "gated cutoff");
    let evidence = publish_named(&instance, &issue, 1, "assessment", "file", "saved");
    let observation = named_observation(&instance, &actor, &issue);
    let output = actor_take(
        &instance,
        &actor,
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
    let snapshot = instance.issue(&["show", &issue]);
    assert_eq!(snapshot["version"], 3);
    assert_eq!(
        snapshot["transition_evidence"]["artifacts"][0]["version_id"],
        evidence
    );
    restore::stop_server(server);
    let backup = named_backup::Snapshot::new(root.path(), &instance).unwrap();
    backup.verify_and_restore(&root.path().join("control"));
    backup
        .reject_with(
            "UPDATE activity SET issue_version=4
         WHERE issue_id=? AND issue_version=3 AND kind='issue_transitioned'",
            [&issue],
            "inconsistent configured action evidence",
            &root.path().join("rejected"),
        )
        .unwrap();
}
