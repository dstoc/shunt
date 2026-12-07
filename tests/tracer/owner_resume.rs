use super::deployment::NamedInstance;
use super::integration_key::register_actor_with;
use super::quarantine::post;
use super::restore::stop_server;
use super::*;
use shunt::claim_lifecycle::STALL_LIMIT;

#[test]
fn owner_resumes_parked_issues_in_the_selected_project() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;

    let project: Value = http()
        .get(format!("{url}/v1/projects/default/pickup"))
        .bearer_auth(&instance.owner)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let workflow_id = project["default_workflow_id"].as_str().unwrap();
    let workflow: Value = http()
        .get(format!("{url}/v1/workflows/{workflow_id}"))
        .bearer_auth(&instance.owner)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let created = post(
        &format!("{url}/v1/projects"),
        &instance.owner,
        json!({
            "id":"ops","name":"Ops Team",
            "workflow_id":workflow_id,
            "workflow_revision":workflow["revision"]
        }),
    );
    let status = created.status();
    assert!(
        status.is_success(),
        "project creation failed ({status}): {}",
        created.text().unwrap()
    );
    for (project, task) in [
        ("default", "Default issue"),
        ("ops", "Parked issue"),
        ("ops", "Second parked issue"),
    ] {
        post(
            &format!("{url}/v1/projects/{project}/issues"),
            &instance.owner,
            json!({"title":task,"request_id":Uuid::new_v4()}),
        )
        .error_for_status()
        .unwrap();
    }
    stop_server(server);
    let db = Connection::open(instance.database()).unwrap();
    // The existing default-project tracer parks work through real stalls.
    // Seed only the strikes here to isolate resume scope and selector behavior.
    assert_eq!(
        db.execute("UPDATE issues SET strikes=?", [STALL_LIMIT.get()])
            .unwrap(),
        3,
    );
    drop(db);
    let (server, instance) = instance.reopen();
    let url = &instance.url;
    let show = |reference: &str| instance.issue(&["show", reference]);
    let local = show("work/default/1");
    let first = show("work/ops/1");
    let second = show("work/ops/2");
    assert_eq!(local["status"], "parked");
    assert_eq!(first["status"], "parked");
    assert_eq!(second["status"], "parked");
    let id = first["issue_id"].as_str().unwrap();
    let version = first["version"].as_i64().unwrap();
    let path = format!("/v1/projects/ops/issues/{id}");
    let resume = |path: &str, key: &str, version| {
        post(
            &format!("{url}{path}/resume"),
            key,
            json!({"base_version":version}),
        )
    };
    let (_, integration) = register_actor_with(
        instance.instance_cli(),
        url,
        &instance.owner,
        "tracer",
        &root.path().join("integration.key"),
    );
    for key in [integration.as_str(), RUNNER] {
        assert_eq!(resume(&path, key, version).status(), 403);
    }
    for wrong in [
        format!("/v1/projects/default/issues/{id}"),
        format!("/v1/projects/default/issues/{}", Uuid::nil()),
        format!("/v1/issues/{id}"),
    ] {
        assert_eq!(resume(&wrong, &instance.owner, version).status(), 404);
    }
    assert_eq!(
        resume("/v1/issues/1", &instance.owner, version).status(),
        400
    );
    assert_eq!(
        resume("/v1/projects/auto/issues/1", &instance.owner, version).status(),
        404
    );
    let stale = resume(&path, &instance.owner, version + 1);
    assert_eq!(stale.status(), 409);
    assert_eq!(
        stale.text().unwrap(),
        format!("stale issue version. Fetch the current issue with GET {path}")
    );
    assert_eq!(show("work/ops/1"), first);
    assert_eq!(show("work/default/1"), local);

    let set_project = |endpoint: &str, body: Value| {
        http()
            .put(format!("{url}/v1/projects/ops/{endpoint}"))
            .bearer_auth(&instance.owner)
            .json(&body)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap()
    };
    set_project("pickup", json!({"base_revision":1,"paused":true}));
    set_project("archive", json!({"base_revision":1,"archived":true}));
    let archived = resume(&path, &instance.owner, version);
    assert_eq!(archived.status(), 409);
    assert_eq!(archived.text().unwrap(), "project is archived");
    let wrong = format!(
        "/v1/projects/ops/issues/{}",
        local["issue_id"].as_str().unwrap()
    );
    assert_eq!(resume(&wrong, &instance.owner, version).status(), 404);
    let reopened = set_project("archive", json!({"base_revision":2,"archived":false}));
    assert_eq!(reopened["paused"], true);

    let command = |ambient, reference, base_version: i64| {
        command()
            .env("SHUNT_API_KEY", &instance.owner)
            .env("SHUNT_SERVER", &instance.origin)
            .env("SHUNT_PROJECT", ambient)
            .args([
                "issue",
                "resume",
                reference,
                "--base-version",
                &base_version.to_string(),
            ])
            .output()
            .unwrap()
    };
    let rejected = command("work/default", "work/ops/1", version + 1);
    assert!(!rejected.status.success(), "{rejected:?}");
    let stderr = String::from_utf8(rejected.stderr).unwrap();
    assert!(
        stderr.contains("GET /instances/work/v1/projects/ops/issues/1"),
        "{stderr}"
    );

    let resumed = command("work/default", "work/ops/1", version);
    assert!(resumed.status.success(), "{resumed:?}");
    let current = show("work/ops/1");
    assert_eq!(current["version"], version + 1);
    assert_eq!(current["strikes"], 0);
    for field in ["workflow_state", "state_entry_version", "claim"] {
        assert_eq!(current[field], first[field]);
    }
    assert_eq!(resume(&path, &instance.owner, version).status(), 409);

    let version = second["version"].as_i64().unwrap();
    let resumed = command("work/ops", "2", version);
    assert!(resumed.status.success(), "{resumed:?}");
    assert_eq!(show("work/ops/2")["version"], version + 1);
    assert_eq!(show("work/ops/2")["strikes"], 0);
    assert_eq!(show("work/default/1"), local);
    stop_server(server);
    let db = Connection::open(instance.database()).unwrap();
    let events = |issue: &str| -> i64 {
        db.query_row(
            "SELECT count(*) FROM activity WHERE kind='issue_retry_resumed' AND issue_id=?",
            [issue],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(events(id), 1);
    assert_eq!(events(second["issue_id"].as_str().unwrap()), 1);
    assert_eq!(events(local["issue_id"].as_str().unwrap()), 0);
}
