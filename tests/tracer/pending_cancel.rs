use super::blockers::{issue_activity, new_issue};
use super::declarations::{agent_history, claim_fixture, install_agent_policy, launch_fixture};
use super::quarantine::{post, stop};
use super::restore::restore_copy;
use super::usage_export::export;
use super::*;

fn start(url: &str, offer: &Value, execution: &str) -> reqwest::blocking::Response {
    let id = offer["run_id"].as_str().unwrap();
    post(
        &format!("{url}/v1/runs/{id}/start"),
        offer["run_key"].as_str().unwrap(),
        json!({"execution_id": execution}),
    )
}

fn cancel(url: &str, id: &str, key: &str) -> u16 {
    post(&format!("{url}/v1/agents/{id}/cancel"), key, Value::Null)
        .status()
        .as_u16()
}

fn revoke(url: &str, issue: &str, claim: &str, key: &str) -> u16 {
    post(
        &format!("{url}/v1/issues/{issue}/claims/{claim}/revoke"),
        key,
        Value::Null,
    )
    .status()
    .as_u16()
}

fn owner_command(url: &str, args: &[&str]) {
    let out = command()
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", url)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty());
}

#[test]
fn owner_agent_inventory_tracks_occupied_slots() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let route = format!("{url}/v1/agents");
    let list = || -> Value {
        http()
            .get(&route)
            .bearer_auth(USER)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    assert_eq!(list(), json!([]));

    install_agent_policy(&url);
    new_issue(&url, "track the owned runner slot");
    let (_stream, registration) = launch_fixture(&url);
    let run = registration["run_id"].as_str().unwrap();
    let key = registration["run_key"].as_str().unwrap();
    let history = agent_history(&url, run);
    let expected = |status| {
        json!([{
            "run_id":run,
            "project_id":history["project_id"],
            "workflow":history["workflow"],
            "state":history["state"],
            "runner":history["runner"],
            "model":history["model"],
            "effort":history["effort"],
            "status":status
        }])
    };
    assert_eq!(list(), expected("assigned"));

    let execution = Uuid::new_v4().to_string();
    assert_eq!(start(&url, &registration, &execution).status(), 204);
    assert_eq!(list(), expected("running"));

    assert_eq!(http().get(&route).send().unwrap().status(), 403);
    for forbidden in [RUNNER, EXTERNAL, key, "sk-shu-unrecognized"] {
        let response = http().get(&route).bearer_auth(forbidden).send().unwrap();
        assert_eq!(response.status(), 403);
        assert!(!response.text().unwrap().contains(run));
    }
    let out = command()
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", &url)
        .args(["agent", "list"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap(),
        expected("running")
    );

    owner_command(&url, &["agent", "cancel", run]);
    assert_eq!(list(), expected("stop_pending"));
    stop(&url, run, &execution);
    assert_eq!(list(), json!([]));
    assert_eq!(agent_history(&url, run)["phase"], "settled");
}

#[test]
fn exact_revocation_keeps_the_agent_and_other_claim_live() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    install_agent_policy(&url);
    let first = new_issue(&url, "revoke exact claim");
    let second = new_issue(&url, "keep another claim live");
    let (_stream, registration) = launch_fixture(&url);
    let run = registration["run_id"].as_str().unwrap();
    let key = registration["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    assert_eq!(
        start(&url, &registration, &execution.to_string()).status(),
        204
    );
    let first_claim = claim_fixture(&url, run, key, execution);
    wait_until(|| cli(&url, &["show", &second])["hold_reason"].is_null());
    let second_claim = claim_fixture(&url, run, key, execution);
    let before = cli(&url, &["show", &first]);
    for key in [RUNNER, EXTERNAL, key] {
        assert_eq!(revoke(&url, &first, &first_claim, key), 403);
    }
    assert_eq!(revoke(&url, &second, &first_claim, USER), 404);
    let qualified = |project, key| {
        post(
            &format!("{url}/v1/projects/{project}/issues/{first}/claims/{first_claim}/revoke"),
            key,
            Value::Null,
        )
        .status()
    };
    assert_eq!(qualified("unknown", USER), 404);
    for key in [RUNNER, EXTERNAL, key] {
        assert_eq!(qualified("default", key), 403);
    }
    owner_command(
        &url,
        &["issue", "revoke", "default/1", "--claim", &first_claim],
    );
    assert_eq!(qualified("default", USER), 204);
    assert_eq!(qualified("unknown", USER), 404);
    assert_eq!(revoke(&url, &first, &first_claim, USER), 204);
    let current = cli(&url, &["show", &first]);
    let old_version = before["version"].as_i64().unwrap();
    let new_version = old_version + 1;
    assert_eq!(current["version"], new_version);
    assert!(current["claim"].is_null());
    for field in ["strikes", "state_entry_version", "workflow_state", "task"] {
        assert_eq!(current[field], before[field]);
    }
    let stale_edit = http()
        .patch(format!("{url}/v1/issues/{first}"))
        .bearer_auth(USER)
        .json(&json!({"base_version":old_version,"task":"stale owner edit"}))
        .send()
        .unwrap();
    assert_eq!(stale_edit.status(), 409);
    assert!(stale_edit.text().unwrap().contains("stale issue version"));
    assert_eq!(cli(&url, &["show", &second])["claim"]["id"], second_claim);
    let events = issue_activity(&url, &first, 0);
    let event: Vec<_> = events
        .iter()
        .filter(|event| event["kind"] == "claim_revoked")
        .collect();
    assert_eq!(event.len(), 1);
    assert_eq!(event[0]["actor"], "user");
    assert_eq!(event[0]["claim_id"], first_claim);
    assert_eq!(event[0]["issue_version"], new_version);
    let act = |claim: &str| {
        post(
            &format!("{url}/v1/agents/{run}/claims/{claim}/action"),
            key,
            json!({"execution_id":execution,"action":"complete","body":{"base_version":1,"workflow_revision":shunt::workflow::WORKFLOW_REVISION}}),
        )
    };
    assert_eq!(act(&first_claim).status(), 409);
    assert_eq!(act(&second_claim).status(), 200);
    wait_until(|| cli(&url, &["show", &first])["hold_reason"].is_null());
    let renewed = claim_fixture(&url, run, key, execution);
    assert_ne!(renewed, first_claim);
    assert_eq!(revoke(&url, &first, &first_claim, USER), 204);
    let reclaimed = cli(&url, &["show", &first]);
    assert_eq!(reclaimed["claim"]["id"], renewed);
    assert_eq!(reclaimed["version"], new_version);
    assert_eq!(
        reclaimed["state_entry_version"],
        before["state_entry_version"]
    );
    assert_eq!(reclaimed["title"], before["title"]);
    let events = issue_activity(&url, &first, 0);
    let acquisitions: Vec<_> = events
        .iter()
        .filter(|event| event["kind"] == "issue_claimed")
        .map(|event| {
            (
                event["claim_id"].as_str().unwrap(),
                event["issue_version"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        acquisitions,
        [
            (first_claim.as_str(), old_version),
            (renewed.as_str(), new_version)
        ]
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event["kind"] == "claim_revoked")
            .count(),
        1
    );

    let peer = new_issue(&url, "peer relation projection");
    assert_eq!(
        http()
            .put(format!("{url}/v1/issues/{peer}/blockers/{first}"))
            .bearer_auth(key)
            .query(&[
                ("run_id", run),
                ("execution_id", &execution.to_string()),
                ("claim_id", &renewed)
            ])
            .send()
            .unwrap()
            .status(),
        204
    );
    for issue in [&peer, &first] {
        let projection = issue_activity(&url, issue, 0)
            .into_iter()
            .find(|event| event["kind"] == "blocking_relations_added")
            .unwrap();
        assert!(projection.get("claim_id").is_none());
        if issue == &peer {
            assert!(projection["run_id"].is_null());
        }
    }
}

#[test]
fn owner_replay_requires_revoked_outcome_and_same_issue_run_event() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    install_agent_policy(&url);
    let issue = new_issue(&url, "claim to check for replay");
    let peer = new_issue(&url, "wrong event issue");
    let (stream, registration) = launch_fixture(&url);
    let run = registration["run_id"].as_str().unwrap();
    let key = registration["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    assert_eq!(
        start(&url, &registration, &execution.to_string()).status(),
        204
    );
    let claim = claim_fixture(&url, run, key, execution);
    drop(stream);
    drop(server);
    let db = Connection::open(&f.db).unwrap();
    db.execute(
        "INSERT INTO activity(kind,actor,issue_id,run_id,claim_id,workflow_state,issue_version)
         VALUES('claim_revoked','user',?,?,?,?,1)",
        rusqlite::params![issue, run, claim, WorkflowStateId::IMPLEMENT.as_str()],
    )
    .unwrap();
    drop(db);
    let (server, url) = f.server("");
    assert_eq!(revoke(&url, &issue, &claim, USER), 409);
    assert_eq!(cli(&url, &["show", &issue])["claim"]["id"], claim);
    drop(server);

    let db = Connection::open(&f.db).unwrap();
    db.execute("UPDATE claims SET outcome='revoked' WHERE id=?", [&claim])
        .unwrap();
    db.execute(
        "UPDATE activity SET issue_id=? WHERE kind='claim_revoked'",
        [&peer],
    )
    .unwrap();
    drop(db);
    let (server, url) = f.server("");
    assert_eq!(revoke(&url, &issue, &claim, USER), 409);
    drop(server);

    let db = Connection::open(&f.db).unwrap();
    assert_eq!(
        db.execute(
            "INSERT INTO runs(id,agent_launch_request,agent_workflow,agent_state,agent_project,
                              runner,seed_id,launch,assignment_deadline,recovery)
             SELECT 'other','second',agent_workflow,agent_state,agent_project,
                    runner,seed_id,launch,assignment_deadline,'launch_timeout'
             FROM runs WHERE id=?",
            [run],
        )
        .unwrap(),
        1
    );
    db.execute(
        "UPDATE activity SET issue_id=?,run_id='other' WHERE kind='claim_revoked'",
        [&issue],
    )
    .unwrap();
    drop(db);
    let (_server, url) = f.server("");
    assert_eq!(revoke(&url, &issue, &claim, USER), 409);
}

