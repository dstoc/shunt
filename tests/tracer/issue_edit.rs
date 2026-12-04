use super::blockers::{issue_activity, new_issue};
use super::declarations::{agent_history, install_agent_policy, launch_fixture};
use super::quarantine::{post, stop};
use super::*;

fn edit(url: &str, issue: &str, key: &str, body: Value) -> reqwest::blocking::Response {
    http()
        .patch(format!("{url}/v1/issues/{issue}"))
        .bearer_auth(key)
        .json(&body)
        .send()
        .unwrap()
}

#[test]
fn owner_edits_compete_at_one_version_and_invalidate_stale_claim_candidates() {
    let fixture = Fixture::new();
    let (_server, url) = fixture.server("");
    let issue = new_issue(&url, "original task");
    install_agent_policy(&url);
    let (mut stream, offer) = launch_fixture(&url);
    let run = offer["run_id"].as_str().unwrap();
    let key = offer["run_key"].as_str().unwrap();
    let owner = Uuid::new_v4();
    let route = format!("{url}/v1/runs/{run}");
    post(
        &format!("{route}/start"),
        key,
        json!({"execution_id":owner}),
    )
    .error_for_status()
    .unwrap();
    let queue = || {
        http()
            .get(format!("{url}/v1/agents/{run}/queue"))
            .bearer_auth(key)
            .query(&[("execution_id", owner)])
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap()
    };
    let before_candidate = queue()[0].clone();
    assert_eq!(before_candidate["issue"], issue);
    let claim = |candidate: &Value| {
        post(
            &format!("{url}/v1/agents/{run}/claims"),
            key,
            json!({"execution_id":owner,"request":Uuid::new_v4(),"candidate":candidate}),
        )
    };
    let before = cli(&url, &["show", &issue]);
    let version = before["version"].as_i64().unwrap();
    let edit_body = |task: &str| json!({"task":task,"base_version":version});

    for credential in [RUNNER, EXTERNAL, key] {
        assert_eq!(
            edit(&url, &issue, credential, edit_body("unauthorized edit")).status(),
            403
        );
    }
    assert_eq!(edit(&url, &issue, EXTERNAL, json!({})).status(), 403);
    for task in ["   ".to_owned(), "x".repeat(8193)] {
        assert_eq!(edit(&url, &issue, USER, edit_body(&task)).status(), 422);
    }
    assert_eq!(
        edit(&url, &issue, USER, json!({"task":"absent base"})).status(),
        422
    );
    assert_eq!(
        edit(
            &url,
            &issue,
            USER,
            json!({"task":"invalid base","base_version":0})
        )
        .status(),
        422
    );
    assert_eq!(
        edit(
            &url,
            &issue,
            USER,
            json!({"task":"wrong field","base_version":version,"labels":[]})
        )
        .status(),
        422
    );
    assert_eq!(
        edit(
            &url,
            &Uuid::new_v4().to_string(),
            USER,
            edit_body("missing issue")
        )
        .status(),
        404
    );
    assert_eq!(cli(&url, &["show", &issue]), before);

    let from_cli = || {
        command()
            .env("SHUNT_USER_KEY", USER)
            .args([
                "--server",
                &url,
                "issue",
                "edit",
                &issue,
                "--task",
                "CLI edit",
                "--base-version",
                &version.to_string(),
            ])
            .output()
            .unwrap()
    };
    let barrier = std::sync::Barrier::new(2);
    let (cli_result, api_result) = thread::scope(|scope| {
        let cli = scope.spawn(|| {
            barrier.wait();
            from_cli()
        });
        let api = scope.spawn(|| {
            barrier.wait();
            edit(&url, &issue, USER, edit_body("API edit"))
        });
        (cli.join().unwrap(), api.join().unwrap())
    });
    let winner = if cli_result.status.success() {
        assert_eq!(api_result.status(), 409);
        "CLI edit"
    } else {
        assert_eq!(api_result.status(), 204);
        "API edit"
    };
    let retry = from_cli();
    assert!(!retry.status.success());
    let error = String::from_utf8_lossy(&retry.stderr);
    assert!(error.contains("HTTP 409") && error.contains(&format!("shunt issue show {issue}")));
    let stale = edit(&url, &issue, USER, edit_body(winner));
    assert_eq!(stale.status(), 409);
    assert!(
        stale
            .text()
            .unwrap()
            .contains(&format!("GET /v1/issues/{issue}"))
    );
    let after = cli(&url, &["show", &issue]);
    assert_eq!(after["task"], winner);
    assert_eq!(after["version"], version + 1);
    assert_eq!(after["state_entry_version"], before["state_entry_version"]);
    assert!(after["claim"].is_null());
    let events = issue_activity(&url, &issue, 0);
    let edits: Vec<_> = events
        .iter()
        .filter(|event| event["kind"] == "issue_edited")
        .collect();
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0]["issue_version"], version + 1);
    assert_eq!(edits[0]["actor"], "user");
    assert!(edits[0]["run_id"].is_null());

    assert_eq!(claim(&before_candidate).status(), 409);
    wait_until(|| queue()[0]["version"] == version + 1);
    let claim: String = claim(&queue()[0])
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(cli(&url, &["show", &issue])["claim"]["id"], claim);
    let current = cli(&url, &["show", &issue]);
    assert_eq!(
        edit(
            &url,
            &issue,
            key,
            json!({"task":"from admitted run","base_version":current["version"]})
        )
        .status(),
        403
    );
    let queued = new_issue(&url, "wait for the previous stop");
    post(
        &format!("{route}/finish"), key,
        json!({"execution_id":owner,"report":{"process":{"status":"exited","code":0,"revision":fixture.revision}}}),
    )
    .error_for_status()
    .unwrap();
    stop(&url, run, &Uuid::new_v4().to_string());
    let settled = cli(&url, &["show", &issue]);
    assert_eq!(settled["task"], winner);
    assert_eq!(agent_history(&url, run)["stop_pending"], true);
    assert!(cli(&url, &["show", &queued])["claim"].is_null());
    stop(&url, run, &owner.to_string());
    let next = frame(&mut stream);
    assert_eq!(agent_history(&url, run)["stop_pending"], false);
    assert_eq!(next["state"], WorkflowStateId::IMPLEMENT.as_str());
    assert!(cli(&url, &["show", &queued])["claim"].is_null());
}

