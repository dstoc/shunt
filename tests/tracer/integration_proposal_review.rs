use super::blockers::{Agent, new_issue};
use super::declarations::install_agent_policy;
use super::integration_key::register_actor;
use super::quarantine::{post, proposal_path};
use super::restore::{restore_copy, stop_server};
use super::*;
use reqwest::{Method, blocking::Response};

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

fn read(url: &str, path: &str) -> Value {
    ok(request(url, path, USER, Method::GET, None))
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
    let mut fixture = Fixture::new();
    let definition = fixture.root.path().join("supervisor-review-workflow.json");
    let workflow = Uuid::new_v4().to_string();
    let initial_state = Uuid::new_v4().to_string();
    let next_state = Uuid::new_v4().to_string();
    fs::write(
        &definition,
        json!({
            "id":workflow,"revision":13,"name":"Review fixture","initial_state_id":initial_state,
            "states":[
                {"id":initial_state,"name":"Initial","position":0,"category":"active"},
                {"id":next_state,"name":"Next","position":1,"category":"active"}
            ],"transitions":[]
        })
        .to_string(),
    )
    .unwrap();
    let (server, url) = fixture.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    select_fixture_workflow(&url, "default", &workflow);
    allow_fixed_pair(&url, "default", &initial_state);
    let (credential, supervisor) = register_actor(
        &url,
        "supervisor",
        &fixture.root.path().join("synthetic-supervisor"),
    );
    let initial = read(&url, GRANT);
    assert_eq!(initial["review_proposals"], false);
    let change_grant = |expected: &Value, grant: Value| {
        ok(request(
            &url,
            GRANT,
            USER,
            Method::PUT,
            Some(json!({"expected":expected,"grant":grant})),
        ))
    };
    let workflow_path = format!("/v1/workflows/{workflow}");
    let original = read(&url, &workflow_path);
    ok(post(
        &format!("{url}/v1/projects"),
        USER,
        json!({"id":"ops","name":"Ops","workflow_id":workflow,"workflow_revision":original["revision"]}),
    ));
    install_agent_policy(&url);
    let dependent = new_issue(&url, "Wait for the proposed prerequisite");
    let agent = Agent::start(&url);
    let foreign = ok(post(
        &format!("{url}/v1/projects/ops/issues"),
        USER,
        json!({"request_id":Uuid::new_v4(),"title":"Outside the review grant"}),
    ));
    let propose = |title, blocks: Vec<&str>| {
        ok(post(&proposal_path(&url, agent.id()), agent.key(), json!({
            "execution_id":agent.execution,"request_id":Uuid::new_v4(),"title":title,"blocks":blocks,
        })))["issue_id"].as_str().unwrap().to_owned()
    };
    let approved = propose("Approve using the current workflow revision", vec![]);
    let rejected = propose("Reject the only effective blocker", vec![&dependent]);
    let pending = propose("Remain quarantined after withdrawal", vec![]);
    let path = |issue: &str| format!("/v1/projects/default/issues/{issue}");
    let show = |issue: &str| read(&url, &path(issue));
    assert_eq!(show(&approved)["status"], "quarantined");
    assert_eq!(
        review(&url, &path(&approved), &supervisor, "approve", 1),
        403
    );
    let create_only = change_grant(
        &initial["version"],
        json!({
            "scope":"selected","project_ids":["default"],"create_issue":true
        }),
    );
    assert_eq!(
        review(&url, &path(&approved), &supervisor, "approve", 1),
        403
    );
    let allowed = change_grant(
        &create_only["version"],
        json!({
            "scope":"selected","project_ids":["default"],"review_proposals":true
        }),
    );
    assert_eq!(allowed["review_proposals"], true);
    assert_eq!(allowed["create_issue"], false);
    assert_eq!(allowed["direct_move"], false);
    for key in [RUNNER, agent.key()] {
        assert_eq!(review(&url, &path(&approved), key, "approve", 1), 403);
    }
    assert_eq!(
        review(
            &url,
            &format!("/v1/issues/{approved}"),
            &supervisor,
            "approve",
            1
        ),
        403
    );
    assert_eq!(
        review(
            &url,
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
    assert_eq!(review(&url, &foreign_path, &supervisor, "approve", 1), 403);
    assert_eq!(
        review(
            &url,
            &path(&Uuid::nil().to_string()),
            &supervisor,
            "approve",
            1
        ),
        404
    );
    assert_eq!(
        review(&url, &path(&dependent), &supervisor, "reject", 1),
        409
    );
    assert_eq!(
        review(&url, &path(&approved), &supervisor, "approve", 2),
        409
    );
    assert_eq!(
        request(&url, &path(&approved), &supervisor, Method::GET, None).status(),
        403
    );
    let consent_path = format!("{}/runner-consent", path(&approved));
    assert_eq!(
        request(&url, &consent_path, &supervisor, Method::GET, None).status(),
        403
    );
    let consent_before = read(&url, &consent_path)["allowed"].clone();

    let mut updated = original.clone();
    let states = updated["states"].as_array_mut().unwrap();
    states.push(
        json!({"id":Uuid::new_v4(),"name":"Staged","position":states.len(),"category":"backlog"}),
    );
    let publication = ok(request(
        &url,
        &workflow_path,
        USER,
        Method::PUT,
        Some(updated),
    ));
    assert_eq!(
        publication["initial_state_id"],
        original["initial_state_id"]
    );
    assert_ne!(publication["revision"], original["revision"]);

    let result = command()
        .env("SHUNT_SERVER", &url)
        .env("SHUNT_API_KEY", &supervisor)
        .args([
            "--project",
            "default",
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
    assert_eq!(read(&url, &consent_path)["allowed"], consent_before);
    assert_eq!(
        review(&url, &path(&approved), &supervisor, "approve", 1),
        409
    );

    let rotated = ok(request(
        &url,
        KEY,
        USER,
        Method::PUT,
        Some(json!({
            "operation":"rotate","expected":credential["version"],
        })),
    ));
    let active = rotated["bearer"].as_str().unwrap();
    let wildcard = change_grant(
        &allowed["version"],
        json!({"scope":"all","review_proposals":true}),
    );
    assert_eq!(
        review(&url, &path(&rejected), &supervisor, "reject", 1),
        403
    );
    let before = show(&dependent);
    assert_eq!(before["status"], "blocked");
    let mut feed = sse_stream(
        &format!("{url}/v1/issues/{dependent}/activity?kind=blocker_resolution_changed"),
        USER,
        WAIT,
    );
    assert_eq!(frame(&mut feed)["type"], "opened");
    let issue = show(&rejected);
    let result = command()
        .env("SHUNT_SERVER", &url)
        .env("SHUNT_API_KEY", active)
        .args([
            "issue",
            "reject",
            &format!("default/{}", issue["number"]),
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
        USER,
        json!({"state":next_state,"base_version":entered["version"]}),
    )
    .error_for_status()
    .unwrap();
    let advanced = show(&approved);
    assert_eq!(advanced["workflow_state"], next_state);
    assert_eq!(advanced["state_entry_version"], 3);

    let withdrawn = change_grant(&wildcard["version"], json!({"scope":"revoked"}));
    assert_eq!(withdrawn["review_proposals"], false);
    assert_eq!(review(&url, &path(&pending), active, "approve", 1), 403);
    assert_eq!(show(&pending)["status"], "quarantined");
    agent.finish(&url, 0);
    agent.stop(&url);
    fixture.db = restore_copy(&fixture, server).join("shunt.sqlite");
    let (restored, endpoint) = fixture.server("");
    assert_eq!(
        read(&endpoint, &path(&approved))["proposal"],
        entered["proposal"]
    );
    assert_eq!(
        read(&endpoint, &path(&approved))["state_entry_version"],
        advanced["state_entry_version"]
    );
    assert_eq!(
        read(&endpoint, &path(&approved))["workflow_state"],
        next_state
    );
    assert_eq!(read(&endpoint, &path(&rejected))["status"], "rejected");
    assert_eq!(
        read(&endpoint, &path(&dependent))["version"],
        after["version"]
    );
    assert_eq!(
        review(&endpoint, &path(&pending), active, "approve", 1),
        403
    );
    stop_server(restored);

    let db = Connection::open(&fixture.db).unwrap();
    for (issue, key, kind, grant) in [
        (
            &approved,
            &credential["version"]["credential_id"],
            "proposal_approved",
            &allowed,
        ),
        (
            &rejected,
            &rotated["version"]["credential_id"],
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
                grant["version"]["grant_id"].as_str().unwrap().into(),
                publication["revision"].as_i64().unwrap(),
            )
        );
    }
    drop(db);
    let invalid_history = |name: &str, change: &str, value: &str| {
        let source = fixture.root.path().join(format!("{name}.sqlite"));
        fs::copy(&fixture.db, &source).unwrap();
        let altered = Connection::open(&source).unwrap();
        assert_eq!(
            altered.execute(change, [value, approved.as_str()]).unwrap(),
            1
        );
        drop(altered);

        let invalid = fixture.root.path().join(name);
        let output = command()
            .args(["backup", "create"])
            .arg(&source)
            .arg(&invalid)
            .output()
            .unwrap();
        assert!(!output.status.success() && !invalid.exists(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("inconsistent integration proposal review"),
            "{output:?}"
        );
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
        rotated["version"]["credential_id"].as_str().unwrap(),
    );
}
