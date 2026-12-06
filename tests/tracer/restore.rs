use super::blockers::new_issue;
use super::declarations::{
    COMPLETE_FIRST, agent_history, connect_work, install_agent_policy, register,
};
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

pub(super) fn restore_copy(f: &Fixture, server: Process) -> PathBuf {
    stop_server(server);
    let bundle = f.root.path().join("bundle");
    let restored = f.root.path().join("restored");
    for (action, paths) in [
        ("create", vec![&f.db, &bundle]),
        ("restore", vec![&bundle, &restored]),
    ] {
        assert!(
            command()
                .args(["backup", action])
                .args(paths)
                .status()
                .unwrap()
                .success()
        );
    }
    restored
}

#[test]
fn connected_runner_waits_through_two_restored_boots_until_fenced_owner_activation() {
    let mut f = Fixture::new();
    let (server, url) = f.server("");
    install_agent_policy(&url);
    let issue = new_issue(&url, "record one fixture invocation");
    let restored = restore_copy(&f, server);
    let receipt: Value =
        serde_json::from_slice(&fs::read(restored.join("restore-manifest.json")).unwrap()).unwrap();
    let id = receipt["restore"]["restore_id"].as_str().unwrap();
    f.db = f.root.path().join("moved.db");
    fs::rename(restored.join("shunt.sqlite"), &f.db).unwrap();
    let calls = f.root.path().join("calls");
    for activate in [false, true] {
        let (_server, url) = f.server("");
        let mut observer = BufReader::new(
            connect_work(
                &url,
                RUNNER,
                &serde_json::to_value(shunt::runner_declaration::Declaration::local_command())
                    .unwrap(),
                WAIT,
            )
            .error_for_status()
            .unwrap(),
        );
        let _runner = run_runner(&url, COMPLETE_FIRST, &[&calls]);
        // The daemon's declaration closes our previous generation. Receiving its
        // final frame proves the real runner reached the server on each boot.
        let mut frames = String::new();
        observer.read_to_string(&mut frames).unwrap();
        assert!(frames.contains("superseded") && !frames.contains("data:"));
        assert!(cli(&url, &["show", &issue])["claim"].is_null());
        assert!(!calls.exists());
        let restore = |args: &[&str]| {
            let result = command()
                .env("SHUNT_API_KEY", USER)
                .env("SHUNT_SERVER", &url)
                .args(["restore"])
                .args(args)
                .output()
                .unwrap();
            assert!(result.status.success(), "{result:?}");
            serde_json::from_slice::<Value>(&result.stdout).unwrap()
        };
        assert_eq!(restore(&["status"]), json!({"restore_id": id}));
        if activate {
            let activate = |key: &str, observed: &str, fenced: bool| {
                http()
                    .post(format!("{url}/v1/restore"))
                    .bearer_auth(key)
                    .json(&json!({"restore_id":observed,"original_fenced":fenced}))
                    .send()
                    .unwrap()
                    .status()
            };
            assert_eq!(activate(EXTERNAL, id, true), 403);
            assert_eq!(activate(RUNNER, id, true), 403);
            assert_eq!(activate(USER, &Uuid::new_v4().to_string(), true), 409);
            assert_eq!(activate(USER, id, false), 422);
            assert_eq!(
                restore(&["activate", id, "--original-fenced"]),
                json!({"restore_id": null})
            );
            assert_eq!(restore(&["status"]), json!({"restore_id": null}));
            wait_until(|| calls.with_extension("run").exists());
            let run = fs::read_to_string(calls.with_extension("run")).unwrap();
            wait_until(|| {
                let view = agent_history(&url, run.trim());
                view["settlement"]["outcome"] == "progress" && view["stop_pending"] == false
            });
            assert_eq!(
                agent_history(&url, run.trim())["claims"][0]["issue_id"],
                issue
            );
            assert_eq!(fs::read_to_string(&calls).unwrap(), "invoked\n");
        }
    }
}

