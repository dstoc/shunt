use super::blockers::{
    actor_complete, actor_observation, assert_no_available_work, new_issue, routing,
};
use super::declarations::{
    COMPLETE_FIRST, agent_history, availability_stream, connect_work, install_agent_policy,
};
use super::quarantine::{post, stop};
use super::*;
use std::io::Read;

fn set(url: &str, key: &str, base: i64, paused: bool) -> reqwest::blocking::Response {
    http()
        .put(format!("{url}/v1/project/pickup"))
        .bearer_auth(key)
        .json(&json!({"base_revision":base,"paused":paused}))
        .send()
        .unwrap()
}

fn project(url: &str, args: &[&str]) -> Value {
    let output = command()
        .env("SHUNT_USER_KEY", USER)
        .args(["--server", url, "project"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn events(fixture: &Fixture) -> Vec<(String, String, i64)> {
    Connection::open(&fixture.db)
        .unwrap()
        .prepare(
            "SELECT kind,project_id,project_pickup_revision FROM activity
             WHERE project_id IS NOT NULL AND actor='user' ORDER BY sequence",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn project_pause_fences_fresh_operations_and_preserves_exact_replay() {
    let fixture = Fixture::new();
    let (server, url) = fixture.server("");
    routing(&url, &["external work"]);
    let first = new_issue(&url, "first agent issue");
    let second = new_issue(&url, "second agent issue");
    let actor = new_issue(&url, "external work");
    let second_before = cli(&url, &["show", &second]);
    let actor_before = actor_observation(&url, &actor);
    let control = project(&url, &["show"]);
    assert_eq!(control["project_id"], "default");
    assert_eq!(control["paused"], false);
    assert_eq!(control["revision"], 1);
    for denied in [RUNNER, EXTERNAL] {
        assert_eq!(set(&url, denied, 1, true).status(), 403);
        assert_eq!(
            http()
                .get(format!("{url}/v1/project/pickup"))
                .bearer_auth(denied)
                .send()
                .unwrap()
                .status(),
            403
        );
    }
    let mut stream = availability_stream(&url, WAIT);
    let offer = frame(&mut stream);
    let registration = json!({"request":Uuid::new_v4(),"available":offer});
    let register = |body: &Value| post(&format!("{url}/v1/agent-launches"), RUNNER, body.clone());
    let paused = project(&url, &["pause", "--base-revision", "1"]);
    assert_eq!(paused["revision"], 2);
    assert_eq!(set(&url, USER, 1, true).json::<Value>().unwrap(), paused);
    assert_eq!(set(&url, USER, 1, false).status(), 409);
    assert_eq!(register(&registration).status(), 409);
    assert_eq!(
        cli(&url, &["show", &second])["hold_reason"],
        "project_pickup_paused"
    );
    assert_eq!(actor_observation(&url, &actor), actor_before);
    assert_eq!(actor_complete(&url, &actor, &actor_before).status(), 200);

    project(&url, &["resume", "--base-revision", "2"]);
    let assignment: Value = register(&registration)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let run = assignment["run_id"].as_str().unwrap();
    let key = assignment["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    assert_eq!(set(&url, key, 3, true).status(), 403);
    let start = |execution| {
        post(
            &format!("{url}/v1/runs/{run}/start"),
            key,
            json!({"execution_id":execution}),
        )
    };
    project(&url, &["pause", "--base-revision", "3"]);
    assert_eq!(register(&registration).json::<Value>().unwrap(), assignment);
    assert_eq!(start(execution).status(), 409);
    assert_eq!(agent_history(&url, run)["stop_pending"], false);

    project(&url, &["resume", "--base-revision", "4"]);
    assert_eq!(start(execution).status(), 204);
    let queue = || {
        http()
            .get(format!("{url}/v1/agents/{run}/queue"))
            .bearer_auth(key)
            .query(&[("execution_id", execution)])
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Vec<Value>>()
            .unwrap()
    };
    let candidates = queue();
    let claim_body = |issue: &str| {
        json!({"execution_id":execution,"request":Uuid::new_v4(),
        "candidate":candidates.iter().find(|candidate| candidate["issue"]==issue).unwrap()})
    };
    let pickup = |body: Value| post(&format!("{url}/v1/agents/{run}/claims"), key, body);
    let first_request = claim_body(&first);
    let second_request = claim_body(&second);
    let claim: String = pickup(first_request.clone())
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    project(&url, &["pause", "--base-revision", "5"]);
    assert_eq!(start(execution).status(), 204);
    assert_eq!(start(Uuid::new_v4()).status(), 403);
    assert!(queue().is_empty());
    assert_eq!(pickup(first_request).json::<String>().unwrap(), claim);
    assert_eq!(pickup(second_request).status(), 409);
    let candidate_after = cli(&url, &["show", &second]);
    assert_eq!(candidate_after["version"], second_before["version"]);
    assert!(candidate_after["claim"].is_null());
    let inspect: Value = http()
        .get(format!("{url}/v1/agents/{run}/claims/{claim}/workflow"))
        .bearer_auth(key)
        .query(&[("execution_id", execution)])
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(inspect["task"], "first agent issue");
    post(&format!("{url}/v1/agents/{run}/claims/{claim}/action"), key, json!({
        "execution_id":execution,"action":"complete",
        "body":{"base_version":inspect["version"],"workflow_revision":inspect["workflow_revision"]}
    })).error_for_status().unwrap();
    let finish = || {
        post(
            &format!("{url}/v1/runs/{run}/finish"),
            key,
            json!({"execution_id":execution,
        "report":{"process":{"status":"exited","code":0,"revision":fixture.revision}}}),
        )
    };
    let receipt: Value = finish().error_for_status().unwrap().json().unwrap();
    assert_eq!(receipt["outcome"], "progress");
    assert_eq!(finish().json::<Value>().unwrap(), receipt);
    stop(&url, run, &execution.to_string());
    let history = agent_history(&url, run);
    assert_eq!(history["claims"].as_array().unwrap().len(), 1);
    assert_eq!(history["claims"][0]["outcome"], "transitioned");
    assert_eq!(history["stop_pending"], false);
    assert_eq!(set(&url, USER, 1, true).status(), 409);
    drop(stream);
    assert_no_available_work(&url);
    activity::stop_activity_server(server);
    assert_eq!(
        events(&fixture),
        ["paused", "resumed", "paused", "resumed", "paused"]
            .into_iter()
            .enumerate()
            .map(|(i, kind)| (
                format!("project_pickup_{kind}"),
                "default".into(),
                i as i64 + 2
            ))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        Connection::open(&fixture.db)
            .unwrap()
            .query_row("SELECT count(*) FROM runs", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[test]
fn project_pause_rolls_back_when_activity_cannot_be_written() {
    let fixture = Fixture::new();
    let (server, url) = fixture.server("");
    let before = project(&url, &["show"]);
    activity::stop_activity_server(server);
    fail_activity(&fixture.db, "project_pickup_paused");

    let (server, url) = fixture.server("");
    assert_eq!(set(&url, USER, 1, true).status(), 500);
    assert_eq!(project(&url, &["show"]), before);
    activity::stop_activity_server(server);
    assert!(events(&fixture).is_empty());
}

#[test]
fn pickup_pause_and_restore_hold_release_independently() {
    let mut fixture = Fixture::new();
    let (server, url) = fixture.server("");
    install_agent_policy(&url);
    let issue = new_issue(&url, "eligible after both holds clear");
    let agent = blockers::Agent::start(&url);
    agent.finish(&url, &fixture.revision, 0);
    let paused = project(&url, &["pause", "--base-revision", "1"]);
    let run = agent.id().to_owned();
    let execution = agent.execution.to_string();
    drop(agent);
    fixture.db = restore::restore_copy(&fixture, server).join("shunt.sqlite");

    assert_eq!(events(&fixture).len(), 1);
    let (_server, url) = fixture.server("");
    assert_eq!(project(&url, &["show"]), paused);
    let hold = http()
        .get(format!("{url}/v1/restore"))
        .bearer_auth(USER)
        .send()
        .unwrap()
        .json::<Value>()
        .unwrap()["restore_id"]
        .clone();
    let activate = || {
        post(
            &format!("{url}/v1/restore"),
            USER,
            json!({"restore_id":hold,"original_fenced":true}),
        )
    };
    assert_eq!(activate().status(), 409);
    project(&url, &["resume", "--base-revision", "2"]);
    assert_no_available_work(&url);
    assert_eq!(activate().status(), 409);
    project(&url, &["pause", "--base-revision", "3"]);
    stop(&url, &run, &execution);
    assert_eq!(activate().status(), 200);
    assert_eq!(project(&url, &["show"])["paused"], true);

    let calls = fixture.root.path().join("calls");
    let mut observer = connect_work(
        &url,
        RUNNER,
        &serde_json::to_value(shunt::runner_declaration::Declaration::local_command()).unwrap(),
        WAIT,
    );
    let _runner = run_runner(&url, COMPLETE_FIRST, &[&calls]);
    let mut frames = String::new();
    observer.read_to_string(&mut frames).unwrap();
    assert!(frames.contains("superseded") && !frames.contains("data:"));
    assert!(!calls.exists());
    assert!(cli(&url, &["show", &issue])["claim"].is_null());
    project(&url, &["resume", "--base-revision", "4"]);
    let marker = calls.with_extension("run");
    wait_until(|| marker.exists());
    let run = fs::read_to_string(marker).unwrap();
    wait_until(|| {
        let history = agent_history(&url, run.trim());
        history["settlement"]["outcome"] == "progress" && history["stop_pending"] == false
    });
    assert_eq!(
        agent_history(&url, run.trim())["claims"][0]["issue_id"],
        issue
    );
    assert_eq!(fs::read_to_string(calls).unwrap(), "invoked\n");
}
