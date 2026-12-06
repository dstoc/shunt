use super::*;
use std::io::Read as _;

#[test]
fn disconnected_ci_accepts_only_the_current_pull_request_version() {
    const CHECK: &str = "3b9c46dd-26ec-47b5-9bdb-a980d13a2d6e";
    const ACCEPTED: &str = "44934cfd-f589-4a68-bc3b-e586ddb742d2";
    let fixture = Fixture::new();
    let definition = fixture.root.path().join("ci-workflow.json");
    fs::write(
        &definition,
        json!({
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
        })
        .to_string(),
    )
    .unwrap();
    let (_server, url) = fixture.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    select_fixture_definition(&url, &definition);
    activity::install_policy(
        &url,
        r#"package shunt.routing
destination := {"kind":"external_actor","actor":"tracer"}"#,
    );

    let issue = cli(&url, &["create", "--title", "Check the pull request"]);
    let id = issue["issue_id"].as_str().unwrap();
    let attach = |base: &Value, reference: &str| {
        let result = command()
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_PROJECT", "default")
            .env("SHUNT_SERVER", &url)
            .args([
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
            ])
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        serde_json::from_slice::<Value>(&result.stdout).unwrap()
    };
    // Simulate two distinct pull request revisions without contacting a provider.
    let before = attach(
        &cli(&url, &["show", id])["version"],
        "https://example.invalid/pulls/41",
    );
    let observed = transitions::observed(&url, id);
    let queue = format!("{url}/v1/projects/default/activity");
    let subscribe = || http().get(&queue).bearer_auth(EXTERNAL);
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
    let now = transitions::observed(&url, id);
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
            EXTERNAL,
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
    assert_eq!(transitions::observed(&url, id), now);
    let receipt: Value = advance(&now, &current["version_id"])
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(receipt["workflow_state"], ACCEPTED);
    let state = cli(&url, &["show", id]);
    assert_eq!(
        state["transition_evidence"]["artifacts"][0]["version_id"],
        current["version_id"]
    );
}
