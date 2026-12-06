use super::blockers::new_default_issue;
use super::declarations::{install_agent_policy, launch_fixture};
use super::transitions::Agent;
use super::*;
use reqwest::blocking::Response;

fn endpoint(url: &str, project: &str, issue: &str) -> String {
    format!("{url}/v1/projects/{project}/issues/{issue}/activity")
}

fn open(
    path: &str,
    key: &str,
    agent: &Agent,
    execution: Uuid,
    snapshot: bool,
    after: Option<&str>,
) -> Response {
    let mut request = http().get(path).bearer_auth(key).query(&[
        ("run_id", agent.id.clone()),
        ("execution_id", execution.to_string()),
        ("snapshot", snapshot.to_string()),
    ]);
    if let Some(after) = after {
        request = request.query(&[("after", after)]);
    }
    request.send().unwrap()
}

fn comment_post(path: &str, base_version: i64, body: &str) -> Value {
    http()
        .post(path)
        .bearer_auth(USER)
        .json(&json!({"request_id":Uuid::new_v4(),"base_version":base_version,"body":body}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap()
}

fn comment(url: &str, issue: &str, body: &str) -> i64 {
    let view = default_issue_cli(url, &["show", issue]);
    let path = format!("{url}/v1/projects/default/issues/{issue}/comments");
    let result = comment_post(&path, view["version"].as_i64().unwrap(), body);
    result["issue_version"].as_i64().unwrap()
}

fn change(stream: &mut impl BufRead, phase: &str, issue: &str, kind: &str, version: i64) -> String {
    let message = frame(stream);
    assert_eq!(message["type"], phase, "{message}");
    let event = message["event"].as_object().unwrap();
    assert_eq!(
        event.keys().collect::<Vec<_>>(),
        [
            "issue_id",
            "issue_version",
            "kind",
            "timestamp",
            "workflow_state"
        ]
    );
    assert_eq!(event["issue_id"], issue);
    assert_eq!(event["issue_version"], version);
    assert_eq!(event["kind"], kind);
    let checkpoint = frame(stream);
    assert_eq!(checkpoint["type"], "checkpoint");
    assert_eq!(checkpoint["phase"], phase);
    checkpoint["through"].as_str().unwrap().to_owned()
}

#[test]
fn admitted_run_watches_one_issue_and_reconnects_until_execution_ends() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    install_agent_policy(&url);
    let issue = new_default_issue(&url, "watch issue");
    let other = new_default_issue(&url, "unrelated issue");
    let base = comment(&url, &issue, "before watch");
    let (_runner_stream, registered) = launch_fixture(&url);
    let agent = Agent::registered(&registered);
    let qualified = endpoint(&url, "default", &issue);
    let get =
        |path: &str, key: &str, execution, after| open(path, key, &agent, execution, false, after);
    assert_eq!(
        get(&qualified, &agent.key, agent.execution, None).status(),
        403
    );
    assert_eq!(agent.start(&url).status(), 204);
    assert_eq!(get(&qualified, USER, agent.execution, None).status(), 403);
    assert_eq!(
        get(&qualified, &agent.key, Uuid::new_v4(), None).status(),
        403
    );
    for foreign in [
        endpoint(&url, "other", &issue),
        endpoint(&url, "default", &Uuid::new_v4().to_string()),
    ] {
        assert_eq!(
            get(&foreign, &agent.key, agent.execution, None).status(),
            404
        );
    }
    for malformed in ["-1", "default%2F1"] {
        let status = get(
            &endpoint(&url, "auto", malformed),
            &agent.key,
            agent.execution,
            None,
        )
        .status();
        assert!(status.is_client_error() && status != 403, "{status}");
    }

    let response = open(
        &endpoint(&url, "auto", "1"),
        &agent.key,
        &agent,
        agent.execution,
        true,
        Some("0"),
    );
    assert_eq!(response.headers()["cache-control"], "no-store");
    let mut stream = BufReader::new(response.error_for_status().unwrap());
    let snapshot = frame(&mut stream);
    assert_eq!(snapshot["type"], "snapshot");
    assert_eq!(snapshot["issue"]["issue_id"], issue);
    assert_eq!(snapshot["issue"]["version"], base);
    assert_eq!(snapshot["issue"]["claimed"], false);
    assert!(
        snapshot["high_water"]
            .as_str()
            .unwrap()
            .parse::<i64>()
            .is_err()
    );
    change(&mut stream, "replay", &issue, "issue_created", 1);
    change(&mut stream, "replay", &issue, "comment_added", base);

    // Crossing another scan page cannot generate an unrelated checkpoint.
    let comment_path = format!("{url}/v1/projects/default/issues/{other}/comments");
    for base_version in 1..=70 {
        comment_post(&comment_path, base_version, "unrelated");
    }
    let version = comment(&url, &issue, "first live change");
    let checkpoint = change(&mut stream, "tail", &issue, "comment_added", version);
    drop(stream);
    for (path, token) in [
        (endpoint(&url, "default", &other), checkpoint.as_str()),
        (qualified.clone(), "42"),
        (qualified.clone(), &checkpoint[1..]),
    ] {
        assert_eq!(
            get(&path, &agent.key, agent.execution, Some(token)).status(),
            422
        );
    }

    let response = get(&qualified, &agent.key, agent.execution, Some(&checkpoint));
    let mut stream = BufReader::new(response.error_for_status().unwrap());
    assert_eq!(frame(&mut stream)["type"], "opened");
    let version = comment(&url, &issue, "after reconnect");
    change(&mut stream, "tail", &issue, "comment_added", version);

    agent.finish(
        &url,
        &json!({"process":{"status":"exited","code":0,"checkouts":[]},"usage":null}),
    );
    let mut remaining = Vec::new();
    std::io::Read::read_to_end(&mut stream, &mut remaining).unwrap();
    assert!(std::str::from_utf8(&remaining).unwrap().trim().is_empty());
    assert_eq!(
        get(&qualified, &agent.key, agent.execution, Some(&checkpoint)).status(),
        403
    );
}
