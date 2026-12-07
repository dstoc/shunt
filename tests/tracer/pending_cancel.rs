use super::blockers::issue_activity_as;
use super::declarations::claim_fixture;
use super::deployment::{NamedInstance, success};
use super::integration_key::register_actor_with;
use super::quarantine::{post, stop};
use super::restore::stop_server;
use super::*;

fn issue_id(instance: &NamedInstance, title: &str) -> String {
    instance.issue(&["create", "--title", title])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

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

fn owner_command(instance: &NamedInstance, args: &[&str]) {
    let mut cli = if args.first() == Some(&"agent") {
        instance.instance_cli()
    } else {
        instance.cli()
    };
    let out = cli.args(args).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty());
}

#[test]
fn owner_agent_inventory_tracks_occupied_slots() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let url = &instance.url;
    let origin = &instance.origin;
    let owner = &instance.owner;
    let (_, integration) = register_actor_with(
        instance.instance_cli(),
        url,
        owner,
        "tracer",
        &root.path().join("integration.key"),
    );
    let route = format!("{url}/v1/agents");
    let list = || -> Value {
        http()
            .get(&route)
            .bearer_auth(owner)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    assert_eq!(list(), json!([]));

    issue_id(&instance, "track the owned runner slot");
    let (_stream, registration) = instance.launch_default_agent();
    let run = registration["run_id"].as_str().unwrap();
    let key = registration["run_key"].as_str().unwrap();
    let history = instance.history(run);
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
    assert_eq!(start(origin, &registration, &execution).status(), 204);
    assert_eq!(list(), expected("running"));

    assert_eq!(http().get(&route).send().unwrap().status(), 403);
    for forbidden in [RUNNER, integration.as_str(), key, "sk-shu-unrecognized"] {
        let response = http().get(&route).bearer_auth(forbidden).send().unwrap();
        assert_eq!(response.status(), 403);
        assert!(!response.text().unwrap().contains(run));
    }
    let out = instance
        .instance_cli()
        .args(["agent", "list"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap(),
        expected("running")
    );

    owner_command(&instance, &["agent", "cancel", run]);
    assert_eq!(list(), expected("stop_pending"));
    stop(origin, run, &execution);
    assert_eq!(list(), json!([]));
    assert_eq!(instance.history(run)["phase"], "settled");
}

#[test]
fn exact_revocation_keeps_the_agent_and_other_claim_live() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let url = &instance.url;
    let origin = &instance.origin;
    let owner = &instance.owner;
    let (_, integration) = register_actor_with(
        instance.instance_cli(),
        url,
        owner,
        "tracer",
        &root.path().join("integration.key"),
    );
    let first = issue_id(&instance, "revoke exact claim");
    let second = issue_id(&instance, "keep another claim live");
    let (_stream, registration) = instance.launch_default_agent();
    let run = registration["run_id"].as_str().unwrap();
    let key = registration["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    assert_eq!(
        start(origin, &registration, &execution.to_string()).status(),
        204
    );
    let first_claim = claim_fixture(origin, run, key, execution);
    wait_until(|| instance.issue(&["show", &second])["hold_reason"].is_null());
    let second_claim = claim_fixture(origin, run, key, execution);
    let before = instance.issue(&["show", &first]);
    for key in [RUNNER, integration.as_str(), key] {
        assert_eq!(revoke(url, &first, &first_claim, key), 403);
    }
    assert_eq!(revoke(url, &second, &first_claim, owner), 404);
    let qualified = |project, key| {
        post(
            &format!("{url}/v1/projects/{project}/issues/{first}/claims/{first_claim}/revoke"),
            key,
            Value::Null,
        )
        .status()
    };
    assert_eq!(qualified("unknown", owner), 404);
    for key in [RUNNER, integration.as_str(), key] {
        assert_eq!(qualified("default", key), 403);
    }
    owner_command(
        &instance,
        &["issue", "revoke", "work/default/1", "--claim", &first_claim],
    );
    assert_eq!(qualified("default", owner), 204);
    assert_eq!(qualified("unknown", owner), 404);
    assert_eq!(revoke(url, &first, &first_claim, owner), 204);
    let current = instance.issue(&["show", &first]);
    let old_version = before["version"].as_i64().unwrap();
    let new_version = old_version + 1;
    assert_eq!(current["version"], new_version);
    assert!(current["claim"].is_null());
    for field in ["strikes", "state_entry_version", "workflow_state", "title"] {
        assert_eq!(current[field], before[field]);
    }
    let stale_edit = http()
        .patch(format!("{url}/v1/issues/{first}"))
        .bearer_auth(owner)
        .json(&json!({"base_version":old_version,"task":"stale owner edit"}))
        .send()
        .unwrap();
    assert_eq!(stale_edit.status(), 409);
    assert!(stale_edit.text().unwrap().contains("stale issue version"));
    assert_eq!(
        instance.issue(&["show", &second])["claim"]["id"],
        second_claim
    );
    let events = issue_activity_as(url, &first, 0, owner);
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
            &format!("{origin}/v1/agents/{run}/claims/{claim}/action"),
            key,
            json!({"execution_id":execution,"action":"complete","body":{"base_version":1,"workflow_revision":shunt::workflow::WORKFLOW_REVISION}}),
        )
    };
    assert_eq!(act(&first_claim).status(), 409);
    assert_eq!(act(&second_claim).status(), 200);
    wait_until(|| instance.issue(&["show", &first])["hold_reason"].is_null());
    let renewed = claim_fixture(origin, run, key, execution);
    assert_ne!(renewed, first_claim);
    assert_eq!(revoke(url, &first, &first_claim, owner), 204);
    let reclaimed = instance.issue(&["show", &first]);
    assert_eq!(reclaimed["claim"]["id"], renewed);
    assert_eq!(reclaimed["version"], new_version);
    assert_eq!(
        reclaimed["state_entry_version"],
        before["state_entry_version"]
    );
    assert_eq!(reclaimed["title"], before["title"]);
    let events = issue_activity_as(url, &first, 0, owner);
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

    let peer = issue_id(&instance, "peer relation projection");
    assert_eq!(
        http()
            .put(format!("{origin}/v1/issues/{peer}/blockers/{first}"))
            .bearer_auth(key)
            .query(&[("run_id", run), ("execution_id", &execution.to_string())])
            .send()
            .unwrap()
            .status(),
        204
    );
    for issue in [&peer, &first] {
        let projection = issue_activity_as(url, issue, 0, owner)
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
fn named_backup_rejects_revocation_events_without_matching_issue_run_and_outcome() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let issue = issue_id(&instance, "claim to check for replay");
    let peer = issue_id(&instance, "wrong event issue");
    let (stream, registration) = instance.launch_default_agent();
    let run = registration["run_id"].as_str().unwrap();
    let key = registration["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    assert_eq!(
        start(&instance.origin, &registration, &execution.to_string()).status(),
        204
    );
    let claim = claim_fixture(&instance.origin, run, key, execution);
    drop(stream);
    stop_server(server);
    let live = super::named_backup::Snapshot::new(root.path(), &instance).unwrap();
    let error = "inconsistent claim activity";
    live.reject_with(
        "INSERT INTO activity(kind,actor,issue_id,run_id,claim_id,workflow_state,issue_version)
         VALUES('claim_revoked','user',?,?,?,?,1)",
        rusqlite::params![issue, run, claim, WorkflowStateId::IMPLEMENT.as_str()],
        error,
        &root.path().join("rejected-live-claim"),
    )
    .unwrap();
    let (server, instance) = instance.reopen();
    assert_eq!(instance.issue(&["show", &issue])["claim"]["id"], claim);
    assert_eq!(revoke(&instance.url, &issue, &claim, &instance.owner), 204);
    assert_eq!(revoke(&instance.url, &issue, &claim, &instance.owner), 204);
    assert_eq!(revoke(&instance.url, &peer, &claim, &instance.owner), 404);
    assert_eq!(cancel(&instance.url, run, &instance.owner), 204);
    stop(&instance.origin, run, &execution.to_string());
    let (stream, other) = instance.launch_default_agent();
    let other_run = other["run_id"].as_str().unwrap();
    drop(stream);
    stop_server(server);
    let work = root.path().join("settled");
    fs::create_dir(&work).unwrap();
    let settled = super::named_backup::Snapshot::new(&work, &instance).unwrap();
    for (column, value) in [("issue_id", peer.as_str()), ("run_id", other_run)] {
        settled
            .reject_with(
                &format!(
                    "UPDATE activity SET {column}=? WHERE kind='claim_revoked' AND claim_id=?"
                ),
                rusqlite::params![value, claim],
                error,
                &work.join("rejected"),
            )
            .unwrap();
    }
}

