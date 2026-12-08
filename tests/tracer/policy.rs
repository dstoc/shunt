use super::activity::{queue_frame, watch_frames};
use super::blockers::assert_no_offer;
use super::deployment::NamedInstance;
use super::integration_key::{grant_actor_projects_with, register_actor_with};
use super::restore::stop_server;
use super::transitions::Agent;
use super::*;
use shunt::workflow::WorkflowStateId;

const ROUTES: &str = r#"package shunt.routing
destination := {"kind":"unrecognized"} if input.issue.task == "invalid result"
destination := {"kind":"external_actor","actor":"tracer"} if input.issue.task == "ready for actor"
destination := {"kind":"agent","pairs":[{"model":"local-command","effort":"fixed"}]} if input.issue.task == "eligible"
"#;

#[test]
fn replace_policy_routes_each_ready_issue_and_preserves_the_claim_through_restart() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let origin = &instance.origin;
    register_fixture_runner_as(origin, &instance.owner, RUNNER).unwrap();
    let (_, integration) = register_actor_with(
        instance.instance_cli(),
        url,
        &instance.owner,
        "tracer",
        &root.path().join("integration.key"),
    );
    grant_actor_projects_with(url, &instance.owner, "tracer", &["default"]);
    let prompt = Uuid::new_v4();
    instance.write_prompt(prompt, 0, "frozen guidance");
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
    let original: Value = get(url, &instance.owner)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(original["revision"], 1);
    assert_eq!(original["source"], "");
    for key in [RUNNER, integration.as_str()] {
        assert_eq!(get(url, key).status(), 403);
        assert_eq!(put(key, 1, ROUTES).status(), 403);
    }
    let oversized = " ".repeat(16 * 1024 + 1);
    for rejected in ["package shunt.routing\ndestination :=", &oversized] {
        assert_eq!(put(&instance.owner, 1, rejected).status(), 422);
        assert_eq!(get(url, &instance.owner).json::<Value>().unwrap(), original);
    }
    let create = |task| {
        instance.issue(&["create", "--title", task])["issue_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let error = create("invalid result");
    let waiting = create("ready for actor");
    let eligible = create("eligible");
    for issue in [&eligible, &waiting] {
        let view = instance.issue(&["show", issue]);
        assert_eq!(view["status"], "ready");
        assert_eq!(view["hold_reason"], "missing_policy");
        assert!(view["claim"].is_null());
    }
    let mut watch = instance.cli();
    watch
        .env("SHUNT_API_KEY", &integration)
        .env("SHUNT_PROJECT", "work/default")
        .args(["issue", "watch", "--queue", "--snapshot"]);
    let (watch, frames) = watch_frames(watch);
    let snapshot = queue_frame(&frames);
    assert_eq!(snapshot["type"], "snapshot");
    assert_eq!(snapshot["issues"], json!([]));
    assert_no_offer(instance.availability(RUNNER, Duration::from_millis(250)));
    drop(watch);

    let installed: Value = put(&instance.owner, 1, ROUTES)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(installed, json!({"revision":2,"source":ROUTES}));
    assert_eq!(put(&instance.owner, 1, ROUTES).status(), 409);
    wait_until(|| instance.issue(&["show", &error])["hold_reason"] == "route_invalid");
    wait_until(|| {
        api.get(format!(
            "{url}/v1/integration/projects/default/issues/{waiting}/workflow"
        ))
        .bearer_auth(&integration)
        .send()
        .unwrap()
        .status()
        .is_success()
    });
    assert!(instance.issue(&["show", &eligible])["claim"].is_null());

    let (stream, registration) = instance.launch_default_agent();
    let agent = Agent::registered(&registration);
    assert_eq!(get(url, &agent.key).status(), 403);
    assert_eq!(put(&agent.key, 2, ROUTES).status(), 403);
    assert_eq!(agent.start(origin).status(), 204);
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
    let frozen = launch(origin);
    assert!(
        frozen["context"]["instructions"]
            .as_str()
            .unwrap()
            .contains("frozen guidance")
    );
    assert_eq!(frozen["launch"]["model"], registration["model"]);
    assert_eq!(frozen["launch"]["effort"], registration["effort"]);
    let queue: Vec<Value> = agent
        .queue(origin, &agent.key)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0]["issue"], eligible);
    let claim = agent.claim(origin, &queue[0]);
    let original_claim = instance.issue(&["show", &eligible])["claim"].clone();

    let malformed =
        "package shunt.routing\ndestination := {\"kind\":\"agent\",\"model\":\"local-command\"}";
    let replacement: Value = put(&instance.owner, 2, malformed)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    wait_until(|| instance.issue(&["show", &waiting])["hold_reason"] == "route_invalid");
    assert_eq!(
        instance.issue(&["show", &eligible])["claim"],
        original_claim
    );
    assert_eq!(launch(origin), frozen);
    drop(stream);
    drop(server);

    let (server, instance) = instance.reopen();
    let url = &instance.url;
    let origin = &instance.origin;
    instance.write_prompt(prompt, 1, "changed guidance");
    assert_eq!(
        get(url, &instance.owner).json::<Value>().unwrap(),
        replacement
    );
    assert_eq!(
        instance.issue(&["show", &eligible])["claim"],
        original_claim
    );
    assert_eq!(launch(origin), frozen);
    let receipt: Value = agent
        .action(
            origin,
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
    let report = json!({"process":{"status":"exited","code":0,"checkouts":[]},"usage":null});
    assert_eq!(agent.finish(origin, &report)["outcome"], "progress");
    agent.stop(origin, agent.execution);
    assert_eq!(instance.history(&agent.id)["claims"][0]["id"], claim);
    stop_server(server);
    let db = Connection::open(instance.database()).unwrap();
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
