use super::blockers::{assert_no_available_work, new_issue};
use super::declarations::{
    agent_history, availability_stream, install_agent_policy, install_routing_policy, register,
};
use super::restore::restore_copy;
use super::transitions::{Agent, actor_write, observed, post};
use super::*;
use reqwest::{StatusCode, blocking::Response};

fn change_parking(url: &str, id: &str, operation: &str, version: i64) {
    let output = command()
        .env("SHUNT_SERVER", url)
        .env("SHUNT_API_KEY", USER)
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

fn version(url: &str, issue: &str) -> i64 {
    cli(url, &["show", issue])["version"].as_i64().unwrap()
}

#[test]
fn manual_park_fences_fresh_pickup_and_revokes_only_the_selected_claim() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    install_agent_policy(&url);
    let a = new_issue(&url, "Withhold only this issue");
    let path = format!("issues/{a}");
    let mut stream = availability_stream(&url, WAIT);
    let offer = frame(&mut stream);
    let initial = version(&url, &a);
    for key in [RUNNER, EXTERNAL] {
        assert_eq!(
            edit(&url, &path, key, "park", initial).status(),
            StatusCode::FORBIDDEN
        );
    }
    post(
        &format!("{url}/v1/projects"),
        USER,
        json!({"id":"sibling","name":"Sibling","workflow_id":offer["workflow"],
               "workflow_revision":shunt::workflow::WORKFLOW_REVISION}),
    )
    .error_for_status()
    .unwrap();
    assert_eq!(
        edit(
            &url,
            &format!("projects/sibling/issues/{a}"),
            USER,
            "park",
            initial
        )
        .status(),
        StatusCode::NOT_FOUND
    );
    change_parking(&url, "default/1", "park", initial);
    let denied = cli(&url, &["show", &a]);
    assert_eq!(denied["version"], initial + 1);
    assert_eq!(denied["manually_parked"], true);
    assert_eq!(denied["status"], "parked");
    assert_eq!(denied["hold_reason"], "manual_park");
    assert_eq!(
        edit(&url, &path, USER, "park", initial).status(),
        StatusCode::CONFLICT
    );
    change_parking(&url, &a, "park", initial + 1);
    assert_eq!(version(&url, &a), initial + 1);
    assert!(!register(&url, Uuid::new_v4(), &offer).status().is_success());
    drop(stream);
    assert_no_available_work(&url);

    change_parking(&url, &a, "resume", initial + 1);
    assert_ne!(cli(&url, &["show", &a])["status"], "parked");
    let mut stream = availability_stream(&url, WAIT);
    let offer = frame(&mut stream);
    let launch = register(&url, Uuid::new_v4(), &offer)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let agent = Agent::registered(&launch);
    change_parking(&url, &a, "park", initial + 2);
    assert!(!agent.start(&url).status().is_success());
    assert_eq!(agent_history(&url, &agent.id)["phase"], "assigned");

    // The offer selects a tuple, not a particular issue. Another eligible
    // issue in that tuple permits pending admission, without exposing A.
    let b = default_issue_cli(
        &url,
        &["create", "--title", "The run keeps this other claim"],
    )["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    wait_until(|| agent.start(&url).status().is_success());
    let queue = || -> Vec<Value> {
        agent
            .queue(&url, &agent.key)
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    assert_eq!(queue()[0]["issue"], b);
    assert_eq!(queue().len(), 1);
    let claim_b = agent.claim(&url, &queue()[0]);
    let candidate_a = || {
        let mut candidate = None;
        wait_until(|| {
            candidate = queue().into_iter().find(|q| q["issue"] == a);
            candidate.is_some()
        });
        candidate.expect("resumed issue should return through routing")
    };
    change_parking(&url, &a, "resume", initial + 3);
    let available_a = candidate_a();
    let request = json!({"execution_id":agent.execution,
        "request":Uuid::new_v4(),"candidate":available_a});
    let take = |body: &Value| {
        post(
            &format!("{url}/v1/agents/{}/claims", agent.id),
            &agent.key,
            body.clone(),
        )
    };
    let claim_a: String = take(&request).error_for_status().unwrap().json().unwrap();
    assert_eq!(
        edit(&url, &path, &agent.key, "park", initial + 4).status(),
        StatusCode::FORBIDDEN
    );
    change_parking(&url, &a, "park", initial + 4);
    let limited = cli(&url, &["show", &a]);
    assert_eq!(limited["version"], initial + 5);
    assert_eq!(limited["strikes"], 0);
    assert!(limited["claim"].is_null());
    let ongoing = cli(&url, &["show", &b]);
    assert!(ongoing["claim"].is_object());
    let history = agent_history(&url, &agent.id);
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
        .env("SHUNT_SERVER", &url)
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
                &url,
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
            &url,
            &claim_b,
            "complete",
            version(&url, &b),
            shunt::workflow::WORKFLOW_REVISION,
        )
        .error_for_status()
        .unwrap();

    change_parking(&url, &a, "resume", initial + 5);
    let mut stale = request.clone();
    stale["request"] = json!(Uuid::new_v4());
    assert!(!take(&stale).status().is_success());
    let current = candidate_a();
    assert_eq!(current["version"], initial + 6);
    assert_ne!(agent.claim(&url, &current), claim_a);
}

#[test]
fn manual_park_withdraws_external_work_until_resume_routes_it_again() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    install_routing_policy(
        &url,
        "package shunt.routing\ndestination := {\"kind\":\"external_actor\",\"actor\":\"tracer\"}",
    );
    let issue = new_issue(&url, "External work");
    let before = observed(&url, &issue);
    let queue_url = format!("{url}/v1/activity?snapshot=true");
    let mut watch = super::activity::stream(&queue_url);
    assert_eq!(frame(&mut watch)["issues"][0]["issue_id"], issue);

    let v = version(&url, &issue);
    change_parking(&url, &issue, "park", v);
    let exit = loop {
        let packet = frame(&mut watch);
        if packet["event"]["membership"] == "exited" {
            break packet;
        }
    };
    assert_eq!(exit["event"]["issue_id"], issue);
    assert!(exit["event"].get("issue_version").is_none());
    let detail = cli(&url, &["show", &issue]);
    assert_eq!(detail["manually_parked"], true);
    assert_eq!(detail["status"], "parked");
    assert_eq!(detail["hold_reason"], "manual_park");
    let mut empty = super::activity::stream(&queue_url);
    assert_eq!(frame(&mut empty)["issues"], json!([]));
    drop(empty);
    assert_eq!(
        actor_write(
            &url,
            &issue,
            "complete",
            EXTERNAL,
            &before,
            json!({"base_version":v+1})
        )
        .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(cli(&url, &["show", &issue]), detail);

    change_parking(&url, &issue, "resume", v + 1);
    let after = observed(&url, &issue);
    assert_ne!(before["route_decision"], after["route_decision"]);
    let entered = loop {
        let packet = frame(&mut watch);
        if packet["event"]["membership"] == "entered" {
            break packet;
        }
    };
    assert_eq!(entered["event"]["issue_id"], issue);
    assert_eq!(entered["event"]["issue_version"], v + 2);
    actor_write(
        &url,
        &issue,
        "complete",
        EXTERNAL,
        &after,
        json!({"base_version":v+2}),
    )
    .error_for_status()
    .unwrap();
    let done = cli(&url, &["show", &issue]);
    assert_eq!(done["workflow_state_category"], "terminal");
    assert_eq!(done["manually_parked"], false);
}

#[test]
fn a_held_restore_keeps_and_allows_manual_parks_before_activation() {
    let mut f = Fixture::new();
    let (server, url) = f.server("");
    install_agent_policy(&url);
    let before = new_issue(&url, "Denied in the captured snapshot");
    let later = new_issue(&url, "Preference can be added while held");
    change_parking(&url, &before, "park", version(&url, &before));
    let restored = restore_copy(&f, server);
    let (active, source) = f.server("");
    change_parking(&source, &later, "park", version(&source, &later));
    super::restore::stop_server(active);

    let receipt: Value =
        serde_json::from_slice(&fs::read(restored.join("restore-manifest.json")).unwrap()).unwrap();
    let id = receipt["restore"]["restore_id"].as_str().unwrap();
    f.db = restored.join("shunt.sqlite");
    let (_server, url) = f.server("");
    assert_eq!(cli(&url, &["show", &before])["manually_parked"], true);
    assert_eq!(cli(&url, &["show", &later])["manually_parked"], false);
    change_parking(&url, &later, "park", version(&url, &later));
    let held_version = version(&url, &later);
    assert_eq!(
        edit(
            &url,
            &format!("issues/{later}"),
            USER,
            "resume",
            held_version
        )
        .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(version(&url, &later), held_version);
    assert_no_available_work(&url);
    post(
        &format!("{url}/v1/restore"),
        USER,
        json!({"restore_id":id,"original_fenced":true}),
    )
    .error_for_status()
    .unwrap();
    for issue in [&before, &later] {
        assert_eq!(cli(&url, &["show", issue])["manually_parked"], true);
        assert!(cli(&url, &["show", issue])["claim"].is_null());
    }
    assert_no_available_work(&url);
    change_parking(&url, &later, "resume", version(&url, &later));
    let (_stream, launch) = super::declarations::launch_fixture(&url);
    let agent = Agent::registered(&launch);
    agent.start(&url).error_for_status().unwrap();
    let queue: Vec<Value> = agent
        .queue(&url, &agent.key)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0]["issue"], later);
}