#[test]
fn cancelled_agent_requires_exact_stop_after_restart_and_held_restore() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let url = &instance.url;
    let origin = &instance.origin;
    let owner = &instance.owner;
    let (_, integration) = register_actor_with(
        instance.instance_cli(),
        url,
        owner,
        "tracer",
        &root.path().join("integration.key"),
    );
    let first = issue_id(&instance, "first release");
    let second = issue_id(&instance, "second release");
    let (stream, registration) = instance.launch_default_agent();
    let run = registration["run_id"].as_str().unwrap();
    let key = registration["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    assert_eq!(
        start(origin, &registration, &execution.to_string()).status(),
        204
    );
    claim_fixture(origin, run, key, execution);
    wait_until(|| instance.issue(&["show", &second])["hold_reason"].is_null());
    claim_fixture(origin, run, key, execution);
    for key in [RUNNER, integration.as_str(), key] {
        assert_eq!(cancel(url, run, key), 403);
    }
    owner_command(&instance, &["agent", "cancel", run]);
    assert_eq!(cancel(url, run, owner), 204);
    let history = instance.history(run);
    assert_eq!(history["recovery"], "cancelled");
    assert_eq!(history["stop_pending"], true);
    assert!(history["settlement"].is_null());
    let claims = history["claims"].as_array().unwrap();
    assert_eq!(claims.len(), 2);
    assert!(claims.iter().all(|claim| claim["outcome"] == "revoked"));
    for issue in [&first, &second] {
        let current = instance.issue(&["show", issue]);
        assert_eq!(current["strikes"], 0);
        assert_eq!(
            current["workflow_state"],
            WorkflowStateId::IMPLEMENT.as_str()
        );
        let events = issue_activity_as(url, issue, 0, owner);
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
    assert_eq!(late(origin).status(), 403);
    assert_eq!(
        start(origin, &registration, &execution.to_string()).status(),
        403
    );
    drop(stream);
    let window = |instance: &NamedInstance| {
        success(instance.cli().env("SHUNT_PROJECT", "work/default").args([
            "usage",
            "export",
            "--since",
            "0",
            "--until",
            "9223372036854775807",
        ]))
    };
    let exported = window(&instance);
    assert_eq!(exported["items"].as_array().unwrap().len(), 1);
    assert_eq!(exported["items"][0]["recovery"], "cancelled");
    assert_eq!(exported["items"][0]["run_id"], run);
    assert!(exported["items"][0]["usage"].is_null());

    stop_server(server);
    let restored = root.path().join("restored");
    instance.restore_copy(&root.path().join("bundle"), &restored);
    let (_server, instance) = NamedInstance::open(restored, "work", instance.owner);
    let url = &instance.url;
    let origin = &instance.origin;
    let owner = &instance.owner;
    assert_eq!(cancel(url, run, owner), 204);
    assert_eq!(late(origin).status(), 403);
    assert_eq!(instance.history(run), history);
    let observe = |execution_id| {
        post(
            &format!("{origin}/v1/runs/{run}/ownership"),
            RUNNER,
            json!({"execution_id":execution_id,"observation":"live"}),
        )
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .unwrap()
    };
    assert_eq!(observe(execution), "stop");
    stop(origin, run, &Uuid::new_v4().to_string());
    assert_eq!(instance.history(run)["stop_pending"], true);
    stop(origin, run, &execution.to_string());
    assert_eq!(instance.history(run)["stop_pending"], false);
    assert_eq!(window(&instance), exported);
}

