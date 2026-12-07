use super::declarations::COMPLETE_FIRST;
use super::deployment::{NamedInstance, success};
use super::integration_key::register_actor_with;
use super::quarantine::{post, stop};
use super::*;
use std::io::Read;

pub(super) fn stop_server(mut server: Process) {
    rustix::process::kill_process(
        rustix::process::Pid::from_child(&server.0),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(server.wait_for_exit().success());
}

#[test]
fn connected_runner_waits_through_two_restored_boots_until_fenced_owner_activation() {
    let root = tempfile::tempdir().unwrap();
    let (server, source) = NamedInstance::start(root.path(), "work");
    source.configure_fixed_runner();
    let (_, integration) = register_actor_with(
        source.instance_cli(),
        &source.url,
        &source.owner,
        "tracer",
        &root.path().join("integration.key"),
    );
    let issue = source.issue(&["create", "--title", "record one fixture invocation"]);
    let issue = issue["issue_id"].as_str().unwrap();
    stop_server(server);
    let restored = root.path().join("restored");
    source.restore_copy(&root.path().join("bundle"), &restored);
    let receipt: Value =
        serde_json::from_slice(&fs::read(restored.join("restore-manifest.json")).unwrap()).unwrap();
    let id = receipt["instances"]["work"]["restore"]["restore_id"]
        .as_str()
        .unwrap();
    let moved = root.path().join("moved");
    fs::rename(restored, &moved).unwrap();
    let calls = root.path().join("calls");
    for should_activate in [false, true] {
        let (server, instance) = NamedInstance::open(moved.clone(), "work", source.owner.clone());
        let mut observer = instance.availability(RUNNER, WAIT);
        let runner = instance.run_command(&instance.origin, COMPLETE_FIRST, &[&calls]);
        // The daemon's declaration closes our previous generation. Receiving its
        // final frame proves the real runner reached the server on each boot.
        let mut frames = String::new();
        observer.read_to_string(&mut frames).unwrap();
        assert!(frames.contains("superseded") && !frames.contains("data:"));
        assert!(instance.issue(&["show", issue])["claim"].is_null());
        assert!(!calls.exists());
        let restore = |args: &[&str]| success(instance.instance_cli().arg("restore").args(args));
        assert_eq!(restore(&["status"]), json!({"restore_id": id}));
        if should_activate {
            let activate = |key: &str, observed: &str, fenced: bool| {
                http()
                    .post(format!("{}/v1/restore", instance.url))
                    .bearer_auth(key)
                    .json(&json!({"restore_id":observed,"original_fenced":fenced}))
                    .send()
                    .unwrap()
                    .status()
            };
            assert_eq!(activate(&integration, id, true), 403);
            assert_eq!(activate(RUNNER, id, true), 403);
            assert_eq!(
                activate(&instance.owner, &Uuid::new_v4().to_string(), true),
                409
            );
            assert_eq!(activate(&instance.owner, id, false), 422);
            assert_eq!(
                restore(&["activate", id, "--original-fenced"]),
                json!({"restore_id": null})
            );
            assert_eq!(restore(&["status"]), json!({"restore_id": null}));
            wait_until(|| calls.with_extension("run").exists());
            let run = fs::read_to_string(calls.with_extension("run")).unwrap();
            wait_until(|| {
                let view = instance.history(run.trim());
                view["settlement"]["outcome"] == "progress" && view["stop_pending"] == false
            });
            assert_eq!(instance.history(run.trim())["claims"][0]["issue_id"], issue);
            assert_eq!(fs::read_to_string(&calls).unwrap(), "invoked\n");
        }
        drop(runner);
        stop_server(server);
    }
}

#[test]
fn held_restore_rejects_an_admitted_runs_first_completion_but_allows_settlement() {
    let root = tempfile::tempdir().unwrap();
    let (server, source) = NamedInstance::start(root.path(), "work");
    source.configure_fixed_runner();
    let (_, external) = register_actor_with(
        source.instance_cli(),
        &source.url,
        &source.owner,
        "tracer",
        &root.path().join("integration.key"),
    );
    let prerequisite = source.issue(&["create", "--title", "prerequisite"]);
    let issue = prerequisite["issue_id"].as_str().unwrap();
    let dependent = source.issue(&["create", "--title", "dependent", "--blocked-by", issue]);
    let dependent = dependent["issue_id"].as_str().unwrap();
    let url = source.origin.as_str();
    let (stream, assignment) = source.launch_default_agent();
    let run = assignment["run_id"].as_str().unwrap();
    let key = assignment["run_key"].as_str().unwrap();
    let owner = Uuid::new_v4().to_string();
    let other = Uuid::new_v4().to_string();
    post(
        &format!("{url}/v1/runs/{run}/start"),
        key,
        json!({"execution_id":owner}),
    )
    .error_for_status()
    .unwrap();
    let queue: Value = http()
        .get(format!("{url}/v1/agents/{run}/queue"))
        .bearer_auth(key)
        .query(&[("execution_id", &owner)])
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let claim: String = post(
        &format!("{url}/v1/agents/{run}/claims"),
        key,
        json!({"execution_id":owner,"request":Uuid::new_v4(),"candidate":queue[0]}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    drop(stream);

    stop_server(server);
    let restored = root.path().join("restored");
    source.restore_copy(&root.path().join("bundle"), &restored);
    let file = source.database();
    let restored_db = restored.join("instances").join(file.file_name().unwrap());
    let events_before = mutation_audit(&restored_db, issue, dependent);
    let (server, instance) = NamedInstance::open(restored, "work", source.owner);
    let url = instance.origin.as_str();
    let route = format!("{url}/v1/runs/{run}");
    let restore = format!("{}/v1/restore", instance.url);
    let hold: Value = http()
        .get(&restore)
        .bearer_auth(&instance.owner)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert!(hold["restore_id"].is_string());
    let prerequisite_before = instance.issue(&["show", issue]);
    let dependent_before = instance.issue(&["show", dependent]);
    assert_eq!(prerequisite_before["claim"]["id"], claim);
    assert_eq!(dependent_before["status"], "blocked");
    assert_eq!(dependent_before["blockers"][0]["complete"], false);
    for id in [issue, dependent] {
        assert_eq!(
            http()
                .get(format!("{}/v1/issues/{id}/activity", instance.url))
                .bearer_auth(&external)
                .send()
                .unwrap()
                .status(),
            403
        );
    }

    let complete = |execution: &str| {
        post(
            &format!("{url}/v1/agents/{run}/claims/{claim}/action"),
            key,
            json!({"execution_id":execution,"action":"complete","body":{"base_version":queue[0]["version"],"workflow_revision":shunt::workflow::WORKFLOW_REVISION}}),
        )
    };
    assert_eq!(complete(&other).status(), 409);
    let denied = complete(&owner);
    assert_eq!(denied.status(), 409);
    assert_eq!(denied.text().unwrap(), "dispatch held after restore");
    for method in [reqwest::Method::PUT, reqwest::Method::DELETE] {
        assert_eq!(
            http()
                .request(
                    method,
                    format!("{url}/v1/issues/{dependent}/blockers/{issue}")
                )
                .bearer_auth(key)
                .query(&[("run_id", run), ("execution_id", owner.as_str())])
                .send()
                .unwrap()
                .status(),
            409
        );
    }
    assert_eq!(
        blockers::set(
            &instance.url,
            reqwest::Method::PUT,
            dependent,
            issue,
            &instance.owner
        ),
        204
    );
    assert_eq!(instance.issue(&["show", issue]), prerequisite_before);
    assert_eq!(instance.issue(&["show", dependent]), dependent_before);

    let finish = |execution: &str| {
        post(
            &format!("{route}/finish"),
            key,
            json!({"execution_id":execution,"report":{"process":{"status":"exited","code":0,"checkouts":[]}}}),
        )
    };
    assert_eq!(finish(&other).status(), 403);
    let first: Value = finish(&owner).error_for_status().unwrap().json().unwrap();
    assert_eq!(first["outcome"], "stalled");
    assert_eq!(
        finish(&owner)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        first
    );
    let activate = || {
        post(
            &restore,
            &instance.owner,
            json!({"restore_id":hold["restore_id"],"original_fenced":true}),
        )
        .status()
    };
    let activate_cli = |key: &str, identity: &str| {
        let output = instance
            .instance_cli()
            .env("SHUNT_API_KEY", key)
            .args(["restore", "activate", identity, "--original-fenced"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        let error = String::from_utf8(output.stderr).unwrap();
        for value in [key, issue, run, owner.as_str(), identity] {
            assert!(!error.contains(value));
        }
        error
    };
    stop(url, run, &other);
    assert_eq!(instance.history(run)["stop_pending"], true);
    assert_eq!(activate(), 409);
    let restore_id = hold["restore_id"].as_str().unwrap();
    let stale = activate_cli(&instance.owner, &Uuid::new_v4().to_string());
    assert!(stale.contains("HTTP 409") && stale.contains("restore status"));
    let waiting = activate_cli(&instance.owner, restore_id);
    assert!(waiting.contains("HTTP 409") && waiting.contains("verified stop"));
    let denied = activate_cli(RUNNER, restore_id);
    assert_eq!(denied.trim(), "Error: Shunt request rejected (HTTP 404)");

    stop(url, run, &owner);
    assert_eq!(instance.history(run)["stop_pending"], false);
    assert_eq!(activate(), 200);
    stop_server(server);
    // The dispatch hold retires the external watcher credential. Inspect the
    // persisted domain audit once this isolated server has stopped.
    assert_eq!(
        mutation_audit(&restored_db, issue, dependent),
        events_before
    );
}

fn mutation_audit(db: &Path, issue: &str, dependent: &str) -> Vec<(i64, String)> {
    let db = Connection::open(db).unwrap();
    let mut query = db.prepare(
        "SELECT a.sequence,a.kind FROM activity a
         WHERE a.kind IN ('issue_transitioned','blocking_relations_added','blocking_relations_removed')
           AND (a.issue_id IN (?1,?2) OR EXISTS (
                SELECT 1 FROM activity_related p WHERE p.sequence=a.sequence AND p.issue_id IN (?1,?2)))
         ORDER BY a.sequence",
    ).unwrap();
    query
        .query_map(rusqlite::params![issue, dependent], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
}
