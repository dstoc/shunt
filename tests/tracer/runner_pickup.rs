use super::blockers::{assert_no_available_work, new_issue};
use super::declarations::{agent_history, availability_stream, install_agent_policy, register};
use super::restore::{restore_copy, stop_server};
use super::transitions::{Agent, post};
use super::*;
use reqwest::{Method, StatusCode, blocking::Response};

fn runner_id(url: &str) -> String {
    owner(url, &["list"])[0]["id"].as_str().unwrap().to_owned()
}

fn owner(url: &str, args: &[&str]) -> Value {
    let runner = matches!(args[0], "show" | "pause" | "resume").then(|| runner_id(url));
    let output = command()
        .env("SHUNT_SERVER", url)
        .env("SHUNT_API_KEY", USER)
        .arg("runner")
        .args(args)
        .args(runner)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

fn pickup(url: &str, key: &str, body: Option<Value>) -> Response {
    let req = http()
        .request(
            if body.is_some() {
                Method::PUT
            } else {
                Method::GET
            },
            format!("{url}/v1/runners/{}/pickup", runner_id(url)),
        )
        .bearer_auth(key);
    match body {
        Some(body) => req.json(&body).send().unwrap(),
        None => req.send().unwrap(),
    }
}

fn set(url: &str, paused: bool, revision: &str, expected: i64) {
    let action = if paused { "pause" } else { "resume" };
    assert_eq!(
        owner(url, &[action, "--base-revision", revision]),
        json!({"paused": paused, "revision":expected}),
    );
}

#[test]
fn runner_pause_holds_fresh_work_but_preserves_exact_retries_and_completion() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    assert_eq!(
        owner(&url, &["show"]),
        json!({"paused":false,"revision":1,"backoff_until":null})
    );
    for key in [EXTERNAL, RUNNER] {
        assert_eq!(pickup(&url, key, None).status(), StatusCode::FORBIDDEN);
        assert_eq!(
            pickup(&url, key, Some(json!({"paused":true,"base_revision":1}))).status(),
            StatusCode::FORBIDDEN
        );
    }

    install_agent_policy(&url);
    let first = new_issue(&url, "existing claim can finish");
    let second = new_issue(&url, "unclaimed work stays held");
    let mut stream = availability_stream(&url, WAIT);
    let offer = frame(&mut stream);
    set(&url, true, "1", 2);
    set(&url, true, "1", 2);
    assert_eq!(
        cli(&url, &["show", &first])["hold_reason"],
        "runner_pickup_paused"
    );
    let request_id = Uuid::new_v4();
    let refused = register(&url, request_id, &offer);
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    assert!(refused.text().unwrap().contains("runner pickup is paused"));
    drop(stream);
    assert_no_available_work(&url);

    // Resume wakes the existing paused watcher, not just newly opened streams.
    let mut stream = availability_stream(&url, WAIT);
    set(&url, false, "2", 3);
    assert_eq!(
        pickup(&url, USER, Some(json!({"paused":true,"base_revision":1}))).status(),
        StatusCode::CONFLICT
    );
    let offer = frame(&mut stream);
    let registration: Value = register(&url, request_id, &offer)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let agent = Agent::registered(&registration);

    set(&url, true, "3", 4);
    assert_eq!(
        register(&url, request_id, &offer)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        registration,
    );
    assert_eq!(
        pickup(&url, &agent.key, None).status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        pickup(
            &url,
            &agent.key,
            Some(json!({"paused":false,"base_revision":4}))
        )
        .status(),
        StatusCode::FORBIDDEN
    );
    let refused = agent.start(&url);
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    assert!(refused.text().unwrap().contains("runner pickup is paused"));
    assert_eq!(agent_history(&url, &agent.id)["phase"], "assigned");

    set(&url, false, "4", 5);
    agent.start(&url).error_for_status().unwrap();
    let candidates = || -> Vec<Value> {
        agent
            .queue(&url, &agent.key)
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

    set(&url, true, "5", 6);
    assert!(
        agent
            .queue(&url, &agent.key)
            .error_for_status()
            .unwrap()
            .json::<Vec<Value>>()
            .unwrap()
            .is_empty()
    );
    agent.start(&url).error_for_status().unwrap();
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
    let observed = cli(&url, &["show", &first]);
    agent
        .action(
            &url,
            &held,
            "complete",
            observed["version"].as_i64().unwrap(),
            shunt::workflow::WORKFLOW_REVISION,
        )
        .error_for_status()
        .unwrap();
    agent.finish(
        &url,
        &json!({"process":{"status":"exited","code":0,"checkouts":[]}}),
    );
    agent.stop(&url, agent.execution);
    assert_eq!(agent_history(&url, &agent.id)["stop_pending"], false);
    assert!(cli(&url, &["show", &second])["claim"].is_null());
    drop(stream);
    assert_no_available_work(&url);

    // Releasing the runner hold does not release a project hold.
    command()
        .env("SHUNT_SERVER", &url)
        .env("SHUNT_API_KEY", USER)
        .args(["project", "pause", "--base-revision", "1"])
        .output()
        .map(|out| assert!(out.status.success(), "{out:?}"))
        .unwrap();
    set(&url, false, "6", 7);
    assert_eq!(
        cli(&url, &["show", &second])["hold_reason"],
        "project_pickup_paused"
    );
    assert_no_available_work(&url);
}

#[test]
fn runner_pause_survives_restart_and_backup_without_releasing_restore_hold() {
    let mut f = Fixture::new();
    let (server, url) = f.server("");
    install_agent_policy(&url);
    new_issue(&url, "hold this work across restart and restore");
    set(&url, true, "1", 2);
    stop_server(server);

    let (server, url) = f.server("");
    assert_eq!(
        owner(&url, &["show"]),
        json!({"paused":true,"revision":2,"backoff_until":null})
    );
    let restored = restore_copy(&f, server);
    f.db = restored.join("shunt.sqlite");
    let (_server, url) = f.server("");
    assert_eq!(
        owner(&url, &["show"]),
        json!({"paused":true,"revision":2,"backoff_until":null})
    );
    let hold = || -> Value {
        http()
            .get(format!("{url}/v1/restore"))
            .bearer_auth(USER)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    let before = hold();
    let restore_id = before["restore_id"].as_str().unwrap();
    set(&url, false, "2", 3);
    assert_eq!(hold(), before);
    assert_no_available_work(&url);
    post(
        &format!("{url}/v1/restore"),
        USER,
        json!({"restore_id":restore_id,"original_fenced":true}),
    )
    .error_for_status()
    .unwrap();
    let mut stream = availability_stream(&url, WAIT);
    assert_eq!(frame(&mut stream)["project_id"], "default");
}