#[test]
fn task_edit_rolls_back_when_activity_insert_fails() {
    let fixture = Fixture::new();
    let (server, url) = fixture.server("");
    let issue = new_issue(&url, "original task");
    let before = cli(&url, &["show", &issue]);
    let activity = issue_activity(&url, &issue, 0);
    let body = json!({"task":"replacement","base_version":before["version"]});
    drop(server);

    let db = Connection::open(&fixture.db).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_edit BEFORE INSERT ON activity WHEN NEW.kind='issue_edited'
         BEGIN SELECT RAISE(ABORT,'fixture activity failure'); END;",
    )
    .unwrap();
    drop(db);
    let (server, url) = fixture.server("");
    assert_eq!(edit(&url, &issue, USER, body.clone()).status(), 500);
    assert_eq!(cli(&url, &["show", &issue]), before);
    assert_eq!(issue_activity(&url, &issue, 0), activity);
    drop(server);

    let db = Connection::open(&fixture.db).unwrap();
    db.execute_batch("DROP TRIGGER fail_edit").unwrap();
    drop(db);
    let (_server, url) = fixture.server("");
    assert_eq!(edit(&url, &issue, USER, body).status(), 204);
    let after = cli(&url, &["show", &issue]);
    assert_eq!(after["task"], "replacement");
    assert_eq!(after["version"], 2);
    assert_eq!(
        issue_activity(&url, &issue, 0).last().unwrap()["kind"],
        "issue_edited"
    );
}