#[test]
fn cancelled_agent_requires_exact_stop_after_restart_and_held_restore() {
    let mut f = Fixture::new();
    let (server, url) = f.server("");
    install_agent_policy(&url);
    let first = new_issue(&url, "first release");
    let second = new_issue(&url, "second release");
    let (stream, registration) = launch_fixture(&url);
    let run = registration["run_id"].as_str().unwrap();
    let key = registration["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    assert_eq!(
        start(&url, &registration, &execution.to_string()).status(),
        204
    );
    claim_fixture(&url, run, key, execution);
    wait_until(|| cli(&url, &["show", &second])["hold_reason"].is_null());
    claim_fixture(&url, run, key, execution);
    for key in [RUNNER, EXTERNAL, key] {
        assert_eq!(cancel(&url, run, key), 403);
    }
    owner_command(&url, &["agent", "cancel", run]);
    assert_eq!(cancel(&url, run, USER), 204);
    let history = agent_history(&url, run);
    assert_eq!(history["recovery"], "cancelled");
    assert_eq!(history["stop_pending"], true);
    assert!(history["settlement"].is_null());
    let claims = history["claims"].as_array().unwrap();
    assert_eq!(claims.len(), 2);
    assert!(claims.iter().all(|claim| claim["outcome"] == "revoked"));
    for issue in [&first, &second] {
        let current = cli(&url, &["show", issue]);
        assert_eq!(current["strikes"], 0);
        assert_eq!(
            current["workflow_state"],
            WorkflowStateId::IMPLEMENT.as_str()
        );
        let events = issue_activity(&url, issue, 0);
        assert_eq!(
            events
                .iter()
                .filter(|e| e["kind"] == "claim_revoked")
                .count(),
            1
        );
    }
    let late = |url: &str| {
        post(
            &format!("{url}/v1/runs/{run}/finish"),
            key,
            json!({"execution_id":execution,"report":{
                "process":{"status":"exited","code":7,"checkouts":[]},
                "usage":{"input_tokens":99}
            }}),
        )
    };
    assert_eq!(late(&url).status(), 403);
    assert_eq!(
        start(&url, &registration, &execution.to_string()).status(),
        403
    );
    drop(stream);
    let window = |url| export(url, "0", "9223372036854775807", None);
    let exported = window(&url);
    assert_eq!(exported["items"].as_array().unwrap().len(), 1);
    assert_eq!(exported["items"][0]["recovery"], "cancelled");
    assert_eq!(exported["items"][0]["run_id"], run);
    assert!(exported["items"][0]["usage"].is_null());

    f.db = restore_copy(&f, server).join("shunt.sqlite");
    let (_server, url) = f.server("");
    assert_eq!(cancel(&url, run, USER), 204);
    assert_eq!(late(&url).status(), 403);
    assert_eq!(agent_history(&url, run), history);
    let observe = |execution_id| {
        post(
            &format!("{url}/v1/runs/{run}/ownership"),
            RUNNER,
            json!({"execution_id":execution_id,"observation":"live"}),
        )
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .unwrap()
    };
    assert_eq!(observe(execution), "stop");
    stop(&url, run, &Uuid::new_v4().to_string());
    assert_eq!(agent_history(&url, run)["stop_pending"], true);
    stop(&url, run, &execution.to_string());
    assert_eq!(agent_history(&url, run)["stop_pending"], false);
    assert_eq!(window(&url), exported);
}

