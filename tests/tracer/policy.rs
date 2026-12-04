use super::activity::{actor_queue, queue_frame};
use super::blockers::assert_no_available_work;
use super::declarations::{agent_history, launch_fixture};
use super::transitions::Agent;
use super::*;
use shunt::workflow::WorkflowStateId;

const ROUTES: &str = r#"package shunt.routing
destination := {"kind":"unrecognized"} if input.issue.task == "invalid result"
destination := {"kind":"external_actor","actor":"tracer"} if input.issue.task == "ready for actor"
destination := {"kind":"agent"} if input.issue.task == "eligible"
"#;

#[test]
fn replace_policy_routes_each_ready_issue_and_preserves_the_claim_through_restart() {
    let f = Fixture::new();
    let (server, url) = f.server("frozen guidance");
    let api = http();
    let get = |url: &str, key: &str| {
        api.get(format!("{url}/v1/policy"))
            .bearer_auth(key)
            .send()
            .unwrap()
    };
    let put = |key, revision, source| {
        api.put(format!("{url}/v1/policy"))
            .bearer_auth(key)
            .json(&json!({"base_revision":revision,"source":source}))
            .send()
            .unwrap()
    };
    let original: Value = get(&url, USER).error_for_status().unwrap().json().unwrap();
    assert_eq!(original["revision"], 1);
    assert_eq!(original["source"], "");
    for key in [RUNNER, EXTERNAL] {
        assert_eq!(get(&url, key).status(), 403);
        assert_eq!(put(key, 1, ROUTES).status(), 403);
    }
    let oversized = " ".repeat(16 * 1024 + 1);
    for rejected in ["package shunt.routing\ndestination :=", &oversized] {
        assert_eq!(put(USER, 1, rejected).status(), 422);
        assert_eq!(get(&url, USER).json::<Value>().unwrap(), original);
    }
    let create = |task| {
        cli(&url, &["create", "--task", task])["issue_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let error = create("invalid result");
    let waiting = create("ready for actor");
    let eligible = create("eligible");
    for issue in [&eligible, &waiting] {
        let view = cli(&url, &["show", issue]);
        assert_eq!(view["status"], "ready");
        assert_eq!(view["hold_reason"], "missing_policy");
        assert!(view["claim"].is_null());
    }
    let (watch, frames) = actor_queue(&url, &["--snapshot"]);
    let snapshot = queue_frame(&frames);
    assert_eq!(snapshot["type"], "snapshot");
    assert_eq!(snapshot["issues"], json!([]));
    assert_no_available_work(&url);
    drop(watch);

    let installed: Value = put(USER, 1, ROUTES)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(installed, json!({"revision":2,"source":ROUTES}));
    assert_eq!(put(USER, 1, ROUTES).status(), 409);
    wait_until(|| cli(&url, &["show", &error])["hold_reason"] == "route_invalid");
    wait_until(|| super::transitions::inspect(&url, &waiting)["route_decision"].is_string());
    assert!(cli(&url, &["show", &eligible])["claim"].is_null());

    let (stream, registration) = launch_fixture(&url);
    let agent = Agent::registered(&registration);
    assert_eq!(get(&url, &agent.key).status(), 403);
    assert_eq!(put(&agent.key, 2, ROUTES).status(), 403);
    assert_eq!(agent.start(&url).status(), 204);
    let launch = |url: &str| -> Value {
        api.get(agent.path(url, "launch"))
            .bearer_auth(&agent.key)
            .query(&[("execution_id", agent.execution)])
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    let frozen = launch(&url);
    assert_eq!(frozen["launch"]["guidance"], "frozen guidance");
    assert_eq!(frozen["launch"]["model"], registration["model"]);
    assert_eq!(frozen["launch"]["effort"], registration["effort"]);
    let queue: Vec<Value> = agent
        .queue(&url, &agent.key)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0]["issue"], eligible);
    let claim = agent.claim(&url, &queue[0]);
    let original_claim = cli(&url, &["show", &eligible])["claim"].clone();

    let malformed =
        "package shunt.routing\ndestination := {\"kind\":\"agent\",\"model\":\"local-command\"}";
    let replacement: Value = put(USER, 2, malformed)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    wait_until(|| cli(&url, &["show", &waiting])["hold_reason"] == "route_invalid");
    assert_eq!(cli(&url, &["show", &eligible])["claim"], original_claim);
    assert_eq!(launch(&url), frozen);
    drop(stream);
    drop(server);

    let (server, url) = f.server("changed guidance");
    assert_eq!(get(&url, USER).json::<Value>().unwrap(), replacement);
    assert_eq!(cli(&url, &["show", &eligible])["claim"], original_claim);
    assert_eq!(launch(&url), frozen);
    let receipt: Value = agent
        .action(
            &url,
            &claim,
            "complete",
            queue[0]["version"].as_i64().unwrap(),
            shunt::workflow::WORKFLOW_REVISION,
        )
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(receipt["state"], WorkflowStateId::DONE.as_str());
    let report = json!({"process":{"status":"exited","code":0,"revision":f.revision},"usage":null});
    assert_eq!(agent.finish(&url, &report)["outcome"], "progress");
    agent.stop(&url, agent.execution);
    assert_eq!(agent_history(&url, &agent.id)["claims"][0]["id"], claim);
    drop(server);
    let db = Connection::open(&f.db).unwrap();
    for unrelated in [error, waiting] {
        let affected: i64 = db
            .query_row(
                "SELECT count(*) FROM claims WHERE issue_id=?",
                [&unrelated],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(affected, 0);
    }
}
