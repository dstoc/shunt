use super::blockers::assert_no_offer;
use super::declarations::register;
use super::deployment::{NamedInstance, success};
use super::integration_key::register_actor_with;
use super::restore::stop_server;
use super::transitions::{Agent, post};
use super::*;
use reqwest::{Method, StatusCode, blocking::Response};

fn runner_id(instance: &NamedInstance) -> String {
    owner(instance, &["list"])[0]["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn owner(instance: &NamedInstance, args: &[&str]) -> Value {
    let runner = matches!(args[0], "show" | "pause" | "resume").then(|| runner_id(instance));
    let output = instance
        .cli()
        .arg("runner")
        .args(args)
        .args(runner)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

fn pickup(instance: &NamedInstance, key: &str, body: Option<Value>) -> Response {
    let req = http()
        .request(
            if body.is_some() {
                Method::PUT
            } else {
                Method::GET
            },
            format!(
                "{}/v1/runners/{}/pickup",
                instance.origin,
                runner_id(instance)
            ),
        )
        .bearer_auth(key);
    match body {
        Some(body) => req.json(&body).send().unwrap(),
        None => req.send().unwrap(),
    }
}

fn set(instance: &NamedInstance, paused: bool, revision: &str, expected: i64) {
    let action = if paused { "pause" } else { "resume" };
    assert_eq!(
        owner(instance, &[action, "--base-revision", revision]),
        json!({"paused": paused, "revision":expected}),
    );
}

#[test]
fn runner_pause_holds_fresh_work_but_preserves_exact_retries_and_completion() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let url = instance.origin.as_str();
    instance.configure_fixed_runner();
    let (_, external) = register_actor_with(
        instance.instance_cli(),
        &instance.url,
        &instance.owner,
        "tracer",
        &root.path().join("integration.key"),
    );
    let no_work = || assert_no_offer(instance.availability(RUNNER, Duration::from_millis(250)));
    assert_eq!(
        owner(&instance, &["show"]),
        json!({"paused":false,"revision":1,"backoff_until":null})
    );
    for key in [external.as_str(), RUNNER] {
        assert_eq!(pickup(&instance, key, None).status(), StatusCode::FORBIDDEN);
        assert_eq!(
            pickup(
                &instance,
                key,
                Some(json!({"paused":true,"base_revision":1}))
            )
            .status(),
            StatusCode::FORBIDDEN
        );
    }

    let create = |title| {
        instance.issue(&["create", "--title", title])["issue_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let first = create("existing claim can finish");
    let second = create("unclaimed work stays held");
    let mut stream = instance.availability(RUNNER, WAIT);
    let offer = frame(&mut stream);
    set(&instance, true, "1", 2);
    set(&instance, true, "1", 2);
    assert_eq!(
        instance.issue(&["show", &first])["hold_reason"],
        "runner_pickup_paused"
    );
    let request_id = Uuid::new_v4();
    let refused = register(url, request_id, &offer);
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    assert!(refused.text().unwrap().contains("runner pickup is paused"));
    drop(stream);
    no_work();

    // Resume wakes the existing paused watcher, not just newly opened streams.
    let mut stream = instance.availability(RUNNER, WAIT);
    set(&instance, false, "2", 3);
    assert_eq!(
        pickup(
            &instance,
            &instance.owner,
            Some(json!({"paused":true,"base_revision":1}))
        )
        .status(),
        StatusCode::CONFLICT
    );
    let offer = frame(&mut stream);
    let registration: Value = register(url, request_id, &offer)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let agent = Agent::registered(&registration);

    set(&instance, true, "3", 4);
    assert_eq!(
        register(url, request_id, &offer)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        registration,
    );
    assert_eq!(
        pickup(&instance, &agent.key, None).status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        pickup(
            &instance,
            &agent.key,
            Some(json!({"paused":false,"base_revision":4}))
        )
        .status(),
        StatusCode::FORBIDDEN
    );
    let refused = agent.start(url);
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    assert!(refused.text().unwrap().contains("runner pickup is paused"));
    assert_eq!(instance.history(&agent.id)["phase"], "assigned");

    set(&instance, false, "4", 5);
    agent.start(url).error_for_status().unwrap();
    let candidates = || -> Vec<Value> {
        agent
            .queue(url, &agent.key)
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    wait_until(|| candidates().len() == 2);
    let candidates = candidates();
    let request_for = |id: &str| {
        json!({
            "execution_id":agent.execution, "request":Uuid::new_v4(),
            "candidate":candidates.iter().find(|candidate| candidate["issue"]==id).unwrap()
        })
    };
    let first_claim = request_for(&first);
    let second_claim = request_for(&second);
    let take = |body: &Value| {
        post(
            &format!("{url}/v1/agents/{}/claims", agent.id),
            &agent.key,
            body.clone(),
        )
    };
    let held: String = take(&first_claim)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();

    set(&instance, true, "5", 6);
    assert!(
        agent
            .queue(url, &agent.key)
            .error_for_status()
            .unwrap()
            .json::<Vec<Value>>()
            .unwrap()
            .is_empty()
    );
    agent.start(url).error_for_status().unwrap();
    assert_eq!(
        take(&first_claim)
            .error_for_status()
            .unwrap()
            .json::<String>()
            .unwrap(),
        held
    );
    let refused = take(&second_claim);
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    assert!(refused.text().unwrap().contains("runner pickup is paused"));
    let observed = instance.issue(&["show", &first]);
    agent
        .action(
            url,
            &held,
            "complete",
            observed["version"].as_i64().unwrap(),
            shunt::workflow::WORKFLOW_REVISION,
        )
        .error_for_status()
        .unwrap();
    agent.finish(
        url,
        &json!({"process":{"status":"exited","code":0,"checkouts":[]}}),
    );
    agent.stop(url, agent.execution);
    assert_eq!(instance.history(&agent.id)["stop_pending"], false);
    assert!(instance.issue(&["show", &second])["claim"].is_null());
    drop(stream);
    no_work();

    // Releasing the runner hold does not release a project hold.
    success(instance.cli().env("SHUNT_PROJECT", "work/default").args([
        "project",
        "pause",
        "--base-revision",
        "1",
    ]));
    set(&instance, false, "6", 7);
    assert_eq!(
        instance.issue(&["show", &second])["hold_reason"],
        "project_pickup_paused"
    );
    no_work();
}

#[test]
fn runner_pause_survives_restart_and_backup_without_releasing_restore_hold() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    instance.issue(&[
        "create",
        "--title",
        "hold this work across restart and restore",
    ]);
    set(&instance, true, "1", 2);

    let (server, instance) = instance.restart(server);
    assert_eq!(
        owner(&instance, &["show"]),
        json!({"paused":true,"revision":2,"backoff_until":null})
    );
    stop_server(server);
    let restored = root.path().join("restored");
    instance.restore_copy(&root.path().join("bundle"), &restored);
    let (_server, instance) = NamedInstance::open(restored, "work", instance.owner);
    let no_work = || assert_no_offer(instance.availability(RUNNER, Duration::from_millis(250)));
    assert_eq!(
        owner(&instance, &["show"]),
        json!({"paused":true,"revision":2,"backoff_until":null})
    );
    let hold = || -> Value {
        http()
            .get(format!("{}/v1/restore", instance.url))
            .bearer_auth(&instance.owner)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    let before = hold();
    let restore_id = before["restore_id"].as_str().unwrap();
    set(&instance, false, "2", 3);
    assert_eq!(hold(), before);
    no_work();
    post(
        &format!("{}/v1/restore", instance.url),
        &instance.owner,
        json!({"restore_id":restore_id,"original_fenced":true}),
    )
    .error_for_status()
    .unwrap();
    let mut stream = instance.availability(RUNNER, WAIT);
    assert_eq!(frame(&mut stream)["project_id"], "default");
}