#[test]
fn cancel_and_admission_keep_the_winning_ownership_fence() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let url = &instance.url;
    let origin = &instance.origin;
    let owner = &instance.owner;
    let id = issue_id(&instance, "still eligible after cancellation");
    let (mut stream, registration) = instance.launch_default_agent();
    let run = registration["run_id"].as_str().unwrap();
    let execution = Uuid::new_v4().to_string();
    let barrier = std::sync::Barrier::new(2);
    let (admit, canceled) = thread::scope(|scope| {
        let admit = scope.spawn(|| {
            barrier.wait();
            start(origin, &registration, &execution).status().as_u16()
        });
        let canceled = scope.spawn(|| {
            barrier.wait();
            cancel(url, run, owner)
        });
        (admit.join().unwrap(), canceled.join().unwrap())
    });
    assert_eq!(canceled, 204);
    assert!([204, 403].contains(&admit));
    assert_eq!(instance.history(run)["stop_pending"], admit == 204);
    assert!(instance.issue(&["show", &id])["claim"].is_null());
    if admit == 204 {
        stop(origin, run, &execution);
    }
    let available = frame(&mut stream);
    let next: Value = declarations::register(origin, Uuid::new_v4(), &available)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_ne!(next["run_id"], run);
    assert_eq!(cancel(url, run, owner), 204);
    assert!(instance.history(next["run_id"].as_str().unwrap())["recovery"].is_null());
}

#[test]
fn failed_cancellation_event_rolls_back_claim_and_run_state() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let origin = &instance.origin;
    let id = issue_id(&instance, "cancel transaction");
    let (stream, registration) = instance.launch_default_agent();
    let run = registration["run_id"].as_str().unwrap();
    let key = registration["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    assert_eq!(
        start(origin, &registration, &execution.to_string()).status(),
        204
    );
    let claim = claim_fixture(origin, run, key, execution);
    drop(stream);
    stop_server(server);
    fail_activity(&instance.database(), "agent_cancelled");
    let (server, instance) = instance.reopen();
    let url = &instance.url;
    let owner = &instance.owner;
    assert_eq!(cancel(url, run, owner), 500);
    assert_eq!(instance.issue(&["show", &id])["claim"]["id"], claim);
    let history = instance.history(run);
    assert_eq!(history["stop_pending"], true);
    assert!(history["recovery"].is_null());
    let events = issue_activity_as(url, &id, 0, owner);
    assert!(!events.iter().any(|e| e["kind"] == "claim_revoked"));
    stop_server(server);
    Connection::open(instance.database())
        .unwrap()
        .execute_batch("DROP TRIGGER injected_failure")
        .unwrap();
    let (_server, instance) = instance.reopen();
    let url = &instance.url;
    let origin = &instance.origin;
    let owner = &instance.owner;
    let report = json!({"execution_id":execution,"report":{
        "process":{"status":"exited","code":0,"checkouts":[]},"usage":null
    }});
    let route = format!("{origin}/v1/runs/{run}/finish");
    let finished: Value = post(&route, key, report.clone())
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(cancel(url, run, owner), 409);
    assert_eq!(
        post(&route, key, report)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        finished
    );
}
