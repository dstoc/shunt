use super::activity::stream_as;
use super::blockers::assert_no_offer;
use super::declarations::register;
use super::deployment::NamedInstance;
use super::integration_key::{grant_actor_projects_with, register_actor_with};
use super::restore::stop_server;
use super::transitions::{Agent, post};
use super::*;
use reqwest::{StatusCode, blocking::Response};

fn change_parking(instance: &NamedInstance, id: &str, operation: &str, version: i64) {
    let output = instance
        .cli()
        .env("SHUNT_PROJECT", "work/default")
        .args([
            "issue",
            operation,
            id,
            "--base-version",
            &version.to_string(),
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty());
}

fn edit(url: &str, issue_path: &str, key: &str, operation: &str, version: i64) -> Response {
    http()
        .post(format!("{url}/v1/{issue_path}/{operation}"))
        .bearer_auth(key)
        .json(&json!({"base_version":version}))
        .send()
        .unwrap()
}

fn version(instance: &NamedInstance, issue: &str) -> i64 {
    instance.issue(&["show", issue])["version"]
        .as_i64()
        .unwrap()
}

fn issue_id(instance: &NamedInstance, title: &str) -> String {
    instance.issue(&["create", "--title", title])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn manual_park_fences_fresh_pickup_and_revokes_only_the_selected_claim() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    instance.configure_fixed_runner();
    let a = issue_id(&instance, "Withhold only this issue");
    let path = format!("projects/default/issues/{a}");
    let mut stream = instance.availability(RUNNER, WAIT);
    let offer = frame(&mut stream);
    let initial = version(&instance, &a);
    let (_, integration) = register_actor_with(
        instance.instance_cli(),
        url,
        &instance.owner,
        "tracer",
        &root.path().join("integration.key"),
    );
    for key in [RUNNER, integration.as_str()] {
        assert_eq!(
            edit(url, &path, key, "park", initial).status(),
            StatusCode::FORBIDDEN
        );
    }
    post(
        &format!("{url}/v1/projects"),
        &instance.owner,
        json!({"id":"sibling","name":"Sibling","workflow_id":offer["workflow"],
               "workflow_revision":shunt::workflow::WORKFLOW_REVISION}),
    )
    .error_for_status()
    .unwrap();
    assert_eq!(
        edit(
            url,
            &format!("projects/sibling/issues/{a}"),
            &instance.owner,
            "park",
            initial
        )
        .status(),
        StatusCode::NOT_FOUND
    );
    change_parking(&instance, "work/default/1", "park", initial);
    let denied = instance.issue(&["show", &a]);
    assert_eq!(denied["version"], initial + 1);
    assert_eq!(denied["manually_parked"], true);
    assert_eq!(denied["status"], "parked");
    assert_eq!(denied["hold_reason"], "manual_park");
    assert_eq!(
        edit(url, &path, &instance.owner, "park", initial).status(),
        StatusCode::CONFLICT
    );
    change_parking(&instance, &a, "park", initial + 1);
    assert_eq!(version(&instance, &a), initial + 1);
    assert!(
        !register(&instance.origin, Uuid::new_v4(), &offer)
            .status()
            .is_success()
    );
    drop(stream);
    assert_no_offer(instance.availability(RUNNER, Duration::from_millis(250)));

    change_parking(&instance, &a, "resume", initial + 1);
    assert_ne!(instance.issue(&["show", &a])["status"], "parked");
    let mut stream = instance.availability(RUNNER, WAIT);
    let offer = frame(&mut stream);
    let launch = register(&instance.origin, Uuid::new_v4(), &offer)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let agent = Agent::registered(&launch);
    change_parking(&instance, &a, "park", initial + 2);
    assert!(!agent.start(&instance.origin).status().is_success());
    assert_eq!(instance.history(&agent.id)["phase"], "assigned");

    // The offer selects a tuple, not a particular issue. Another eligible
    // issue in that tuple permits pending admission, without exposing A.
    let b = issue_id(&instance, "The run keeps this other claim");
    wait_until(|| agent.start(&instance.origin).status().is_success());
    let queue = || -> Vec<Value> {
        agent
            .queue(&instance.origin, &agent.key)
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    assert_eq!(queue()[0]["issue"], b);
    assert_eq!(queue().len(), 1);
    let claim_b = agent.claim(&instance.origin, &queue()[0]);
    let candidate_a = || {
        let mut candidate = None;
        wait_until(|| {
            candidate = queue().into_iter().find(|q| q["issue"] == a);
            candidate.is_some()
        });
        candidate.expect("resumed issue should return through routing")
    };
    change_parking(&instance, &a, "resume", initial + 3);
    let available_a = candidate_a();
    let request = json!({"execution_id":agent.execution,
        "request":Uuid::new_v4(),"candidate":available_a});
    let take = |body: &Value| {
        post(
            &format!("{}/v1/agents/{}/claims", instance.origin, agent.id),
            &agent.key,
            body.clone(),
        )
    };
    let claim_a: String = take(&request).error_for_status().unwrap().json().unwrap();
    assert_eq!(
        edit(url, &path, &agent.key, "park", initial + 4).status(),
        StatusCode::FORBIDDEN
    );
    change_parking(&instance, &a, "park", initial + 4);
    let limited = instance.issue(&["show", &a]);
    assert_eq!(limited["version"], initial + 5);
    assert_eq!(limited["strikes"], 0);
    assert!(limited["claim"].is_null());
    let ongoing = instance.issue(&["show", &b]);
    assert!(ongoing["claim"].is_object());
    let history = instance.history(&agent.id);
    assert_eq!(history["phase"], "running");
    assert_eq!(
        history["claims"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["issue_id"] == a)
            .unwrap()["outcome"],
        "revoked"
    );

    let claimed = command()
        .env("SHUNT_SERVER", &instance.origin)
        .env("SHUNT_API_KEY", &agent.key)
        .env("SHUNT_AGENT_RUN", &agent.id)
        .env("SHUNT_AGENT_EXECUTION", agent.execution.to_string())
        .args(["issue", "list", "--claimed", "--json"])
        .output()
        .unwrap();
    assert!(claimed.status.success(), "{claimed:?}");
    let page: Value = serde_json::from_slice(&claimed.stdout).unwrap();
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    assert_eq!(page["items"][0]["issue_id"], b);
    assert_eq!(
        take(&request)
            .error_for_status()
            .unwrap()
            .json::<String>()
            .unwrap(),
        claim_a
    );
    assert!(
        !agent
            .action(
                &instance.origin,
                &claim_a,
                "complete",
                initial + 5,
                shunt::workflow::WORKFLOW_REVISION
            )
            .status()
            .is_success()
    );
    agent
        .action(
            &instance.origin,
            &claim_b,
            "complete",
            version(&instance, &b),
            shunt::workflow::WORKFLOW_REVISION,
        )
        .error_for_status()
        .unwrap();

    change_parking(&instance, &a, "resume", initial + 5);
    let mut stale = request.clone();
    stale["request"] = json!(Uuid::new_v4());
    assert!(!take(&stale).status().is_success());
    let current = candidate_a();
    assert_eq!(current["version"], initial + 6);
    assert_ne!(agent.claim(&instance.origin, &current), claim_a);
}

#[test]
fn manual_park_withdraws_external_work_until_resume_routes_it_again() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let (_, integration) = register_actor_with(
        instance.instance_cli(),
        url,
        &instance.owner,
        "tracer",
        &root.path().join("integration.key"),
    );
    grant_actor_projects_with(url, &instance.owner, "tracer", &["default"]);
    instance.set_policy(
        1,
        r#"package shunt.routing
destination := {"kind":"external_actor","actor":"tracer"}"#,
    );
    let issue = issue_id(&instance, "External work");
    let observe = || {
        let mut view = Value::Null;
        wait_until(|| {
            let response = http()
                .get(format!(
                    "{url}/v1/integration/projects/default/issues/{issue}/workflow"
                ))
                .bearer_auth(&integration)
                .send()
                .unwrap();
            if response.status() == StatusCode::FORBIDDEN {
                return false;
            }
            view = response.error_for_status().unwrap().json().unwrap();
            view["route_decision"].is_string()
        });
        view
    };
    let act = |observation: &Value, version| {
        post(
            &format!("{url}/v1/integration/projects/default/issues/{issue}/transition/complete"),
            &integration,
            json!({"workflow_revision":observation["workflow_revision"],"base_version":version}),
        )
    };
    let before = observe();
    let queue_url = format!("{url}/v1/activity?snapshot=true");
    let mut watch = stream_as(&queue_url, &integration);
    assert_eq!(frame(&mut watch)["issues"][0]["issue_id"], issue);

    let v = version(&instance, &issue);
    change_parking(&instance, &issue, "park", v);
    let exit = loop {
        let packet = frame(&mut watch);
        if packet["event"]["membership"] == "exited" {
            break packet;
        }
    };
    assert_eq!(exit["event"]["issue_id"], issue);
    assert!(exit["event"].get("issue_version").is_none());
    let detail = instance.issue(&["show", &issue]);
    assert_eq!(detail["manually_parked"], true);
    assert_eq!(detail["status"], "parked");
    assert_eq!(detail["hold_reason"], "manual_park");
    let mut empty = stream_as(&queue_url, &integration);
    assert_eq!(frame(&mut empty)["issues"], json!([]));
    drop(empty);
    // The qualified endpoint hides an issue once its current route is withdrawn.
    assert_eq!(act(&before, v + 1).status(), StatusCode::FORBIDDEN);
    assert_eq!(instance.issue(&["show", &issue]), detail);

    change_parking(&instance, &issue, "resume", v + 1);
    let after = observe();
    assert_ne!(before["route_decision"], after["route_decision"]);
    let entered = loop {
        let packet = frame(&mut watch);
        if packet["event"]["membership"] == "entered" {
            break packet;
        }
    };
    assert_eq!(entered["event"]["issue_id"], issue);
    assert_eq!(entered["event"]["issue_version"], v + 2);
    act(&after, v + 2).error_for_status().unwrap();
    let done = instance.issue(&["show", &issue]);
    assert_eq!(done["workflow_state_category"], "terminal");
    assert_eq!(done["manually_parked"], false);
}

#[test]
fn a_held_restore_keeps_and_allows_manual_parks_before_activation() {
    let root = tempfile::tempdir().unwrap();
    let (server, source) = NamedInstance::start(root.path(), "work");
    source.configure_fixed_runner();
    let before = issue_id(&source, "Denied in the captured snapshot");
    let later = issue_id(&source, "Preference can be added while held");
    change_parking(&source, &before, "park", version(&source, &before));
    stop_server(server);
    let restored = root.path().join("restored");
    source.restore_copy(&root.path().join("bundle"), &restored);
    let (active, source) = source.reopen();
    change_parking(&source, &later, "park", version(&source, &later));
    stop_server(active);
    let receipt: Value =
        serde_json::from_slice(&fs::read(restored.join("restore-manifest.json")).unwrap()).unwrap();
    let id = receipt["instances"]["work"]["restore"]["restore_id"]
        .as_str()
        .unwrap();
    let (_server, instance) = NamedInstance::open(restored, "work", source.owner);
    let url = &instance.url;
    assert_eq!(instance.issue(&["show", &before])["manually_parked"], true);
    assert_eq!(instance.issue(&["show", &later])["manually_parked"], false);
    change_parking(&instance, &later, "park", version(&instance, &later));
    let held_version = version(&instance, &later);
    assert_eq!(
        edit(
            url,
            &format!("projects/default/issues/{later}"),
            &instance.owner,
            "resume",
            held_version
        )
        .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(version(&instance, &later), held_version);
    assert_no_offer(instance.availability(RUNNER, Duration::from_millis(250)));
    post(
        &format!("{url}/v1/restore"),
        &instance.owner,
        json!({"restore_id":id,"original_fenced":true}),
    )
    .error_for_status()
    .unwrap();
    for issue in [&before, &later] {
        assert_eq!(instance.issue(&["show", issue])["manually_parked"], true);
        assert!(instance.issue(&["show", issue])["claim"].is_null());
    }
    assert_no_offer(instance.availability(RUNNER, Duration::from_millis(250)));
    change_parking(&instance, &later, "resume", version(&instance, &later));
    let (_stream, launch) = instance.launch_default_agent();
    let agent = Agent::registered(&launch);
    agent.start(&instance.origin).error_for_status().unwrap();
    let queue: Vec<Value> = agent
        .queue(&instance.origin, &agent.key)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0]["issue"], later);
}
