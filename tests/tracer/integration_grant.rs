use super::*;

#[test]
fn owner_manages_named_integration_grant_with_observed_version() {
    let fixture = Fixture::new();
    let (server, url) =
        fixture.server_unprovisioned_with_command(command(), "", "127.0.0.1:0", None);
    register_fixture_runner(&url, RUNNER).unwrap();
    let (_, integration) =
        super::integration_key::register(&url, &fixture.root.path().join("grant-actor.key"));
    let client = http();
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
        command()
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", &url)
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
        rusqlite::Connection::open(&fixture.db)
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
                .bearer_auth(USER)
                .send()
                .unwrap()
                .status()
                .as_u16(),
            code
        );
    }

    let empty = cli_view(&["show"]);
    let zero = &empty["version"];
    let binding = zero["binding"].as_str().unwrap();
    assert!(Uuid::parse_str(binding).is_ok());
    assert_eq!(
        empty,
        json!({"scope":"none","project_ids":[],"direct_move":false,"create_issue":false,"review_proposals":false,"edit_context":false,"edit_journal":false,"version":{"generation":0,"grant_id":null,"binding":binding}})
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
    assert_eq!(get(USER).status(), 200);
    assert_eq!(
        put(
            USER,
            &json!({"generation":0,"binding":binding}),
            json!({"scope":"all"})
        )
        .status(),
        422
    );
    assert_eq!(
        put(
            USER,
            &json!({"generation":0,"grant_id":null}),
            json!({"scope":"all"})
        )
        .status(),
        422
    );
    assert_eq!(
        put(USER, zero, json!({"scope":"all","project_ids":[]})).status(),
        422
    );
    assert_eq!(
        put(USER, zero, json!({"scope":"selected","project_ids":[]})).status(),
        422
    );
    assert_eq!(
        put(
            USER,
            zero,
            json!({"scope":"selected","project_ids":["missing"]})
        )
        .status(),
        404
    );
    assert_eq!(
        cli_view(&[
            "revoke",
            "--base-binding",
            binding,
            "--base-generation",
            "0",
            "--base-grant-id",
            "none"
        ]),
        empty
    );

    let project = |args: &[&str]| {
        let out = command()
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", &url)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let settings = project(&["project", "show"]);
    let workflow_id = settings["default_workflow_id"].as_str().unwrap();
    let workflow_revision =
        project(&["workflow", "definition", "show", workflow_id])["revision"].to_string();
    let create = |id, name| {
        project(&[
            "project",
            "create",
            id,
            "--name",
            name,
            "--workflow-id",
            workflow_id,
            "--workflow-revision",
            &workflow_revision,
        ])
    };
    create("ops", "Ops / West");
    create("peer", "Peer");
    assert_eq!(qualified_access("ops"), 403);

    let selected = cli_view(&[
        "set",
        "ops",
        "default",
        "--base-binding",
        binding,
        "--base-generation",
        "0",
        "--base-grant-id",
        "none",
    ]);
    let one = &selected["version"];
    assert_eq!(one["generation"], 1);
    let id = one["grant_id"].as_str().unwrap();
    assert!(Uuid::parse_str(id).is_ok());
    assert_eq!(
        selected,
        json!({"scope":"selected","project_ids":["default","ops"],"direct_move":false,"create_issue":false,"review_proposals":false,"edit_context":false,"edit_journal":false,"version":one})
    );
    assert_eq!(read(get(USER)), selected);
    assert_eq!(qualified_access("ops"), 200);
    assert_eq!(qualified_access("peer"), 403);

    let same = || json!({"scope":"selected","project_ids":["ops","default"]});
    for stale in [
        zero.clone(),
        json!({"generation":1,"grant_id":null,"binding":binding}),
        json!({"generation":1,"grant_id":Uuid::nil(),"binding":binding}),
        json!({"generation":0,"grant_id":id,"binding":binding}),
        json!({"generation":1,"grant_id":id,"binding":Uuid::nil()}),
    ] {
        assert_eq!(put(USER, &stale, same()).status(), 409);
        assert_eq!(put(USER, &stale, json!({"scope":"revoked"})).status(), 409);
    }
    assert_eq!(read(put(USER, one, same())), selected);

    let all = cli_view(&[
        "set",
        "--all",
        "--base-binding",
        binding,
        "--base-generation",
        "1",
        "--base-grant-id",
        id,
    ]);
    let two = &all["version"];
    let id = two["grant_id"].as_str().unwrap();
    assert_eq!(two["generation"], 2);
    assert_eq!(
        all,
        json!({"scope":"all","project_ids":[],"direct_move":false,"create_issue":false,"review_proposals":false,"edit_context":false,"edit_journal":false,"version":two})
    );
    assert_eq!(read(put(USER, two, json!({"scope":"all"}))), all);
    create("future", "Future");
    assert_eq!(qualified_access("future"), 200);

    let revoked = cli_view(&[
        "revoke",
        "--base-binding",
        binding,
        "--base-generation",
        "2",
        "--base-grant-id",
        id,
    ]);
    let three = &revoked["version"];
    assert_eq!(three["generation"], 3);
    assert_eq!(
        revoked,
        json!({"scope":"revoked","project_ids":[],"direct_move":false,"create_issue":false,"review_proposals":false,"edit_context":false,"edit_journal":false,"version":three})
    );
    assert_eq!(put(USER, two, json!({"scope":"revoked"})).status(), 409);
    assert_eq!(read(put(USER, three, json!({"scope":"revoked"}))), revoked);
    assert_eq!(read(get(USER)), revoked);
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
    assert_eq!(grant_events(), 3);
}