#[test]
fn cancel_and_admission_keep_the_winning_ownership_fence() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    install_agent_policy(&url);
    let id = new_issue(&url, "still eligible after cancellation");
    let (mut stream, registration) = launch_fixture(&url);
    let run = registration["run_id"].as_str().unwrap();
    let execution = Uuid::new_v4().to_string();
    let barrier = std::sync::Barrier::new(2);
    let (admit, canceled) = thread::scope(|scope| {
        let admit = scope.spawn(|| {
            barrier.wait();
            start(&url, &registration, &execution).status().as_u16()
        });
        let canceled = scope.spawn(|| {
            barrier.wait();
            cancel(&url, run, USER)
        });
        (admit.join().unwrap(), canceled.join().unwrap())
    });
    assert_eq!(canceled, 204);
    assert!([204, 403].contains(&admit));
    assert_eq!(agent_history(&url, run)["stop_pending"], admit == 204);
    assert!(cli(&url, &["show", &id])["claim"].is_null());
    if admit == 204 {
        stop(&url, run, &execution);
    }
    let available = frame(&mut stream);
    let next: Value = declarations::register(&url, Uuid::new_v4(), &available)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_ne!(next["run_id"], run);
    assert_eq!(cancel(&url, run, USER), 204);
    assert!(agent_history(&url, next["run_id"].as_str().unwrap())["recovery"].is_null());
}

