use super::blockers::Agent;
use super::declarations::{connect_work, register};
use super::deployment::{NamedInstance, success};
use super::integration_key::register_actor_with;
use super::named_backup::Snapshot;
use super::quarantine::{post, proposal_path};
use super::restore::stop_server;
use super::*;
use reqwest::{Method, blocking::Response};
use shunt::runner_declaration::Declaration;

const GRANT: &str = "/v1/integrations/supervisor/grant";
const KEY: &str = "/v1/integrations/supervisor/key";

fn request(url: &str, path: &str, key: &str, method: Method, body: Option<Value>) -> Response {
    let request = http()
        .request(method, format!("{url}{path}"))
        .bearer_auth(key);
    if let Some(body) = body {
        request.json(&body)
    } else {
        request
    }
    .send()
    .unwrap()
}

fn read(instance: &NamedInstance, path: &str) -> Value {
    ok(request(
        &instance.url,
        path,
        &instance.owner,
        Method::GET,
        None,
    ))
}

fn ok(response: Response) -> Value {
    if !response.status().is_success() {
        panic!(
            "unexpected response {}: {}",
            response.status(),
            response.text().unwrap()
        );
    }
    response.json().unwrap()
}

fn review(url: &str, path: &str, key: &str, decision: &str, version: i64) -> u16 {
    post(
        &format!("{url}{path}/review"),
        key,
        json!({"decision":decision,"base_version":version}),
    )
    .status()
    .as_u16()
}

