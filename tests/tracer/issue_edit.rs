use super::blockers::issue_activity_as;
use super::deployment::NamedInstance;
use super::integration_key::{grant_actor_projects_with, register_actor_with};
use super::quarantine::{post, stop};
use super::*;

fn edit(url: &str, issue: &str, key: &str, body: Value) -> reqwest::blocking::Response {
    http()
        .patch(format!("{url}/v1/projects/default/issues/{issue}"))
        .bearer_auth(key)
        .json(&body)
        .send()
        .unwrap()
}

#[test]
fn owner_edits_compete_at_one_version_and_invalidate_stale_claim_candidates() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let origin = &instance.origin;
    let owner = instance.owner.as_str();
    let (_, actor) = register_actor_with(
        instance.instance_cli(),
        url,
        owner,
        "tracer",
        &root.path().join("actor.key"),
    );
    grant_actor_projects_with(url, owner, "tracer", &["default"]);
    let created = instance.issue(&["create", "--title", "original task"]);
    let issue = created["issue_id"].as_str().unwrap();
    instance.configure_fixed_runner();
    let (mut stream, offer) = instance.launch_default_agent();
    let run = offer["run_id"].as_str().unwrap();
    let key = offer["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    let route = format!("{origin}/v1/runs/{run}");
    post(
        &format!("{route}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    let queue = || {
        http()
            .get(format!("{origin}/v1/agents/{run}/queue"))
            .bearer_auth(key)
            .query(&[("execution_id", execution)])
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
            &format!("{origin}/v1/agents/{run}/claims"),
            key,
            json!({"execution_id":execution,"request":Uuid::new_v4(),"candidate":candidate}),
        )
    };
    let before = instance.issue(&["show", issue]);
    let version = before["version"].as_i64().unwrap();
    let edit_body = |task: &str| json!({"task":task,"base_version":version});

    for credential in [RUNNER, &actor, key] {
        assert_eq!(
            edit(url, issue, credential, edit_body("unauthorized edit")).status(),
            403
        );
    }
    assert_eq!(edit(url, issue, &actor, json!({})).status(), 403);
    for task in ["   ".to_owned(), "x".repeat(8193)] {
        assert_eq!(edit(url, issue, owner, edit_body(&task)).status(), 422);
    }
    assert_eq!(
        edit(url, issue, owner, json!({"task":"absent base"})).status(),
        422
    );
    assert_eq!(
        edit(
            url,
            issue,
            owner,
            json!({"task":"invalid base","base_version":0})
        )
        .status(),
        422
    );
    assert_eq!(
        edit(
            url,
            issue,
            owner,
            json!({"task":"wrong field","base_version":version,"labels":[]})
        )
        .status(),
        422
    );
    assert_eq!(
        edit(
            url,
            &Uuid::new_v4().to_string(),
            owner,
            edit_body("missing issue")
        )
        .status(),
        404
    );
    assert_eq!(instance.issue(&["show", issue]), before);

    let from_cli = || {
        instance
            .cli()
            .env("SHUNT_PROJECT", "work/default")
            .args([
                "issue",
                "edit",
                issue,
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
            edit(url, issue, owner, edit_body("API edit"))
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
    assert!(error.contains("HTTP 409") && error.contains("project-qualified issue"));
    let stale = edit(url, issue, owner, edit_body(winner));
    assert_eq!(stale.status(), 409);
    assert!(
        stale
            .text()
            .unwrap()
            .contains(&format!("GET /v1/projects/default/issues/{issue}"))
    );
    let after = instance.issue(&["show", issue]);
    assert_eq!(after["title"], winner);
    assert_eq!(after["version"], version + 1);
    assert_eq!(after["state_entry_version"], before["state_entry_version"]);
    assert!(after["claim"].is_null());
    let events = issue_activity_as(url, issue, 0, &actor);
    let edits: Vec<_> = events
        .iter()
        .filter(|event| event["kind"] == "issue_edited")
        .collect();
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0]["issue_version"], version + 1);
    assert_eq!(edits[0]["actor"], "user");
    assert!(edits[0]["run_id"].is_null());

    assert_eq!(claim(&before_candidate).status(), 409);
    wait_until(|| {
        queue()
            .get(0)
            .is_some_and(|candidate| candidate["version"] == version + 1)
    });
    let claim: String = claim(&queue()[0])
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(instance.issue(&["show", issue])["claim"]["id"], claim);
    let current = instance.issue(&["show", issue]);
    assert_eq!(
        edit(
            url,
            issue,
            key,
            json!({"task":"from admitted run","base_version":current["version"]})
        )
        .status(),
        403
    );
    let queued = instance.issue(&["create", "--title", "wait for the previous stop"]);
    let queued = queued["issue_id"].as_str().unwrap();
    post(
        &format!("{route}/finish"), key,
        json!({"execution_id":execution,"report":{"process":{"status":"exited","code":0,"checkouts":[]}}}),
    )
    .error_for_status()
    .unwrap();
    stop(origin, run, &Uuid::new_v4().to_string());
    let settled = instance.issue(&["show", issue]);
    assert_eq!(settled["title"], winner);
    assert_eq!(instance.history(run)["stop_pending"], true);
    assert!(instance.issue(&["show", queued])["claim"].is_null());
    stop(origin, run, &execution.to_string());
    let next = frame(&mut stream);
    assert_eq!(instance.history(run)["stop_pending"], false);
    assert_eq!(next["state"], WorkflowStateId::IMPLEMENT.as_str());
    assert!(instance.issue(&["show", queued])["claim"].is_null());
}

#[test]
fn task_edit_rolls_back_when_activity_insert_fails() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let created = instance.issue(&["create", "--title", "original task"]);
    let issue = created["issue_id"].as_str().unwrap();
    let before = instance.issue(&["show", issue]);
    let activity = issue_activity_as(&instance.url, issue, 0, &instance.owner);
    let body = json!({"task":"replacement","base_version":before["version"]});
    let database = instance.database();
    drop(server);

    let db = Connection::open(&database).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_edit BEFORE INSERT ON activity WHEN NEW.kind='issue_edited'
         BEGIN SELECT RAISE(ABORT,'fixture activity failure'); END;",
    )
    .unwrap();
    drop(db);

    let (server, instance) = instance.reopen();
    assert_eq!(
        edit(&instance.url, issue, &instance.owner, body.clone()).status(),
        500
    );
    assert_eq!(instance.issue(&["show", issue]), before);
    assert_eq!(
        issue_activity_as(&instance.url, issue, 0, &instance.owner),
        activity
    );
    drop(server);

    let db = Connection::open(&database).unwrap();
    db.execute_batch("DROP TRIGGER fail_edit").unwrap();
    drop(db);

    let (_server, instance) = instance.reopen();
    assert_eq!(
        edit(&instance.url, issue, &instance.owner, body).status(),
        204
    );
    let after = instance.issue(&["show", issue]);
    assert_eq!(after["title"], "replacement");
    assert_eq!(after["version"], 2);
    assert_eq!(
        issue_activity_as(&instance.url, issue, 0, &instance.owner)
            .last()
            .unwrap()["kind"],
        "issue_edited"
    );
}
