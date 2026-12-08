use super::*;

// Only historical-audit assertions need the internal identifier. CLI and API
// requests pass the returned version back unchanged.
pub(super) fn grant_audit_id(view: &Value) -> &str {
    let id = view["version"]
        .as_str()
        .unwrap()
        .rsplit_once('.')
        .unwrap()
        .1;
    assert!(Uuid::parse_str(id).is_ok());
    id
}

#[test]
fn owner_manages_named_integration_grant_with_observed_version() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = super::deployment::NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = instance.owner.as_str();
    let (_, integration) = super::integration_key::register_actor_with(
        instance.instance_cli(),
        url,
        owner,
        "tracer",
        &root.path().join("grant-actor.key"),
    );
    let client = http();
    client
        .post(format!("{}/v1/runners", instance.origin))
        .bearer_auth(owner)
        .json(&json!({"name":"fixture runner","bearer":RUNNER}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    let path = format!("{url}/v1/integrations/tracer/grant");
    let get = |key| client.get(&path).bearer_auth(key).send().unwrap();
    let put = |key, expected: &Value, grant| {
        client
            .put(&path)
            .bearer_auth(key)
            .json(&json!({"expected": expected,"grant": grant}))
            .send()
            .unwrap()
    };
    let read = |response: reqwest::blocking::Response| {
        response
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap()
    };
    let owner_cli = |args: &[&str]| {
        instance
            .instance_cli()
            .env("SHUNT_PROJECT", "ignored-for-integration")
            .args(["integration", "grant"])
            .args([args[0], "tracer"])
            .args(&args[1..])
            .output()
            .unwrap()
    };
    let cli_view = |args: &[&str]| {
        let out = owner_cli(args);
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let grant_events = || {
        rusqlite::Connection::open(instance.database())
            .unwrap()
            .query_row(
                "SELECT count(*) FROM activity WHERE kind IN ('external_project_granted','external_project_revoked')",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
    };
    let qualified_access = |project: &str| {
        client
            .get(format!("{url}/v1/projects/{project}/activity"))
            .bearer_auth(&integration)
            .send()
            .unwrap()
            .status()
    };

    for (actor, code) in [("not-registered", 404), ("Uppercase", 422)] {
        assert_eq!(
            client
                .get(format!("{url}/v1/integrations/{actor}/grant"))
                .bearer_auth(owner)
                .send()
                .unwrap()
                .status()
                .as_u16(),
            code
        );
    }

    let empty = cli_view(&["show"]);
    let zero = &empty["version"];
    let empty_token = zero.as_str().unwrap();
    assert_eq!(
        empty,
        json!({"scope":"none","project_ids":[],"capabilities":[],"version":zero})
    );
    for key in [
        RUNNER,
        integration.as_str(),
        "sk-shr-synthetic-invalid",
        "sk-shu-synthetic-invalid",
    ] {
        assert_eq!(get(key).status(), 403);
        assert_eq!(put(key, zero, json!({"scope":"all"})).status(), 403);
    }
    assert_eq!(get(owner).status(), 200);
    assert_eq!(
        put(owner, &json!({"generation":0}), json!({"scope":"all"})).status(),
        422
    );
    assert_eq!(
        put(owner, &json!("invalid"), json!({"scope":"all"})).status(),
        422
    );
    assert_eq!(
        put(owner, zero, json!({"scope":"all","project_ids":[]})).status(),
        422
    );
    assert_eq!(
        put(owner, zero, json!({"scope":"selected","project_ids":[]})).status(),
        422
    );
    assert_eq!(
        put(
            owner,
            zero,
            json!({"scope":"selected","project_ids":["missing"]})
        )
        .status(),
        404
    );
    assert_eq!(cli_view(&["revoke", "--base-version", empty_token]), empty);

    let settings = super::deployment::success(
        instance
            .cli()
            .env("SHUNT_PROJECT", "work/default")
            .args(["project", "show"]),
    );
    let workflow_id = settings["default_workflow_id"].as_str().unwrap();
    let workflow_revision =
        super::deployment::success(
            instance
                .instance_cli()
                .args(["workflow", "show", workflow_id]),
        )["revision"]
            .to_string();
    let create = |id, name| {
        let reference = format!("work/{id}");
        super::deployment::success(instance.cli().args([
            "project",
            "create",
            &reference,
            "--name",
            name,
            "--workflow-id",
            workflow_id,
            "--workflow-revision",
            &workflow_revision,
        ]))
    };
    create("ops", "Ops / West");
    create("peer", "Peer");
    assert_eq!(qualified_access("ops"), 403);

    let selected = cli_view(&["set", "ops", "default", "--base-version", empty_token]);
    let one = &selected["version"];
    assert_ne!(one, zero);
    let id = grant_audit_id(&selected);
    assert_eq!(
        selected,
        json!({"scope":"selected","project_ids":["default","ops"],"capabilities":[],"version":one})
    );
    assert_eq!(read(get(owner)), selected);
    assert_eq!(qualified_access("ops"), 200);
    assert_eq!(qualified_access("peer"), 403);

    let same = || json!({"scope":"selected","project_ids":["ops","default"]});
    let other_path = root.path().join("other-actor.key");
    super::integration_key::register_actor_with(
        instance.instance_cli(),
        url,
        owner,
        "other",
        &other_path,
    );
    let other_grant =
        super::integration_key::grant_actor_projects_with(url, owner, "other", &["default"]);
    let original = one.as_str().unwrap();
    for stale in [
        zero.clone(),
        other_grant["version"].clone(),
        json!(original.strip_suffix(id).unwrap().to_owned() + &Uuid::nil().to_string()),
        json!(original.replacen(".1.", ".2.", 1)),
    ] {
        assert_eq!(put(owner, &stale, same()).status(), 409);
        assert_eq!(put(owner, &stale, json!({"scope":"revoked"})).status(), 409);
    }
    assert_eq!(read(put(owner, one, same())), selected);

    let all = cli_view(&["set", "--all", "--base-version", one.as_str().unwrap()]);
    let two = &all["version"];
    assert_ne!(two, one);
    assert_eq!(
        all,
        json!({"scope":"all","project_ids":[],"capabilities":[],"version":two})
    );
    assert_eq!(read(put(owner, two, json!({"scope":"all"}))), all);
    create("future", "Future");
    assert_eq!(qualified_access("future"), 200);

    let revoked = cli_view(&["revoke", "--base-version", two.as_str().unwrap()]);
    let three = &revoked["version"];
    assert_ne!(three, two);
    assert_eq!(
        revoked,
        json!({"scope":"revoked","project_ids":[],"capabilities":[],"version":three})
    );
    assert_eq!(put(owner, two, json!({"scope":"revoked"})).status(), 409);
    assert_eq!(read(put(owner, three, json!({"scope":"revoked"}))), revoked);
    assert_eq!(read(get(owner)), revoked);
    for project in ["ops", "peer", "future"] {
        assert_eq!(qualified_access(project), 403);
    }
    assert_eq!(
        client
            .get(format!("{url}/v1/activity"))
            .bearer_auth(&integration)
            .send()
            .unwrap()
            .status(),
        403
    );
    drop(server);
    assert_eq!(grant_events(), 4);
}
