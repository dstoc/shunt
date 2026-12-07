use super::deployment::{NamedInstance, success};
use super::integration_key::{grant_actor_projects_with, register_actor_with};
use super::*;
use std::io::Read as _;

#[test]
fn disconnected_ci_accepts_only_the_current_pull_request_version() {
    const CHECK: &str = "3b9c46dd-26ec-47b5-9bdb-a980d13a2d6e";
    const ACCEPTED: &str = "44934cfd-f589-4a68-bc3b-e586ddb742d2";
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let url = instance.url.as_str();
    let owner = instance.owner.as_str();
    let (_, key) = register_actor_with(
        instance.instance_cli(),
        url,
        owner,
        "tracer",
        &root.path().join("integration.key"),
    );
    grant_actor_projects_with(url, owner, "tracer", &["default"]);
    instance.install_default_workflow(json!({
            "id":"771d1df4-3589-4c62-8cee-5eb68f0ca3e4",
            "name":"CI fixture","revision":13,"initial_state_id":CHECK,
            "states":[
                {"id":CHECK,"name":"Check","position":0,"category":"active"},
                {"id":ACCEPTED,"name":"Accepted","position":1,"category":"terminal"},
            ],
            "transitions":[{
                "id":"29eff6dd-a410-464c-a9cf-8bb4e77fd071","action":"checks-passed",
                "source_state_id":CHECK,"destination_state_id":ACCEPTED,
                "actors":[{"kind":"external","name":"tracer"}],
                "requirements":[{"kind":"pull_request","name":"review"}],
            }],
    }));
    instance.set_policy(
        1,
        r#"package shunt.routing
destination := {"kind":"external_actor","actor":"tracer"}"#,
    );

    let issue = instance.issue(&["create", "--title", "Check the pull request"]);
    let id = issue["issue_id"].as_str().unwrap();
    let attach = |base: &Value, reference: &str| {
        success(instance.cli().env("SHUNT_PROJECT", "work/default").args([
            "artifact",
            "attach",
            id,
            "review",
            "--pull-request",
            reference,
            "--base-version",
            &base.to_string(),
            "--request-id",
            &Uuid::new_v4().to_string(),
        ]))
    };
    let observe = |expected: &Value| {
        let mut view = Value::Null;
        wait_until(|| {
            let response = http()
                .get(format!(
                    "{url}/v1/integration/projects/default/issues/{id}/workflow"
                ))
                .bearer_auth(&key)
                .send()
                .unwrap();
            if !response.status().is_success() {
                return false;
            }
            view = response.json::<Value>().unwrap();
            view["version"] == *expected && view["available_actions"] == json!(["checks-passed"])
        });
        view
    };
    // Simulate two distinct pull request revisions without contacting a provider.
    let before = attach(
        &instance.issue(&["show", id])["version"],
        "https://example.invalid/pulls/41",
    );
    let observed = observe(&before["issue_version"]);
    let queue = format!("{url}/v1/projects/default/activity");
    let subscribe = || http().get(&queue).bearer_auth(&key);
    let mut feed = BufReader::new(subscribe().send().unwrap().error_for_status().unwrap());
    let token = feed
        .by_ref()
        .lines()
        .map(Result::unwrap)
        .find_map(|line| line.strip_prefix("id:").map(|id| id.trim().to_owned()))
        .expect("qualified activity cursor");
    let snapshot = frame(&mut feed);
    assert_eq!(snapshot["type"], "snapshot");
    assert_eq!(snapshot["issues"][0]["issue_id"], id);
    assert_eq!(snapshot["issues"][0]["version"], before["issue_version"]);
    drop(feed);

    let current = attach(&before["issue_version"], "https://example.invalid/pulls/42");
    assert_ne!(before["version_id"], current["version_id"]);
    let now = observe(&current["issue_version"]);
    assert_eq!(now["version"], current["issue_version"]);
    assert_eq!(
        now["artifact_gates"]["checks-passed"][0]["version_id"],
        current["version_id"]
    );

    let mut feed = BufReader::new(
        subscribe()
            .header("last-event-id", token)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap(),
    );
    let page = frame(&mut feed);
    assert_eq!(page["type"], "page");
    assert!(
        page["events"].as_array().unwrap().iter().any(|event| {
            event["issue_id"] == id
                && event["issue_version"] == current["issue_version"]
                && event["membership"] == "entered"
        }),
        "{page}"
    );
    drop(feed);

    let mut refreshed = BufReader::new(subscribe().send().unwrap().error_for_status().unwrap());
    assert_eq!(
        frame(&mut refreshed)["issues"][0]["version"],
        current["issue_version"]
    );
    drop(refreshed);

    let advance = |view: &Value, evidence: &Value| {
        transitions::post(
            &format!("{url}/v1/integration/projects/default/issues/{id}/transition/checks-passed"),
            &key,
            json!({
                "base_version":view["version"],
                "workflow_revision":view["workflow_revision"],
                "evidence_versions":[evidence],
            }),
        )
    };
    // Distinguish stale issue observation from a fresh observation still naming old evidence.
    assert_eq!(advance(&observed, &current["version_id"]).status(), 409);
    assert_eq!(advance(&now, &before["version_id"]).status(), 409);
    assert_eq!(observe(&current["issue_version"]), now);
    let receipt: Value = advance(&now, &current["version_id"])
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(receipt["workflow_state"], ACCEPTED);
    let state = instance.issue(&["show", id]);
    assert_eq!(
        state["transition_evidence"]["artifacts"][0]["version_id"],
        current["version_id"]
    );
}
