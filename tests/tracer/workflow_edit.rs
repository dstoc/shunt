use super::activity::{stop_activity_server, stream};
use super::declarations::install_routing_policy;
use super::transitions::{actor_write, observed};
use super::*;
use reqwest::blocking::Response;

const STARTER: &str = "66978f1f-b3c7-4f83-8af8-a5a69c2b8b0d";
const IMPORTED: &str = "10000000-0000-4000-8000-000000000020";
const ROUTING: &str = r#"package shunt.routing
    destination := {"kind":"external_actor","actor":"tracer"} if input.issue.task in ["actor","unaffected"]
    destination := {"kind":"agent"} if not input.issue.task in ["actor","unaffected"]"#;

fn read(url: &str, id: &str, revision: Option<u32>, key: &str) -> Response {
    let request = http()
        .get(format!("{url}/v1/workflows/{id}"))
        .bearer_auth(key);
    match revision {
        Some(revision) => request.query(&[("revision", revision)]),
        None => request,
    }
    .send()
    .unwrap()
}

fn head(url: &str, id: &str) -> Value {
    read(url, id, None, USER)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap()
}

fn edit(url: &str, key: &str, graph: &Value) -> Response {
    edit_for(url, STARTER, key, graph)
}

fn edit_for(url: &str, workflow: &str, key: &str, graph: &Value) -> Response {
    http()
        .put(format!("{url}/v1/workflows/{workflow}"))
        .bearer_auth(key)
        .json(graph)
        .send()
        .unwrap()
}

