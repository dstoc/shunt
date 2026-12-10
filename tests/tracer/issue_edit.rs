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
    assert_eq!(edit(url, issue, owner, json!({})).status(), 422);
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
                "--title",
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
    let events = issue_activity_as(url, issue, 0, owner);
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
fn cli_issue_edit_patches_selected_fields_in_one_version() {
    use std::io::Write;
    use std::process::Stdio;
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let id = instance.issue(&["create", "--title", "Old", "--description", "Original"]);
    let issue = id["issue_id"].as_str().unwrap();
    let command = || {
        let mut cmd = instance.cli();
        cmd.env("SHUNT_PROJECT", "work/default")
            .args(["issue", "edit", issue]);
        cmd
    };
    assert!(!command().output().unwrap().status.success());
    let output = command()
        .args(["--title", "Renamed", "--description", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut child = output;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"## Edited\n\nBody\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let shown = instance.issue(&["show", issue]);
    assert_eq!(shown["title"], "Renamed");
    assert_eq!(shown["description"], "## Edited\n\nBody\n");
    assert_eq!(shown["version"], 2);
    assert_eq!(
        edit(
            &instance.url,
            issue,
            &instance.owner,
            json!({
                "task":"Not applied","description":"x".repeat(8193)
            })
        )
        .status(),
        422
    );
    assert_eq!(instance.issue(&["show", issue]), shown);
    assert!(
        command()
            .args(["--description", ""])
            .output()
            .unwrap()
            .status
            .success()
    );
    let cleared = instance.issue(&["show", issue]);
    assert_eq!(cleared["title"], "Renamed");
    assert!(cleared["description"].is_null());
    assert_eq!(cleared["version"], 3);
}