#[test]
fn supervisor_grant_controls_quarantine_decisions_and_preserves_restore_history() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let origin = &instance.origin;
    let workflow = Uuid::new_v4().to_string();
    let initial_state = Uuid::new_v4().to_string();
    let next_state = Uuid::new_v4().to_string();
    instance.install_default_workflow(json!({
        "id":workflow,"name":"Review fixture","initial_state_id":initial_state,
        "states":[
            {"id":initial_state,"name":"Initial","position":0,"category":"active"},
            {"id":next_state,"name":"Next","position":1,"category":"active"}
        ],"transitions":[]
    }));
    success(instance.cli().args([
        "--project",
        "work/default",
        "project",
        "set-agent-pairs",
        &initial_state,
        "--base-revision",
        "0",
        "--pair",
        "local-command",
        "fixed",
    ]));
    let (credential, supervisor) = register_actor_with(
        instance.instance_cli(),
        url,
        &instance.owner,
        "supervisor",
        &root.path().join("synthetic-supervisor"),
    );
    let initial = read(&instance, GRANT);
    assert_eq!(initial["capabilities"], json!([]));
    let change_grant = |expected: &Value, grant: Value| {
        ok(request(
            url,
            GRANT,
            instance.owner.as_str(),
            Method::PUT,
            Some(json!({"expected":expected,"grant":grant})),
        ))
    };
    let workflow_path = format!("/v1/workflows/{workflow}");
    let original = read(&instance, &workflow_path);
    ok(post(
        &format!("{url}/v1/projects"),
        instance.owner.as_str(),
        json!({"id":"ops","name":"Ops","workflow_id":workflow,"workflow_revision":original["revision"]}),
    ));
    instance.configure_fixed_runner();
    let dependent = blockers::named_new_issue(&instance, "Wait for the proposed prerequisite");
    let declared =
        serde_json::to_value(Declaration::local_command().with_enabled_agents(Some(vec![
        format!("work/default/{workflow}/{initial_state}").parse().unwrap(),
    ])))
        .unwrap();
    let mut stream = BufReader::new(
        connect_work(origin, RUNNER, &declared, WAIT)
            .error_for_status()
            .unwrap(),
    );
    let offer = frame(&mut stream);
    let agent = Agent::admit(
        origin,
        (stream, ok(register(origin, Uuid::new_v4(), &offer))),
    );
    let foreign = ok(post(
        &format!("{url}/v1/projects/ops/issues"),
        instance.owner.as_str(),
        json!({"request_id":Uuid::new_v4(),"title":"Outside the review grant"}),
    ));
    let propose = |title, blocks: Vec<&str>| {
        ok(post(&proposal_path(origin, agent.id()), agent.key(), json!({
            "execution_id":agent.execution,"request_id":Uuid::new_v4(),"title":title,"blocks":blocks,
        })))["issue_id"].as_str().unwrap().to_owned()
    };
    let approved = propose("Approve using the current workflow revision", vec![]);
    let rejected = propose("Reject the only effective blocker", vec![&dependent]);
    let pending = propose("Remain quarantined after withdrawal", vec![]);
    let path = |issue: &str| format!("/v1/projects/default/issues/{issue}");
    let show = |issue: &str| read(&instance, &path(issue));
    assert_eq!(show(&approved)["status"], "quarantined");
    assert_eq!(
        review(url, &path(&approved), &supervisor, "approve", 1),
        403
    );
    let create_only = change_grant(
        &initial["version"],
        json!({
            "scope":"selected","project_ids":["default"],"capabilities":["create-issue"]
        }),
    );
    assert_eq!(
        review(url, &path(&approved), &supervisor, "approve", 1),
        403
    );
    let allowed = change_grant(
        &create_only["version"],
        json!({
            "scope":"selected","project_ids":["default"],"capabilities":["review-proposals"]
        }),
    );
    assert_eq!(allowed["capabilities"], json!(["review-proposals"]));
    for key in [RUNNER, agent.key()] {
        assert_eq!(review(url, &path(&approved), key, "approve", 1), 403);
    }
    assert_eq!(
        review(
            url,
            &format!("/v1/issues/{approved}"),
            &supervisor,
            "approve",
            1
        ),
        403
    );
    assert_eq!(
        review(
            url,
            &format!("/v1/projects/missing/issues/{approved}"),
            &supervisor,
            "approve",
            1
        ),
        403
    );
    let foreign_path = format!(
        "/v1/projects/ops/issues/{}",
        foreign["issue_id"].as_str().unwrap()
    );
    assert_eq!(review(url, &foreign_path, &supervisor, "approve", 1), 403);
    assert_eq!(
        review(
            url,
            &path(&Uuid::nil().to_string()),
            &supervisor,
            "approve",
            1
        ),
        404
    );
    assert_eq!(
        review(url, &path(&dependent), &supervisor, "reject", 1),
        409
    );
    assert_eq!(
        review(url, &path(&approved), &supervisor, "approve", 2),
        409
    );
    assert_eq!(
        request(url, &path(&approved), &supervisor, Method::GET, None).status(),
        403
    );
    let consent_path = format!("{}/runner-consent", path(&approved));
    assert_eq!(
        request(url, &consent_path, &supervisor, Method::GET, None).status(),
        403
    );
    let consent_before = read(&instance, &consent_path)["allowed"].clone();

    let mut updated = original.clone();
    let states = updated["states"].as_array_mut().unwrap();
    states.push(
        json!({"id":Uuid::new_v4(),"name":"Staged","position":states.len(),"category":"backlog"}),
    );
    let publication = ok(request(
        url,
        &workflow_path,
        instance.owner.as_str(),
        Method::PUT,
        Some(updated),
    ));
    assert_eq!(
        publication["initial_state_id"],
        original["initial_state_id"]
    );
    assert_ne!(publication["revision"], original["revision"]);

    let result = command()
        .env("SHUNT_SERVER", origin)
        .env("SHUNT_API_KEY", &supervisor)
        .args([
            "--project",
            "work/default",
            "issue",
            "approve",
            &approved,
            "--base-version",
            "1",
        ])
        .output()
        .unwrap();
    assert!(
        result.status.success() && result.stdout.is_empty(),
        "{result:?}"
    );
    let entered = show(&approved);
    assert_eq!(entered["workflow_state"], initial_state);
    assert_eq!(entered["state_entry_version"], 2);
    assert_eq!(entered["proposal"]["reviewer"], "external:supervisor");
    assert_eq!(read(&instance, &consent_path)["allowed"], consent_before);
    assert_eq!(
        review(url, &path(&approved), &supervisor, "approve", 1),
        409
    );

    let rotated = ok(request(
        url,
        KEY,
        instance.owner.as_str(),
        Method::PUT,
        Some(json!({
            "operation":"rotate","expected":credential["version"],
        })),
    ));
    let active = rotated["bearer"].as_str().unwrap();
    let wildcard = change_grant(
        &allowed["version"],
        json!({"scope":"all","capabilities":["review-proposals"]}),
    );
    assert_eq!(review(url, &path(&rejected), &supervisor, "reject", 1), 403);
    let before = show(&dependent);
    assert_eq!(before["status"], "blocked");
    let mut feed = sse_stream(
        &format!(
            "{url}/v1/projects/default/issues/{dependent}/activity?kind=blocker_resolution_changed"
        ),
        instance.owner.as_str(),
        WAIT,
    );
    assert_eq!(frame(&mut feed)["type"], "opened");
    let issue = show(&rejected);
    let result = command()
        .env("SHUNT_SERVER", origin)
        .env("SHUNT_API_KEY", active)
        .args([
            "issue",
            "reject",
            &format!("work/default/{}", issue["number"]),
            "--base-version",
            &issue["version"].to_string(),
        ])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let update = loop {
        let notification = frame(&mut feed);
        if notification["type"] == "tail" {
            break notification["event"].clone();
        }
    };
    drop(feed);
    let after = show(&dependent);
    assert_ne!(after["status"], "blocked");
    assert_eq!(after["blockers"][0]["withdrawn"], true);
    assert_eq!(after["version"], before["version"].as_i64().unwrap() + 1);
    assert_eq!(update["kind"], "blocker_resolution_changed");
    assert_eq!(update["issue_id"], dependent);
    assert_eq!(update["issue_version"], after["version"]);
    assert_eq!(show(&rejected)["status"], "rejected");
    assert_eq!(
        show(&rejected)["proposal"]["reviewer"],
        "external:supervisor"
    );

    // Restore must accept a valid later entry, not just the approval entry.
    post(
        &format!("{url}{}/move", path(&approved)),
        instance.owner.as_str(),
        json!({"state":next_state,"base_version":entered["version"]}),
    )
    .error_for_status()
    .unwrap();
    let advanced = show(&approved);
    assert_eq!(advanced["workflow_state"], next_state);
    assert_eq!(advanced["state_entry_version"], 3);

    let withdrawn = change_grant(&wildcard["version"], json!({"scope":"revoked"}));
    assert_eq!(withdrawn["capabilities"], json!([]));
    assert_eq!(review(url, &path(&pending), active, "approve", 1), 403);
    assert_eq!(show(&pending)["status"], "quarantined");
    agent.finish(origin, 0);
    agent.stop(origin);
    drop(agent);
    stop_server(server);
    let snapshot = Snapshot::new(root.path(), &instance).unwrap();
    let restored_path = root.path().join("restored");
    let restored_database = snapshot.verify_and_restore(&restored_path);
    let (restored, instance) = NamedInstance::open(restored_path, "work", instance.owner);
    let endpoint = &instance.url;
    assert_eq!(
        read(&instance, &path(&approved))["proposal"],
        entered["proposal"]
    );
    assert_eq!(
        read(&instance, &path(&approved))["state_entry_version"],
        advanced["state_entry_version"]
    );
    assert_eq!(
        read(&instance, &path(&approved))["workflow_state"],
        next_state
    );
    assert_eq!(read(&instance, &path(&rejected))["status"], "rejected");
    assert_eq!(
        read(&instance, &path(&dependent))["version"],
        after["version"]
    );
    assert_eq!(review(endpoint, &path(&pending), active, "approve", 1), 403);
    stop_server(restored);

    let db = Connection::open(restored_database).unwrap();
    for (issue, key, kind, grant) in [
        (
            &approved,
            &credential["credential_id"],
            "proposal_approved",
            &allowed,
        ),
        (
            &rejected,
            &rotated["credential_id"],
            "proposal_rejected",
            &wildcard,
        ),
    ] {
        let actual: (String, String, String, String, i64) = db.query_row(
            "SELECT a.kind,a.actor,m.credential_id,m.grant_id,a.definition_revision FROM external_proposal_review_audit m
             JOIN activity a USING(sequence) WHERE m.child=?",
            [issue], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)),
        ).unwrap();
        assert_eq!(
            actual,
            (
                kind.into(),
                "external:supervisor".into(),
                key.as_str().unwrap().into(),
                super::integration_grant::grant_audit_id(grant).into(),
                publication["revision"].as_i64().unwrap(),
            )
        );
    }
    drop(db);
    let invalid_history = |name: &str, change: &str, value: &str| {
        snapshot
            .reject_with(
                change,
                [value, approved.as_str()],
                "inconsistent integration proposal review",
                &root.path().join(name),
            )
            .unwrap();
    };
    invalid_history(
        "approval-with-stale-state",
        "UPDATE issues SET workflow_state=?1 WHERE id=?2",
        &initial_state,
    );
    invalid_history(
        "approval-with-stale-entry",
        "UPDATE issues SET state_entry_version=?1 WHERE id=?2",
        "2",
    );
    // A later credential is valid history, but cannot account for the earlier decision.
    invalid_history(
        "approval-with-later-credential",
        "UPDATE external_proposal_review_audit SET credential_id=?1 WHERE child=?2",
        rotated["credential_id"].as_str().unwrap(),
    );
}