#[test]
fn owner_edit_checks_head_and_invalidates_only_its_workflow() {
    let mut f = Fixture::new();
    let (server, url) = activation::installed(&f);
    install_routing_policy(&url, ROUTING);
    let create = |task| {
        cli(&url, &["create", "--title", task])["issue_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let claimed = create("claimed");
    let candidate = create("candidate");
    let routed = create("actor");
    select_fixture_workflow(&url, "default", IMPORTED);
    let unrelated = activation::imported(&url, "unaffected");
    select_fixture_workflow(&url, "default", STARTER);
    let other_before = head(&url, IMPORTED);
    let unaffected_route = observed(&url, &unrelated);
    let actor_before = observed(&url, &routed);
    let agent = blockers::Agent::start(&url);
    let live = agent.claim(&url, &claimed);
    let stale_candidate = agent.candidate(&url, &candidate);
    let action = |base_version: &Value, revision: &Value| {
        quarantine::post(
            &format!("{url}/v1/agents/{}/claims/{live}/action", agent.id()),
            agent.key(),
            json!({"execution_id":agent.execution,"action":"complete",
                "body":{"base_version":base_version,"workflow_revision":revision}}),
        )
    };
    let claimed_before = cli(&url, &["show", &claimed]);
    let original = head(&url, STARTER);
    let mut publication = original.clone();
    publication["states"][0]["name"] = json!("Build");
    let mut competitor = publication.clone();
    competitor["states"][0]["name"] = json!("Implement change");
    let feed = format!("{url}/v1/issues/{unrelated}/activity?kind=workflow_definition_published");
    let initial_cursor = frame(&mut stream(&feed))["high_water"].as_i64().unwrap();

    for key in [RUNNER, EXTERNAL, agent.key()] {
        assert_eq!(read(&url, STARTER, None, key).status(), 403);
        assert_eq!(edit(&url, key, &publication).status(), 403);
    }
    for invalid in [
        ("initial_state_id", original["states"][1]["id"].clone()),
        ("id", json!(IMPORTED)),
    ] {
        let mut graph = publication.clone();
        graph[invalid.0] = invalid.1;
        assert_eq!(edit(&url, USER, &graph).status(), 422);
    }
    let mut graph = publication.clone();
    graph["states"][0]["category"] = json!("backlog");
    assert_eq!(edit(&url, USER, &graph).status(), 422);
    graph["states"] = json!([original["states"][0]]);
    assert_eq!(edit(&url, USER, &graph).status(), 422);

    let barrier = std::sync::Barrier::new(2);
    let mut statuses = thread::scope(|scope| {
        // Both requests carry the original observation regardless of arrival order.
        let first = || {
            barrier.wait();
            edit(&url, USER, &publication).status().as_u16()
        };
        let second = || {
            barrier.wait();
            edit(&url, USER, &competitor).status().as_u16()
        };
        let first = scope.spawn(first);
        let second = scope.spawn(second);
        [first.join().unwrap(), second.join().unwrap()]
    });
    statuses.sort();
    assert_eq!(statuses, [200, 409]);
    let current = head(&url, STARTER);
    assert_ne!(current["revision"], original["revision"]);
    assert_eq!(current["initial_state_id"], original["initial_state_id"]);
    assert_eq!(head(&url, IMPORTED), other_before);
    assert_eq!(observed(&url, &unrelated), unaffected_route);
    assert_eq!(
        action(&claimed_before["version"], &original["revision"]).status(),
        409
    );
    let actor_base = json!({"base_version":actor_before["version"]});
    assert_eq!(
        actor_write(
            &url,
            &routed,
            "complete",
            EXTERNAL,
            &actor_before,
            actor_base.clone()
        )
        .status(),
        409
    );
    let fresh = agent.candidate(&url, &candidate);
    assert_eq!(fresh, stale_candidate);
    assert!(
        agent
            .pickup(&url, agent.request(stale_candidate))
            .status()
            .is_success()
    );
    let actor_after = observed(&url, &routed);
    assert_ne!(
        actor_after["route_decision"],
        actor_before["route_decision"]
    );
    assert_eq!(actor_after["version"], actor_before["version"]);
    assert_eq!(actor_after["workflow_revision"], current["revision"]);
    assert_eq!(
        actor_write(
            &url,
            &routed,
            "complete",
            EXTERNAL,
            &actor_after,
            json!({"base_version":actor_after["version"].as_i64().unwrap() - 1})
        )
        .status(),
        409
    );

    let mut replay = stream(&format!("{feed}&after={initial_cursor}"));
    let snapshot = frame(&mut replay);
    let checkpoint = frame(&mut replay);
    assert_eq!(checkpoint["type"], "checkpoint");
    assert_eq!(checkpoint["through"], snapshot["high_water"]);
    assert!(checkpoint["through"].as_i64().unwrap() > initial_cursor);
    drop(replay);

    assert_eq!(
        action(&claimed_before["version"], &current["revision"]).status(),
        200
    );
    assert_eq!(
        actor_write(
            &url,
            &routed,
            "complete",
            EXTERNAL,
            &actor_after,
            actor_base
        )
        .status(),
        200
    );
    let old_path = f.root.path().join("starter.json");
    fs::write(&old_path, original.to_string()).unwrap();
    stop_activity_server(server);
    let db = Connection::open(&f.db).unwrap();
    let published: Vec<(String,u32)> = db.prepare(
        "SELECT actor,definition_revision FROM activity WHERE kind='workflow_definition_published' ORDER BY sequence",
    ).unwrap().query_map([], |row| Ok((row.get(0)?,row.get(1)?))).unwrap()
        .collect::<rusqlite::Result<_>>().unwrap();
    assert_eq!(
        published,
        [
            ("server".into(), 2),
            ("server".into(), 13),
            ("user".into(), current["revision"].as_u64().unwrap() as u32)
        ]
    );
    let revisions: u32 = db
        .query_row(
            "SELECT count(*) FROM workflow_definitions WHERE workflow_id=?",
            [STARTER],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(revisions, 2);
    drop(db);

    let (server, url) = f.server_with_workflow("", "127.0.0.1:0", Some(&old_path));
    assert_eq!(head(&url, STARTER), current);
    assert_eq!(
        read(&url, STARTER, Some(2), USER).json::<Value>().unwrap(),
        original
    );
    assert_eq!(read(&url, IMPORTED, Some(2), USER).status(), 404);
    f.db = restore::restore_copy(&f, server).join("shunt.sqlite");
    let (_server, url) = f.server("");
    assert_eq!(head(&url, STARTER), current);
    assert_eq!(
        read(&url, STARTER, Some(2), USER).json::<Value>().unwrap(),
        original
    );
    let held = edit(&url, USER, &current);
    assert_eq!(held.status(), 409);
    assert_eq!(held.text().unwrap(), "dispatch held after restore");
}

fn rejected_startup(_f: &Fixture, database: &Path, definition: Option<&Path>) -> String {
    let mut serve = command();
    serve
        .env("SHUNT_USER_KEY", USER)
        .env("SHUNT_SERVER_SEED", SEED)
        .args(["serve", "--listen", "127.0.0.1:0", "--database"])
        .arg(database)
        .stderr(Stdio::piped());
    if let Some(definition) = definition {
        serve.arg("--workflow-definition").arg(definition);
    }
    let mut rejected = Process(serve.spawn().unwrap());
    assert!(!rejected.wait_for_exit().success());
    std::io::read_to_string(rejected.0.stderr.take().unwrap()).unwrap()
}

#[test]
fn publication_failure_rolls_back_the_head_and_route_before_cli_retry() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    install_routing_policy(&url, ROUTING);
    let issue = cli(&url, &["create", "--title", "actor"])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let route = observed(&url, &issue);
    let original = head(&url, STARTER);
    let mut edited = original.clone();
    edited["description"] = json!("A bounded description edit");
    stop_activity_server(server);
    Connection::open(&f.db)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_definition_event BEFORE INSERT ON activity
         WHEN NEW.kind='workflow_definition_published' BEGIN SELECT RAISE(ABORT,'fixture'); END;",
        )
        .unwrap();
    let (server, url) = f.server("");
    assert_eq!(edit(&url, USER, &edited).status(), 500);
    let id = Uuid::new_v4().to_string();
    let state = Uuid::new_v4();
    let fresh = json!({
        "id":id, "name":"Rollback workflow", "initial_state_id":state,
        "states":[{"id":state,"name":"Ready","category":"active","position":0}],
        "transitions":[]
    });
    assert_eq!(
        http()
            .post(format!("{url}/v1/workflows"))
            .bearer_auth(USER)
            .json(&fresh)
            .send()
            .unwrap()
            .status(),
        500
    );
    assert_eq!(read(&url, &id, None, USER).status(), 404);
    assert_eq!(head(&url, STARTER), original);
    assert_eq!(observed(&url, &issue), route);
    stop_activity_server(server);
    let db = Connection::open(&f.db).unwrap();
    let counts: (u32,u32) = db.query_row(
        "SELECT (SELECT count(*) FROM workflow_definitions),
                (SELECT count(*) FROM activity WHERE kind IN ('workflow_definition_published','route_exited'))",
        [], |r| Ok((r.get(0)?,r.get(1)?)),
    ).unwrap();
    assert_eq!(counts, (1, 1));
    db.execute_batch("DROP TRIGGER reject_definition_event")
        .unwrap();
    drop(db);
    let (server, url) = f.server("");
    let call = |args: &[&str]| {
        let output = command()
            .env("SHUNT_API_KEY", USER)
            .env_remove("SHUNT_EXTERNAL_KEY")
            .env("SHUNT_SERVER", &url)
            .args(["workflow", "definition"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    assert_eq!(call(&["show", STARTER]), original);
    let path = f.root.path().join("edit.json");
    fs::write(&path, edited.to_string()).unwrap();
    let published = call(&["edit", STARTER, path.to_str().unwrap()]);
    assert_eq!(published["description"], edited["description"]);
    assert_eq!(call(&["show", STARTER]), published);
    assert_eq!(call(&["show", STARTER, "--revision", "2"]), original);
    stop_activity_server(server);

    let mut startup = published;
    startup["revision"] = json!(90);
    fs::write(&path, startup.to_string()).unwrap();
    let stderr = rejected_startup(&f, &f.db, Some(&path));
    assert!(
        stderr.contains("startup installation cannot edit an existing workflow"),
        "{stderr}"
    );

    Connection::open(&f.db)
        .unwrap()
        .execute(
            "UPDATE activity SET actor='external:tracer' WHERE kind='workflow_definition_published' AND actor='user'",
            [],
        )
        .unwrap();
    let bundle = f.root.path().join("corrupt-bundle");
    let backup = command()
        .args(["backup", "create"])
        .arg(&f.db)
        .arg(&bundle)
        .output()
        .unwrap();
    assert!(!backup.status.success());
    assert!(
        String::from_utf8_lossy(&backup.stderr)
            .contains("missing or inconsistent workflow activity provenance")
    );
    assert!(!bundle.exists());
}

#[test]
fn historical_workflow_ids_stay_owned_through_writes_and_restore() {
    let f = Fixture::new();
    let (server, url) = activation::installed(&f);
    install_routing_policy(&url, ROUTING);
    let set_default = |workflow: &str, base: u32| {
        http()
            .put(format!("{url}/v1/projects/default/default-workflow"))
            .bearer_auth(USER)
            .json(&json!({"workflow_id": workflow, "base_revision": base}))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
    };
    set_default(IMPORTED, 1);
    let other_issue = activation::imported(&url, "unaffected");
    let original_route = observed(&url, &other_issue);
    let original = head(&url, STARTER);
    let transition = original["transitions"][0]["id"].as_str().unwrap();
    let mut removed = original.clone();
    removed["transitions"] = json!([]);
    let removed: Value = edit(&url, USER, &removed)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let other = head(&url, IMPORTED);
    let put_other_at = |url: &str, graph: &Value| {
        http()
            .put(format!("{url}/v1/workflows/{IMPORTED}"))
            .bearer_auth(USER)
            .json(graph)
            .send()
            .unwrap()
    };
    let mut reused = other.clone();
    reused["transitions"][0]["id"] = json!(transition);
    let rejected = put_other_at(&url, &reused);
    assert_eq!(rejected.status(), 422);
    assert!(
        rejected
            .text()
            .unwrap()
            .contains("transition ID belongs to another workflow")
    );
    assert_eq!(head(&url, STARTER), removed);
    assert_eq!(head(&url, IMPORTED), other);
    assert_eq!(observed(&url, &other_issue), original_route);
    assert_eq!(
        read(&url, STARTER, Some(2), USER).json::<Value>().unwrap(),
        original
    );

    // Leave revision 13 historical too, with a separate current edge to keep
    // both heads valid even after the historical collision is injected.
    let mut revised_other = other.clone();
    revised_other["transitions"][0]["id"] = json!(Uuid::new_v4());
    let revised_other: Value = put_other_at(&url, &revised_other)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    set_default(STARTER, 2);
    set_default(IMPORTED, 3);
    let revised_route = observed(&url, &other_issue);
    stop_activity_server(server);

    let mut imported_again = original.clone();
    imported_again["id"] = json!(Uuid::new_v4());
    imported_again["revision"] = json!(101);
    imported_again["name"] = json!("Separate workflow");
    let initial = Uuid::new_v4();
    let terminal = Uuid::new_v4();
    imported_again["initial_state_id"] = json!(initial);
    imported_again["states"][0]["id"] = json!(initial);
    imported_again["states"][1]["id"] = json!(terminal);
    imported_again["transitions"][0]["source_state_id"] = json!(initial);
    imported_again["transitions"][0]["destination_state_id"] = json!(terminal);
    let path = f.root.path().join("reuse.json");
    fs::write(&path, imported_again.to_string()).unwrap();
    let stderr = rejected_startup(&f, &f.db, Some(&path));
    assert!(
        stderr.contains("transition ID belongs to another workflow"),
        "{stderr}"
    );
    // The editor still disallows state removal. Seed a valid isolated state
    // in the archived Starter revision only to exercise historical ownership.
    let retired_state = Uuid::new_v4().to_string();
    assert_eq!(
        Connection::open(&f.db)
            .unwrap()
            .execute(
                "INSERT INTO workflow_states VALUES (2, ?, 'active', 'Historical state', 2)",
                [&retired_state],
            )
            .unwrap(),
        1
    );
    let retired =
        json!({"id":retired_state,"name":"Historical state","category":"active","position":2});
    imported_again["transitions"] = json!([]);
    imported_again["states"]
        .as_array_mut()
        .unwrap()
        .push(retired.clone());
    fs::write(&path, imported_again.to_string()).unwrap();
    let stderr = rejected_startup(&f, &f.db, Some(&path));
    assert!(
        stderr.contains("state ID belongs to another workflow"),
        "{stderr}"
    );

    let (server, url) = f.server("");
    let mut reuse_state = revised_other.clone();
    reuse_state["states"]
        .as_array_mut()
        .unwrap()
        .push(retired.clone());
    let rejected = put_other_at(&url, &reuse_state);
    assert_eq!(rejected.status(), 422);
    assert_eq!(
        rejected.text().unwrap(),
        "state ID belongs to another workflow"
    );
    assert_eq!(head(&url, STARTER), removed);
    assert_eq!(head(&url, IMPORTED), revised_other);
    assert_eq!(observed(&url, &other_issue), revised_route);
    let mut historical = original.clone();
    historical["states"].as_array_mut().unwrap().push(retired);
    assert_eq!(
        read(&url, STARTER, Some(2), USER).json::<Value>().unwrap(),
        historical
    );
    stop_activity_server(server);

    let db = Connection::open(&f.db).unwrap();
    let stores: (u32, u32, u32) = db
        .query_row(
            "SELECT (SELECT count(*) FROM workflow_heads),
         (SELECT count(*) FROM workflow_definitions),
         (SELECT count(*) FROM activity WHERE kind='workflow_definition_published')",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(stores, (2, 4, 4));
    let default_revisions = db
        .prepare(
            "SELECT definition_revision FROM activity
         WHERE kind='project_default_workflow_changed' ORDER BY sequence",
        )
        .unwrap()
        .query_map([], |row| row.get::<_, u32>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        default_revisions,
        [13, removed["revision"].as_u64().unwrap() as u32, 14]
    );
    drop(db);

    let source = fs::read(&f.db).unwrap();
    let bundle = f.root.path().join("bundle");
    let restored = f.root.path().join("restored");
    let backup = |operation, paths: &[&Path]| {
        command()
            .args(["backup", operation])
            .args(paths)
            .output()
            .unwrap()
    };
    for (op, paths) in [
        ("create", vec![f.db.as_path(), &bundle]),
        ("verify", vec![bundle.as_path()]),
        ("restore", vec![bundle.as_path(), &restored]),
    ] {
        let result = backup(op, &paths);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    let held = Connection::open(restored.join("shunt.sqlite")).unwrap();
    assert!(
        held.query_row(
            "SELECT restore_id IS NOT NULL FROM restore_control",
            [],
            |r| r.get::<_, bool>(0)
        )
        .unwrap()
    );
    assert_eq!(
        held.query_row("SELECT id FROM workflow_edges WHERE revision=2", [], |r| {
            r.get::<_, String>(0)
        })
        .unwrap(),
        transition
    );
    drop(held);

    let image = bundle.join("shunt.sqlite");
    let original_image = fs::read(&image).unwrap();
    let manifest = bundle.join("manifest.json");
    let mut metadata: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    let rejected = f.root.path().join("rejected-restore");
    let mut assert_rejected = |expected: &str| {
        let bytes = fs::read(&image).unwrap();
        metadata["bytes"] = json!(bytes.len());
        metadata["sha256"] = json!(hex::encode(ring::digest::digest(
            &ring::digest::SHA256,
            &bytes
        )));
        let manifest_bytes = serde_json::to_vec(&metadata).unwrap();
        fs::write(&manifest, &manifest_bytes).unwrap();
        for (op, paths) in [
            ("verify", vec![bundle.as_path()]),
            ("restore", vec![bundle.as_path(), &rejected]),
        ] {
            let result = backup(op, &paths);
            assert!(!result.status.success());
            let stderr = String::from_utf8_lossy(&result.stderr);
            assert!(stderr.contains(expected), "{stderr}");
        }
        assert!(!rejected.exists());
        assert_eq!(fs::read(&image).unwrap(), bytes);
        assert_eq!(fs::read(&manifest).unwrap(), manifest_bytes);
        assert_eq!(fs::read(&f.db).unwrap(), source);
    };
    for (sql, parameter, expected) in [
        (
            "UPDATE workflow_edges SET id=? WHERE revision=13 AND action='activate'",
            Some(transition),
            "transition ID belongs to another workflow",
        ),
        (
            "INSERT INTO workflow_states VALUES (13, ?, 'active', 'Historical state', 99)",
            Some(retired_state.as_str()),
            "state ID belongs to another workflow",
        ),
        (
            "UPDATE workflow_states SET kind='backlog' WHERE revision=2 AND id=?",
            Some(WorkflowStateId::DONE.as_str()),
            "state ID must retain its historical category",
        ),
        (
            "DELETE FROM activity WHERE kind='workflow_definition_published' AND definition_revision=14",
            None,
            "inconsistent workflow publication history",
        ),
        (
            "DELETE FROM activity WHERE kind='workflow_definition_published' AND definition_revision=13",
            None,
            "inconsistent workflow publication history",
        ),
        (
            "UPDATE workflow_heads SET revision=13 WHERE revision=14",
            None,
            "inconsistent workflow publication history",
        ),
        (
            "DELETE FROM activity WHERE kind='project_created'",
            None,
            "inconsistent project default workflow history",
        ),
        (
            "UPDATE activity SET sequence=0 WHERE kind='project_created'",
            None,
            "project default workflow event does not match the historical head",
        ),
        (
            "UPDATE activity SET definition_revision=14 WHERE project_default_workflow_revision=2",
            None,
            "project default workflow event does not match the historical head",
        ),
        (
            "UPDATE activity SET definition_revision=13 WHERE project_default_workflow_revision=4",
            None,
            "project default workflow event does not match the historical head",
        ),
    ] {
        fs::write(&image, &original_image).unwrap();
        let db = Connection::open(&image).unwrap();
        if sql.starts_with("UPDATE workflow_edges SET id") {
            // Move actor allowlist rows with their edge so this fixture
            // still tests the conflicting historical ID, not an orphan.
            db.pragma_update(None, "foreign_keys", false).unwrap();
            db.execute(
                 "UPDATE workflow_edge_external_actors SET edge_id=?1 WHERE revision=13
                   AND edge_id=(SELECT id FROM workflow_edges WHERE revision=13 AND action='activate')",
                 [parameter.unwrap()],
            ).unwrap();
        }
        assert_eq!(
            db.execute(sql, rusqlite::params_from_iter(parameter))
                .unwrap(),
            1
        );
        drop(db);
        assert_rejected(expected);
    }

    fs::write(&image, &original_image).unwrap();
    {
        // Simulate a database written without SQLite enforcing foreign keys.
        let db = Connection::open(&image).unwrap();
        db.pragma_update(None, "foreign_keys", false).unwrap();
        assert_eq!(
            db.execute(
                "INSERT INTO workflow_states VALUES (15, ?, 'active', 'Orphan state', 0)",
                [Uuid::new_v4().to_string()],
            )
            .unwrap(),
            1
        );
    }
    assert_rejected("unresolved database references");
    let stderr = rejected_startup(&f, &image, None);
    assert!(
        stderr.contains("workflow state revision has no definition"),
        "{stderr}"
    );
}

#[test]
fn owner_retires_unused_definition_and_reads_it_under_held_restore() {
    let mut fixture = Fixture::new();
    let (server, url) = fixture.server("");
    let id = Uuid::new_v4();
    let state = Uuid::new_v4();
    let definition = json!({
        "id":id,"revision":0,"name":"Retire this workflow","initial_state_id":state,
        "states":[{"id":state,"name":"Work","position":0,"category":"active"}],"transitions":[]
    });
    let create = |url: &str| -> Value {
        quarantine::post(&format!("{url}/v1/workflows"), USER, definition.clone())
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    let published = create(&url);
    let revision = published["revision"].as_u64().unwrap() as u32;
    let retire = |key, base_revision| {
        http()
            .delete(format!("{url}/v1/workflows/{id}"))
            .bearer_auth(key)
            .query(&[("base_revision", base_revision)])
            .send()
            .unwrap()
    };
    assert_eq!(retire(RUNNER, revision).status(), 403);
    assert_eq!(retire(USER, revision + 1).status(), 409);

    quarantine::post(
        &format!("{url}/v1/projects"),
        USER,
        json!({"id":"ops","name":"Operations","workflow_id":id,"workflow_revision":revision}),
    )
    .error_for_status()
    .unwrap();
    let retirement_cli = |key: &str| {
        command()
            .env("SHUNT_API_KEY", key)
            .env("SHUNT_SERVER", &url)
            .args([
                "workflow",
                "definition",
                "retire",
                &id.to_string(),
                "--base-revision",
                &revision.to_string(),
            ])
            .output()
            .unwrap()
    };
    let denied = retirement_cli(RUNNER);
    assert!(!denied.status.success() && denied.stdout.is_empty());
    let stderr = String::from_utf8(denied.stderr).unwrap();
    assert!(stderr.contains("HTTP 403") && !stderr.contains("referenced by"));
    let refused = retirement_cli(USER);
    assert!(!refused.status.success() && refused.stdout.is_empty());
    let stderr = String::from_utf8(refused.stderr).unwrap();
    assert!(
        stderr.contains("HTTP 409") && stderr.contains("referenced by project default ops"),
        "{stderr}"
    );
    assert_eq!(head(&url, &id.to_string()), published);
    http()
        .put(format!("{url}/v1/projects/ops/default-workflow"))
        .bearer_auth(USER)
        .json(&json!({"base_revision":1,"workflow_id":STARTER}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    let result = retirement_cli(USER);
    assert!(result.status.success(), "{result:?}");
    let check_history = |url: &str| {
        assert_eq!(read(url, &id.to_string(), None, USER).status(), 404);
        let recorded: Value = read(url, &id.to_string(), Some(revision), USER)
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(recorded, published);
        assert_eq!(create(url), published);
    };
    check_history(&url);

    let restored = restore::restore_copy(&fixture, server);
    fixture.db = restored.join("shunt.sqlite");
    let (_server, url) = fixture.server("");
    check_history(&url);
}

#[test]
fn owner_creates_shared_workflow_and_replays_original_after_edit_and_restore() {
    let mut f = Fixture::new();
    let (server, url) = f.server("");
    let old_issue = blockers::new_issue(&url, "keep the starter state");
    let old_before = cli(&url, &["show", &old_issue]);
    let id = Uuid::new_v4().to_string();
    let initial = Uuid::new_v4().to_string();
    let backlog = Uuid::new_v4().to_string();
    let definition = json!({
        "id":id, "name":"Live workflow", "initial_state_id":initial,
        "states":[
            {"id":initial,"name":"Build","category":"active","position":0},
            {"id":backlog,"name":"Intake","category":"backlog","position":1}
        ],
        "transitions":[]
    });
    let post = |url: &str, key: &str, input: &Value| {
        http()
            .post(format!("{url}/v1/workflows"))
            .bearer_auth(key)
            .json(input)
            .send()
            .unwrap()
    };
    for key in [RUNNER, EXTERNAL] {
        assert_eq!(post(&url, key, &definition).status(), 403);
    }
    let mut invalid = definition.clone();
    invalid["initial_state_id"] = json!(Uuid::new_v4());
    assert_eq!(post(&url, USER, &invalid).status(), 422);
    let oversized = " ".repeat(shunt::workflow_graph::MAX_WORKFLOW_EDIT_BYTES + 1);
    assert_eq!(
        http()
            .post(format!("{url}/v1/workflows"))
            .bearer_auth(USER)
            .body(oversized)
            .send()
            .unwrap()
            .status(),
        413
    );
    assert_eq!(read(&url, &id, None, USER).status(), 404);

    let file = f.root.path().join("live-workflow.json");
    fs::write(&file, serde_json::to_vec_pretty(&definition).unwrap()).unwrap();
    let create = || {
        let output = command()
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", &url)
            .args(["workflow", "definition", "create"])
            .arg(&file)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    // Two equivalent requests racing for the same ID get one durable definition.
    let (created, concurrent) = thread::scope(|scope| {
        let first = scope.spawn(create);
        let second = post(&url, USER, &definition)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap();
        (first.join().unwrap(), second)
    });
    assert_eq!(created, concurrent);
    assert_eq!(created, head(&url, &id));
    let revision = created["revision"].as_u64().unwrap() as u32;
    assert_eq!(revision, 3);

    let mut name_conflict = definition.clone();
    name_conflict["id"] = json!(Uuid::new_v4());
    name_conflict["states"] =
        json!([{"id": Uuid::new_v4(),"name":"Ready","category":"active","position":0}]);
    name_conflict["initial_state_id"] = name_conflict["states"][0]["id"].clone();
    assert_eq!(post(&url, USER, &name_conflict).status(), 422);

    let default = || {
        http()
            .get(format!("{url}/v1/projects/default/pickup"))
            .bearer_auth(USER)
            .send()
            .unwrap()
            .json::<Value>()
            .unwrap()
    };
    assert_eq!(default()["default_workflow_id"], STARTER);
    http()
        .put(format!("{url}/v1/projects/default/default-workflow"))
        .bearer_auth(USER)
        .json(&json!({"workflow_id":id,"base_revision":1}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    let new_issue = blockers::new_issue(&url, "use the live default");
    let new_view = cli(&url, &["show", &new_issue]);
    assert_eq!(new_view["workflow_state"], initial);
    assert_eq!(new_view["workflow_revision"], revision);
    assert_eq!(cli(&url, &["show", &old_issue]), old_before);

    let mut edited = created.clone();
    edited["description"] = json!("A later edit");
    let current: Value = http()
        .put(format!("{url}/v1/workflows/{id}"))
        .bearer_auth(USER)
        .json(&edited)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let mut reordered = definition.clone();
    reordered["states"].as_array_mut().unwrap().reverse();
    let check_replay = |url: &str| {
        assert_eq!(
            post(url, USER, &reordered)
                .error_for_status()
                .unwrap()
                .json::<Value>()
                .unwrap(),
            created
        );
        let mut changed = definition.clone();
        changed["description"] = json!("A conflicting create");
        assert_eq!(post(url, USER, &changed).status(), 409);
        assert_eq!(head(url, &id), current);
    };
    check_replay(&url);
    stop_activity_server(server);
    let (server, url) = f.server("");
    check_replay(&url);

    let original = f.db.clone();
    f.db = restore::restore_copy(&f, server).join("shunt.sqlite");
    let (server, url) = f.server("");
    check_replay(&url);
    let mut fresh = name_conflict;
    fresh["name"] = json!("Valid workflow while held");
    assert_eq!(post(&url, USER, &fresh).status(), 409);
    stop_activity_server(server);
    let published = |db: &Path| {
        Connection::open(db)
            .unwrap()
            .query_row(
                "SELECT count(*) FROM activity WHERE kind='workflow_definition_published'
              AND definition_revision=? AND actor='user'",
                [revision],
                |row| row.get::<_, u32>(0),
            )
            .unwrap()
    };
    assert_eq!(published(&original), 1);
    assert_eq!(published(&f.db), 1);

    let bundle = f.root.path().join("bundle");
    let image = bundle.join("shunt.sqlite");
    assert_eq!(
        Connection::open(&image).unwrap().execute(
            "DELETE FROM activity WHERE kind='workflow_definition_published' AND definition_revision=?",
            [revision],
        ).unwrap(),
        1
    );
    let bytes = fs::read(&image).unwrap();
    let manifest = bundle.join("manifest.json");
    let mut metadata: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    metadata["bytes"] = json!(bytes.len());
    metadata["sha256"] = json!(hex::encode(ring::digest::digest(
        &ring::digest::SHA256,
        &bytes
    )));
    let manifest_bytes = serde_json::to_vec(&metadata).unwrap();
    fs::write(&manifest, &manifest_bytes).unwrap();
    let rejected = f.root.path().join("rejected-create-restore");
    for (action, paths) in [
        ("verify", vec![&bundle]),
        ("restore", vec![&bundle, &rejected]),
    ] {
        let result = command()
            .args(["backup", action])
            .args(paths)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(
            !result.status.success()
                && stderr.contains("inconsistent workflow publication history"),
            "{stderr}"
        );
    }
    assert!(!rejected.exists());
    assert_eq!(fs::read(&image).unwrap(), bytes);
    assert_eq!(fs::read(&manifest).unwrap(), manifest_bytes);
    assert_eq!(published(&original), 1);
}

#[test]
fn near_limit_workflow_round_trips_cli_and_api() {
    use shunt::workflow_graph::{MAX_DEFINITION_BYTES, MAX_WORKFLOW_EDIT_BYTES};
    let f = Fixture::new();
    let id = Uuid::from_u128(900).simple().to_string();
    let state_id = |position| Uuid::from_u128(1000 + position).simple().to_string();
    let states: Vec<_> = (0..64u128)
        .map(|i| {
            json!({
                "id":state_id(i),"name":format!("State {i}"),"position":i as u32,"category":"active"
            })
        })
        .collect();
    let transitions: Vec<_> = (0..245u128).map(|i| json!({
        "id":Uuid::from_u128(2000+i).simple().to_string(), "action":format!("action-{i:03}"),
        "source_state_id":state_id(i % 64), "destination_state_id":state_id((i + 1) % 64)
    })).collect();
    let mut graph = json!({
        "id":id,"name":"Workflow at the file limit","description":"","revision":9,"initial_state_id":state_id(0),
        "states":states,"transitions":transitions
    });
    graph["transitions"][0]["actors"] = json!([{"kind":"external","name":"tracer"}]);
    graph["transitions"][0]["requirements"] = json!([{"name":"proof","kind":"file"}]);
    let mut left = MAX_DEFINITION_BYTES - serde_json::to_vec(&graph).unwrap().len();
    for edge in graph["transitions"].as_array_mut().unwrap() {
        let action = edge["action"].as_str().unwrap();
        let padding = left.min(64 - action.len());
        edge["action"] = json!(format!("{action}{}", "x".repeat(padding)));
        left -= padding;
    }
    graph["description"] = json!("x".repeat(left));
    let path = f.root.path().join("large.json");
    let compact = serde_json::to_vec(&graph).unwrap();
    assert_eq!(compact.len(), MAX_DEFINITION_BYTES);
    fs::write(&path, compact).unwrap();
    let (_server, url) = f.server_with_workflow("", "127.0.0.1:0", Some(&path));
    let address_id = Uuid::from_u128(900).to_string();
    let call = |args: &[&str]| {
        let output = command()
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", &url)
            .args(["workflow", "definition"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };
    let original = call(&["show", &address_id]);
    assert!(original.len() > MAX_DEFINITION_BYTES);
    assert!(original.len() <= MAX_WORKFLOW_EDIT_BYTES);
    let old: Value = serde_json::from_slice(&original).unwrap();
    assert!(old["transitions"][1].get("requirements").is_none());
    assert_eq!(
        old["transitions"][0]["actors"],
        graph["transitions"][0]["actors"]
    );
    assert_eq!(
        old["transitions"][0]["requirements"],
        graph["transitions"][0]["requirements"]
    );
    let help = String::from_utf8(call(&["edit", "--help"])).unwrap();
    assert!(help.contains("JSON Input (FILE)"));
    assert!(help.contains("Unknown fields are rejected."));
    assert!(help.contains("JSON Output"));
    assert_eq!(help.matches("type WorkflowDefinition =").count(), 1);
    assert!(help.contains("revision: number"));
    assert!(help.contains("description?: string"));
    assert!(help.contains("requirements?: Array<ArtifactRequirement>"));
    let category = old["states"][0]["category"].to_string();
    assert!(help.lines().any(|line| line.contains(&category)));
    assert!(help.contains(r#""kind": "external", name: string"#));
    assert!(help.contains(r#"| "file" |"#));
    let serve = command().args(["serve", "--help"]).output().unwrap();
    assert!(serve.status.success(), "{serve:?}");
    let serve = String::from_utf8(serve.stdout).unwrap();
    assert!(serve.contains("JSON Input (--workflow-definition)"));
    assert!(serve.contains("Unknown fields are rejected."));
    assert!(serve.contains("type WorkflowDefinition ="));
    assert!(!serve.contains("JSON Output"));
    let mut changed = old.clone();
    changed["name"] = json!("Workflow after owner edit");
    let pretty = serde_json::to_vec_pretty(&changed).unwrap();
    assert!(pretty.len() > MAX_WORKFLOW_EDIT_BYTES);
    fs::write(&path, pretty).unwrap();
    let saved = call(&["edit", &address_id, path.to_str().unwrap()]);
    assert_eq!(saved, call(&["show", &address_id]));
    let saved: Value = serde_json::from_slice(&saved).unwrap();
    assert_eq!(saved["revision"], 10);
    assert_eq!(saved["transitions"], old["transitions"]);
    assert_eq!(saved["states"], old["states"]);
    assert_eq!(call(&["show", &address_id, "--revision", "9"]), original);

    let endpoint = format!("{url}/v1/workflows/{address_id}");
    let mut body = read(&url, &address_id, None, USER)
        .bytes()
        .unwrap()
        .to_vec();
    let raw = |bytes: Vec<u8>| {
        http()
            .put(&endpoint)
            .bearer_auth(USER)
            .header("Content-Type", "application/json")
            .body(bytes)
            .send()
            .unwrap()
    };
    body.resize(MAX_WORKFLOW_EDIT_BYTES + 1, b' ');
    assert_eq!(raw(body).status(), 413);
    assert_eq!(head(&url, &address_id), saved);
    let fresh = raw(serde_json::to_vec(&saved).unwrap());
    assert_eq!(fresh.status(), 200);
    assert_eq!(fresh.json::<Value>().unwrap()["revision"], 11);
}

fn without_starter_done(mut graph: Value) -> Value {
    let done = WorkflowStateId::DONE.as_str();
    graph["states"]
        .as_array_mut()
        .unwrap()
        .retain(|state| state["id"] != done);
    graph["transitions"]
        .as_array_mut()
        .unwrap()
        .retain(|edge| edge["source_state_id"] != done && edge["destination_state_id"] != done);
    graph
}

#[test]
fn shared_workflow_deletion_follows_real_sibling_references_and_preserves_history() {
    let mut f = Fixture::new();
    let (server, url) = f.server("");
    let id = Uuid::new_v4().to_string();
    let initial = Uuid::new_v4().to_string();
    let removable = Uuid::new_v4().to_string();
    let original: Value = quarantine::post(
        &format!("{url}/v1/workflows"),
        USER,
        json!({
            "id":id,"name":"Shared workflow retirement","initial_state_id":initial,
            "states":[
                {"id":initial,"name":"Start","position":0,"category":"active"},
                {"id":removable,"name":"Temporarily used","position":1,"category":"active"},
            ],
            "transitions":[]
        }),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    select_fixture_workflow(&url, "default", &id);
    quarantine::post(
        &format!("{url}/v1/projects"),
        USER,
        json!({"id":"ops","name":"Operations","workflow_id":id,"workflow_revision":original["revision"]}),
    )
    .error_for_status()
    .unwrap();

    let sibling = issue_cli(
        &url,
        Some("ops"),
        &["create", "--title", "Real sibling issue"],
    );
    let issue = sibling["issue_id"].as_str().unwrap();
    let move_issue = |state: &str, workflow: Option<&str>| {
        let before = cli(&url, &["show", "ops/1"]);
        let mut command = command();
        command
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", &url)
            .args([
                "issue",
                "move",
                "ops/1",
                "--state",
                state,
                "--base-version",
                &before["version"].to_string(),
            ]);
        if let Some(workflow) = workflow {
            command.args(["--workflow-id", workflow]);
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let after = cli(&url, &["show", "ops/1"]);
        assert_eq!(after["issue_id"], issue);
        assert_eq!(after["workflow_state"], state);
        assert_ne!(after["state_entry_version"], before["state_entry_version"]);
        after
    };
    let occupied = move_issue(&removable, None);
    let mut reduced = original.clone();
    reduced["states"]
        .as_array_mut()
        .unwrap()
        .retain(|state| state["id"] != removable);
    let refused = edit_for(&url, &id, USER, &reduced);
    assert_eq!(refused.status(), 409);
    assert_eq!(
        refused.text().unwrap(),
        format!("cannot remove state {removable}: referenced by issue {issue}")
    );
    assert_eq!(head(&url, &id), original);
    assert_eq!(cli(&url, &["show", "ops/1"]), occupied);

    let definition_cli = |url: &str, args: &[&str]| {
        command()
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", url)
            .args(["workflow", "definition"])
            .args(args)
            .output()
            .unwrap()
    };
    let retire = |graph: &Value| {
        definition_cli(
            &url,
            &[
                "retire",
                &id,
                "--base-revision",
                &graph["revision"].to_string(),
            ],
        )
    };
    let refuse_retirement = |graph: &Value, reference: &str| {
        let denied = retire(graph);
        assert!(!denied.status.success() && denied.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&denied.stderr);
        assert!(
            stderr.contains("HTTP 409") && stderr.contains(reference),
            "{stderr}"
        );
        assert_eq!(head(&url, &id), *graph);
    };

    select_fixture_workflow(&url, "default", STARTER);
    refuse_retirement(&original, "referenced by project default ops");
    select_fixture_workflow(&url, "ops", STARTER);
    refuse_retirement(&original, &format!("referenced by issue {issue}"));

    move_issue(&initial, None);
    let edited: Value = edit_for(&url, &id, USER, &reduced)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(head(&url, &id), edited);
    assert_eq!(edited["states"], reduced["states"]);
    assert_ne!(edited["revision"], original["revision"]);
    // Removing the state does not remove the issue's reference to the definition.
    refuse_retirement(&edited, &format!("referenced by issue {issue}"));
    let target = WorkflowStateId::IMPLEMENT.as_str();
    let moved = move_issue(target, Some(STARTER));
    let retired = retire(&edited);
    assert!(retired.status.success(), "{retired:?}");

    let check_history = |url: &str| {
        assert_eq!(read(url, &id, None, USER).status(), 404);
        for graph in [&original, &edited] {
            let history = definition_cli(
                url,
                &["show", &id, "--revision", &graph["revision"].to_string()],
            );
            assert!(history.status.success(), "{history:?}");
            assert_eq!(
                serde_json::from_slice::<Value>(&history.stdout).unwrap(),
                *graph
            );
        }
        let current = cli(url, &["show", "ops/1"]);
        assert_eq!(current["issue_id"], issue);
        assert_eq!(current["workflow_state"], target);
        assert_eq!(current["state_entry_version"], moved["state_entry_version"]);
    };
    check_history(&url);

    f.db = restore::restore_copy(&f, server).join("shunt.sqlite");
    let (_server, url) = f.server("");
    let held: Value = http()
        .get(format!("{url}/v1/restore"))
        .bearer_auth(USER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert!(held["restore_id"].is_string());
    check_history(&url);
}

#[test]
fn state_removal_keeps_rejected_proposal_and_context_history_through_held_restore() {
    let mut f = Fixture::new();
    let (server, url) = f.server("");
    let target = Uuid::new_v4().to_string();
    let mut graph = head(&url, STARTER);
    graph["states"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":target,"name":"Removable work","category":"active","position":2}));
    let original: Value = edit(&url, USER, &graph)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    allow_fixed_pair(&url, "default", &target);
    let sibling: Value = quarantine::post(
        &format!("{url}/v1/projects"),
        USER,
        json!({"id":"ops","name":"Ops","workflow_id":STARTER,
            "workflow_revision":original["revision"]}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    assert_eq!(sibling["id"], "ops");
    allow_fixed_pair(&url, "ops", &target);
    declarations::install_agent_policy(&url);
    let parent = blockers::new_default_issue(&url, "Parent");
    let agent = blockers::Agent::start(&url);
    agent.claim(&url, &parent);
    let issue: Value = quarantine::post(
        &quarantine::proposal_path(&url, agent.id()),
        agent.key(),
        json!({"execution_id":agent.execution,"request_id":Uuid::new_v4(),
            "title":"Pending issue"}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    let issue = issue["issue_id"].as_str().unwrap();
    let pending = cli(&url, &["show", issue]);
    assert!(pending["workflow_state"].is_null());
    let mut removal = original.clone();
    removal["states"]
        .as_array_mut()
        .unwrap()
        .retain(|state| state["id"] != target);
    let refused = |kind: &str, reference: &str| {
        let response = edit(&url, USER, &removal);
        assert_eq!(response.status(), 409);
        assert_eq!(
            response.text().unwrap(),
            format!("cannot remove state {target}: referenced by {kind} {reference}")
        );
        assert_eq!(head(&url, STARTER), original);
    };
    assert_eq!(cli(&url, &["show", issue]), pending);
    quarantine::post(
        &format!("{url}/v1/issues/{issue}/review"),
        USER,
        json!({"base_version":pending["version"],"decision":"reject"}),
    )
    .error_for_status()
    .unwrap();

    let item = Uuid::new_v4().to_string();
    let context = format!("{url}/v1/projects/default/context/items/{item}");
    http()
        .put(&context)
        .bearer_auth(USER)
        .json(&json!({"base_revision":0,"item":{
            "scope":{"scope":"global_state","state_id":target},"position":0,"name":"Fixture prompt",
            "payload":{"kind":"prompt","body":"Archived context"}
        }}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    refused("context item", &item);
    http()
        .delete(&context)
        .bearer_auth(USER)
        .query(&[("base_revision", 1)])
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();

    let move_parent = |state: &str| {
        let observed = cli(&url, &["show", &parent]);
        quarantine::post(
            &format!("{url}/v1/issues/{parent}/move"),
            USER,
            json!({
                "state":state, "base_version":observed["version"]
            }),
        )
        .error_for_status()
        .unwrap();
    };
    move_parent(&target);
    agent.finish(&url, 0);
    agent.stop(&url);
    drop(agent);

    let agent = blockers::Agent::start(&url);
    assert_eq!(agent.history(&url)["state"], target);
    move_parent(WorkflowStateId::IMPLEMENT.as_str());
    refused("unsettled run", agent.id());
    agent.finish(&url, 0);
    let settled = agent.history(&url);
    assert_eq!(settled["stop_pending"], true);
    let execution = agent.execution.to_string();
    let run = agent.id().to_owned();
    drop(agent);

    let setting_path =
        |project: &str| format!("/v1/projects/{project}/states/{target}/agent-pairs");
    let clear_pairs = |project: &str| {
        let cleared: Value = http()
            .put(format!("{url}{}", setting_path(project)))
            .bearer_auth(USER)
            .json(&json!({"base_revision":1,"pairs":[]}))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(cleared, json!({"revision":2,"pairs":[]}));
    };
    clear_pairs("default");
    refused("agent pairs for project", "ops");
    clear_pairs("ops");

    let declaration = |sequence: u64, scopes: Value| {
        let mut declaration =
            declarations::declaration(sequence, "local", &[("local-command", "fixed")]);
        declaration["enabled_agents"] = scopes;
        declaration
    };
    let target_scope = json!([{"project_id":"default","workflow":STARTER,"state":target}]);
    let stream =
        declarations::connect_work(&url, RUNNER, &declaration(1, target_scope.clone()), WAIT);
    assert_eq!(stream.status(), 200);
    let generation = declarations::generation(&stream);
    refused("runner declaration for project", "default");
    assert_eq!(
        declarations::replace(&url, RUNNER, generation, &declaration(2, json!([]))),
        204
    );
    let current: Value = edit(&url, USER, &removal)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(current["states"], removal["states"]);
    assert_eq!(current["transitions"], removal["transitions"]);
    assert_ne!(current["revision"], original["revision"]);
    assert_eq!(declarations::agent_history(&url, &run), settled);
    let rejected = cli(&url, &["show", issue]);
    assert_eq!(rejected["proposal"]["decision"], "rejected");
    drop(stream);

    let restored = restore::restore_copy(&f, server);
    f.db = restored.join("shunt.sqlite");
    {
        let db =
            Connection::open_with_flags(&f.db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        for project in ["default", "ops"] {
            let cleared: (i64, String) = db.query_row(
                "SELECT revision,pairs FROM project_state_agent_settings WHERE project_id=? AND state_id=?",
                [project, &target],
                |row| Ok((row.get(0)?,row.get(1)?)),
            ).unwrap();
            assert_eq!(cleared, (2, "[]".to_owned()));
        }
    }
    let (_server, url) = f.server("");
    for project in ["default", "ops"] {
        assert_eq!(
            http()
                .get(format!("{url}{}", setting_path(project)))
                .bearer_auth(USER)
                .send()
                .unwrap()
                .status(),
            404
        );
    }
    assert_eq!(head(&url, STARTER), current);
    assert_eq!(
        read(
            &url,
            STARTER,
            Some(original["revision"].as_u64().unwrap() as u32),
            USER
        )
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .unwrap(),
        original
    );
    assert_eq!(cli(&url, &["show", issue]), rejected);
    assert_eq!(declarations::agent_history(&url, &run), settled);
    let context_history: Value = http()
        .get(format!("{url}/v1/context/items/{item}"))
        .bearer_auth(USER)
        .query(&[("revision", 1)])
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(context_history["payload"]["body"], "Archived context");
    let held = edit(&url, USER, &current);
    assert_eq!(held.status(), 409);
    assert_eq!(held.text().unwrap(), "dispatch held after restore");

    quarantine::stop(&url, &run, &execution);
    let manifest: Value =
        serde_json::from_slice(&fs::read(restored.join("restore-manifest.json")).unwrap()).unwrap();
    quarantine::post(
        &format!("{url}/v1/restore"),
        USER,
        json!({
            "restore_id":manifest["restore"]["restore_id"], "original_fenced":true
        }),
    )
    .error_for_status()
    .unwrap();

    let stream = declarations::connect_work(
        &url,
        RUNNER,
        &declaration(1, target_scope),
        Duration::from_millis(500),
    );
    assert_eq!(stream.status(), 200);
    let offered = json!({
        "generation":declarations::generation(&stream),
        "project_id":"default","workflow":STARTER,"state":target
    });
    let denied = declarations::register(&url, Uuid::new_v4(), &offered);
    assert_eq!(denied.status(), 409);
    assert_eq!(
        denied.text().unwrap(),
        "agent requires an active workflow state"
    );
    blockers::assert_no_offer(BufReader::new(stream));

    let agent = blockers::Agent::start(&url);
    agent.claim(&url, &parent);
    let denied = quarantine::post(
        &quarantine::proposal_path(&url, agent.id()),
        agent.key(),
        json!({"execution_id":agent.execution,"request_id":Uuid::new_v4(),
            "title":"Removed destination","requested_state":target}),
    );
    assert_eq!(denied.status(), 422);
    let denied = http()
        .put(format!(
            "{url}/v1/projects/default/context/items/{}",
            Uuid::new_v4()
        ))
        .bearer_auth(USER)
        .json(&json!({"base_revision":0,"item":{
            "scope":{"scope":"global_state","state_id":target},"position":0,"name":"Fixture prompt",
            "payload":{"kind":"prompt","body":"Stale state"}
        }}))
        .send()
        .unwrap();
    assert_eq!(denied.status(), 422);
    assert_eq!(denied.text().unwrap(), "unknown current workflow state");
    let denied = quarantine::post(
        &format!("{url}/v1/projects/default/states/{target}/journal"),
        USER,
        json!({"request_id":Uuid::new_v4(),"entry":"Stale state"}),
    );
    assert_eq!(denied.status(), 422);
    assert_eq!(denied.text().unwrap(), "unknown current workflow state");

    let bundle = f.root.path().join("bundle");
    let image = bundle.join("shunt.sqlite");
    let original_image = fs::read(&image).unwrap();
    let manifest = bundle.join("manifest.json");
    let mut metadata: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    let mut rejected_bundle = |case: &str, missing: &str| {
        let bytes = fs::read(&image).unwrap();
        metadata["bytes"] = json!(bytes.len());
        metadata["sha256"] = json!(hex::encode(ring::digest::digest(
            &ring::digest::SHA256,
            &bytes
        )));
        fs::write(&manifest, serde_json::to_vec(&metadata).unwrap()).unwrap();
        let rejected_restore = f.root.path().join(case);
        for (action, paths) in [
            ("verify", vec![&bundle]),
            ("restore", vec![&bundle, &rejected_restore]),
        ] {
            let output = command()
                .args(["backup", action])
                .args(paths)
                .output()
                .unwrap();
            assert!(!output.status.success());
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains(missing), "{stderr}");
        }
        assert!(!rejected_restore.exists());
        assert!(rejected_startup(&f, &image, None).contains(missing));
    };

    // Removing the tombstone makes the old context revision a live head.
    {
        let db = Connection::open(&image).unwrap();
        let sequence: i64 = db.query_row(
            "DELETE FROM context_item_versions WHERE item_id=? AND revision=2 AND payload IS NULL
             RETURNING activity_sequence", [&item], |row| row.get(0)
        ).unwrap();
        db.execute("DELETE FROM activity WHERE sequence=?", [sequence])
            .unwrap();
    }
    rejected_bundle(
        "rejected-live-context",
        &format!("missing current workflow state for context item {item}"),
    );

    // Restore the original image, then make only the sibling setting nonempty.
    fs::write(&image, original_image).unwrap();
    {
        let db = Connection::open(&image).unwrap();
        assert_eq!(db.execute(
            "UPDATE project_state_agent_settings SET pairs=? WHERE project_id='ops' AND state_id=?",
            rusqlite::params![json!([shunt::protocol::FIXED_CHOICE]).to_string(), target],
        ).unwrap(), 1);
    }
    rejected_bundle(
        "rejected-live-agent-pairs",
        "missing current workflow state for agent pairs for project ops",
    );
}

#[test]
fn readding_a_removed_state_keeps_its_historical_category() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let original = head(&url, STARTER);
    let removed: Value = edit(&url, USER, &without_starter_done(original.clone()))
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let mut readded = original.clone();
    readded["revision"] = removed["revision"].clone();
    let mut changed = readded.clone();
    let target = WorkflowStateId::DONE.as_str();
    let state = changed["states"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|state| state["id"] == target)
        .unwrap();
    state["category"] = json!("active");
    let refused = edit(&url, USER, &changed);
    assert_eq!(refused.status(), 422);
    assert_eq!(
        refused.text().unwrap(),
        "state ID must retain its historical category"
    );
    assert_eq!(head(&url, STARTER), removed);
    let current: Value = edit(&url, USER, &readded)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_ne!(current["revision"], removed["revision"]);
    assert_eq!(current["states"], original["states"]);
    assert_eq!(current["transitions"], original["transitions"]);
    assert_eq!(
        read(
            &url,
            STARTER,
            Some(shunt::workflow::WORKFLOW_REVISION),
            USER
        )
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .unwrap(),
        original
    );
}