#[test]
fn held_restore_rejects_an_admitted_runs_first_completion_but_allows_settlement() {
    let mut f = Fixture::new();
    let (server, url) = f.server("");
    install_agent_policy(&url);
    let issue = new_issue(&url, "prerequisite");
    let dependent = cli(
        &url,
        &["create", "--title", "dependent", "--blocked-by", &issue],
    );
    let dependent = dependent["issue_id"].as_str().unwrap();
    let mut stream = BufReader::new(
        connect_work(
            &url,
            RUNNER,
            &serde_json::to_value(shunt::runner_declaration::Declaration::local_command()).unwrap(),
            WAIT,
        )
        .error_for_status()
        .unwrap(),
    );
    let available = frame(&mut stream);
    let assignment: Value = register(&url, Uuid::new_v4(), &available)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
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

    f.db = restore_copy(&f, server).join("shunt.sqlite");
    let events_before = mutation_audit(&f.db, &issue, dependent);
    let (server, url) = f.server("");
    let route = format!("{url}/v1/runs/{run}");
    let restore = format!("{url}/v1/restore");
    let hold: Value = http()
        .get(&restore)
        .bearer_auth(USER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert!(hold["restore_id"].is_string());
    let prerequisite_before = cli(&url, &["show", &issue]);
    let dependent_before = cli(&url, &["show", dependent]);
    assert_eq!(prerequisite_before["claim"]["id"], claim);
    assert_eq!(dependent_before["status"], "blocked");
    assert_eq!(dependent_before["blockers"][0]["complete"], false);
    for id in [&issue, dependent] {
        assert_eq!(
            http()
                .get(format!("{url}/v1/issues/{id}/activity"))
                .bearer_auth(EXTERNAL)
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
    assert_eq!(complete(&other).status(), 403);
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
                .query(&[
                    ("run_id", run),
                    ("execution_id", owner.as_str()),
                    ("claim_id", claim.as_str())
                ])
                .send()
                .unwrap()
                .status(),
            409
        );
    }
    assert_eq!(
        blockers::set(&url, reqwest::Method::PUT, dependent, &issue, USER),
        204
    );
    assert_eq!(cli(&url, &["show", &issue]), prerequisite_before);
    assert_eq!(cli(&url, &["show", dependent]), dependent_before);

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
            USER,
            json!({"restore_id":hold["restore_id"],"original_fenced":true}),
        )
        .status()
    };
    let activate_cli = |key: &str, identity: &str| {
        let output = command()
            .env("SHUNT_SERVER", &url)
            .env("SHUNT_API_KEY", key)
            .args(["restore", "activate", identity, "--original-fenced"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        let error = String::from_utf8(output.stderr).unwrap();
        for value in [key, issue.as_str(), run, owner.as_str(), identity] {
            assert!(!error.contains(value));
        }
        error
    };
    stop(&url, run, &other);
    assert_eq!(agent_history(&url, run)["stop_pending"], true);
    assert_eq!(activate(), 409);
    let restore_id = hold["restore_id"].as_str().unwrap();
    let stale = activate_cli(USER, &Uuid::new_v4().to_string());
    assert!(stale.contains("HTTP 409") && stale.contains("restore status"));
    let waiting = activate_cli(USER, restore_id);
    assert!(waiting.contains("HTTP 409") && waiting.contains("verified stop"));
    let denied = activate_cli(RUNNER, restore_id);
    assert_eq!(denied.trim(), "Error: Shunt request rejected (HTTP 403)");

    stop(&url, run, &owner);
    assert_eq!(agent_history(&url, run)["stop_pending"], false);
    assert_eq!(activate(), 200);
    stop_server(server);
    // The dispatch hold retires the external watcher credential. Inspect the
    // persisted domain audit once this isolated server has stopped.
    assert_eq!(mutation_audit(&f.db, &issue, dependent), events_before);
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