#[test]
fn failed_cancellation_event_rolls_back_claim_and_run_state() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    install_agent_policy(&url);
    let id = new_issue(&url, "cancel transaction");
    let (stream, registration) = launch_fixture(&url);
    let run = registration["run_id"].as_str().unwrap();
    let key = registration["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    assert_eq!(
        start(&url, &registration, &execution.to_string()).status(),
        204
    );
    let claim = claim_fixture(&url, run, key, execution);
    drop(stream);
    drop(server);
    fail_activity(&f.db, "agent_cancelled");
    let (server, url) = f.server("");
    assert_eq!(cancel(&url, run, USER), 500);
    assert_eq!(cli(&url, &["show", &id])["claim"]["id"], claim);
    let history = agent_history(&url, run);
    assert_eq!(history["stop_pending"], true);
    assert!(history["recovery"].is_null());
    let events = issue_activity(&url, &id, 0);
    assert!(!events.iter().any(|e| e["kind"] == "claim_revoked"));
    drop(server);
    Connection::open(&f.db)
        .unwrap()
        .execute_batch("DROP TRIGGER injected_failure")
        .unwrap();
    let (_server, url) = f.server("");
    let report = json!({"execution_id":execution,"report":{
        "process":{"status":"exited","code":0,"checkouts":[]},"usage":null
    }});
    let route = format!("{url}/v1/runs/{run}/finish");
    let finished: Value = post(&route, key, report.clone())
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(cancel(&url, run, USER), 409);
    assert_eq!(
        post(&route, key, report)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        finished
    );
}
