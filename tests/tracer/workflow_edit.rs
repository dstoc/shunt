use super::activity::{stop_activity_server, stream_as};
use super::deployment::{NamedInstance, success};
use super::integration_key::grant_actor_projects_with;
use super::integration_key::register_actor_with;
use super::transitions::Agent;
use super::*;
use reqwest::blocking::Response;

const STARTER: &str = "66978f1f-b3c7-4f83-8af8-a5a69c2b8b0d";
const IMPORTED: &str = "10000000-0000-4000-8000-000000000020";
const ROUTING: &str = r#"package shunt.routing
    destination := {"kind":"external_actor","actor":"tracer"} if input.issue.task in ["actor","unaffected"]
    destination := {"kind":"agent","pairs":[{"model":"local-command","effort":"fixed"}]} if not input.issue.task in ["actor","unaffected"]"#;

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

fn head_as(url: &str, id: &str, owner: &str) -> Value {
    read(url, id, None, owner)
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

fn observe_named(url: &str, key: &str, issue: &str) -> Value {
    let mut observation = Value::Null;
    wait_until(|| {
        let response = http()
            .get(format!(
                "{url}/v1/integration/projects/default/issues/{issue}/workflow"
            ))
            .bearer_auth(key)
            .send()
            .unwrap();
        if response.status() == 403 {
            return false;
        }
        observation = response.error_for_status().unwrap().json().unwrap();
        observation["route_decision"].is_string()
    });
    observation
}

#[test]
fn owner_edit_checks_head_and_invalidates_only_its_workflow() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let origin = &instance.origin;
    let owner = &instance.owner;
    let (_, integration) = register_actor_with(
        instance.instance_cli(),
        url,
        owner,
        "tracer",
        &root.path().join("integration.key"),
    );
    grant_actor_projects_with(url, owner, "tracer", &["default"]);
    register_fixture_runner_as(origin, owner, RUNNER).unwrap();
    instance.set_policy(1, ROUTING);
    let create = |task: &str| issue_id(&instance, task);
    let claimed = create("claimed");
    let candidate = create("candidate");
    let routed = create("actor");
    let other_before =
        instance.install_default_workflow(serde_json::from_str(activation::DEFINITION).unwrap());
    let unrelated = create("unaffected");
    select_fixture_workflow_as(url, owner, "default", STARTER);
    let unaffected_route = observe_named(url, &integration, &unrelated);
    let actor_before = observe_named(url, &integration, &routed);
    let (availability, assignment) = instance.launch_default_agent();
    let agent = Agent::registered(&assignment);
    agent.start(origin).error_for_status().unwrap();
    let queued = |issue: &str| {
        let mut candidate = None;
        wait_until(|| {
            let list: Vec<Value> = agent
                .queue(origin, &agent.key)
                .error_for_status()
                .unwrap()
                .json()
                .unwrap();
            candidate = list.into_iter().find(|row| row["issue"] == issue);
            candidate.is_some()
        });
        candidate.unwrap()
    };
    let live = agent.claim(origin, &queued(&claimed));
    let stale_candidate = queued(&candidate);
    let action = |base_version: &Value, revision: &Value| {
        quarantine::post(
            &format!("{origin}/v1/agents/{}/claims/{live}/action", agent.id),
            &agent.key,
            json!({"execution_id":agent.execution,"action":"complete",
                "body":{"base_version":base_version,"workflow_revision":revision}}),
        )
    };
    let claimed_before = instance.issue(&["show", &claimed]);
    let original = head_as(url, STARTER, owner);
    let mut publication = original.clone();
    publication["states"][0]["name"] = json!("Build");
    let mut competitor = publication.clone();
    competitor["states"][0]["name"] = json!("Implement change");
    let feed = format!("{url}/v1/issues/{unrelated}/activity?kind=workflow_definition_published");
    let initial_cursor = frame(&mut stream_as(&feed, &integration))["high_water"]
        .as_i64()
        .unwrap();

    for key in [RUNNER, integration.as_str(), agent.key.as_str()] {
        assert_eq!(read(url, STARTER, None, key).status(), 403);
        assert_eq!(edit(url, key, &publication).status(), 403);
    }
    for invalid in [
        ("initial_state_id", original["states"][1]["id"].clone()),
        ("id", json!(IMPORTED)),
    ] {
        let mut graph = publication.clone();
        graph[invalid.0] = invalid.1;
        assert_eq!(edit(url, owner, &graph).status(), 422);
    }
    let mut graph = publication.clone();
    graph["states"][0]["category"] = json!("backlog");
    assert_eq!(edit(url, owner, &graph).status(), 422);
    graph["states"] = json!([original["states"][0]]);
    assert_eq!(edit(url, owner, &graph).status(), 422);

    let barrier = std::sync::Barrier::new(2);
    let mut statuses = thread::scope(|scope| {
        // Both requests carry the original observation regardless of arrival order.
        let first = || {
            barrier.wait();
            edit(url, owner, &publication).status().as_u16()
        };
        let second = || {
            barrier.wait();
            edit(url, owner, &competitor).status().as_u16()
        };
        let first = scope.spawn(first);
        let second = scope.spawn(second);
        [first.join().unwrap(), second.join().unwrap()]
    });
    statuses.sort();
    assert_eq!(statuses, [200, 409]);
    let current = head_as(url, STARTER, owner);
    assert_ne!(current["revision"], original["revision"]);
    assert_eq!(current["initial_state_id"], original["initial_state_id"]);
    assert_eq!(head_as(url, IMPORTED, owner), other_before);
    assert_eq!(
        observe_named(url, &integration, &unrelated),
        unaffected_route
    );
    assert_eq!(
        action(&claimed_before["version"], &original["revision"]).status(),
        409
    );
    let actor_action = |observation: &Value, base: Value| {
        quarantine::post(
            &format!("{url}/v1/integration/projects/default/issues/{routed}/transition/complete"),
            &integration,
            json!({"base_version":base,"workflow_revision":observation["workflow_revision"]}),
        )
    };
    let actor_after = observe_named(url, &integration, &routed);
    let actor_base = actor_before["version"].clone();
    assert_eq!(
        actor_action(&actor_before, actor_base.clone()).status(),
        409
    );
    assert_eq!(queued(&candidate), stale_candidate);
    assert_ne!(agent.claim(origin, &stale_candidate), live);
    assert_ne!(
        actor_after["route_decision"],
        actor_before["route_decision"]
    );
    assert_eq!(actor_after["version"], actor_before["version"]);
    assert_eq!(actor_after["workflow_revision"], current["revision"]);
    assert_eq!(
        actor_action(
            &actor_after,
            json!(actor_after["version"].as_i64().unwrap() - 1)
        )
        .status(),
        409
    );

    let mut replay = stream_as(&format!("{feed}&after={initial_cursor}"), &integration);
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
    assert_eq!(actor_action(&actor_after, actor_base).status(), 200);
    drop(availability);
    stop_activity_server(server);
    let db = Connection::open(instance.database()).unwrap();
    let published: Vec<(String,u32)> = db.prepare(
        "SELECT actor,definition_revision FROM activity WHERE kind='workflow_definition_published' ORDER BY sequence",
    ).unwrap().query_map([], |row| Ok((row.get(0)?,row.get(1)?))).unwrap()
        .collect::<rusqlite::Result<_>>().unwrap();
    assert_eq!(
        published,
        [
            ("server".into(), 2),
            (
                "user".into(),
                other_before["revision"].as_u64().unwrap() as u32
            ),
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

    let (server, instance) = instance.reopen();
    let url = &instance.url;
    let owner = &instance.owner;
    assert_eq!(head_as(url, STARTER, owner), current);
    assert_eq!(
        read(url, STARTER, Some(2), owner).json::<Value>().unwrap(),
        original
    );
    assert_eq!(read(url, IMPORTED, Some(2), owner).status(), 404);
    stop_activity_server(server);

    let (_server, restored) = restore_workflow_fixture(&instance, root.path());
    let url = &restored.url;
    let owner = &restored.owner;
    assert_eq!(head_as(url, STARTER, owner), current);
    assert_eq!(
        read(url, STARTER, Some(2), owner).json::<Value>().unwrap(),
        original
    );
    let held = edit(url, owner, &current);
    assert_eq!(held.status(), 409);
    assert_eq!(held.text().unwrap(), "dispatch held after restore");
}

#[test]
fn publication_failure_rolls_back_the_head_and_route_before_cli_retry() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = &instance.owner;
    let (_, integration) = register_actor_with(
        instance.instance_cli(),
        url,
        owner,
        "tracer",
        &root.path().join("integration.key"),
    );
    grant_actor_projects_with(url, owner, "tracer", &["default"]);
    instance.set_policy(1, ROUTING);
    let issue = issue_id(&instance, "actor");
    let route = observe_named(url, &integration, &issue);
    let original = head_as(url, STARTER, owner);
    let mut edited = original.clone();
    edited["description"] = json!("A bounded description edit");
    stop_activity_server(server);
    Connection::open(instance.database())
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_definition_event BEFORE INSERT ON activity
         WHEN NEW.kind='workflow_definition_published' BEGIN SELECT RAISE(ABORT,'fixture'); END;",
        )
        .unwrap();
    let (server, instance) = instance.reopen();
    let url = &instance.url;
    let owner = &instance.owner;
    assert_eq!(edit(url, owner, &edited).status(), 500);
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
            .bearer_auth(owner)
            .json(&fresh)
            .send()
            .unwrap()
            .status(),
        500
    );
    assert_eq!(read(url, &id, None, owner).status(), 404);
    assert_eq!(head_as(url, STARTER, owner), original);
    assert_eq!(observe_named(url, &integration, &issue), route);
    stop_activity_server(server);
    let db = Connection::open(instance.database()).unwrap();
    let counts: (u32,u32) = db.query_row(
        "SELECT (SELECT count(*) FROM workflow_definitions),
                (SELECT count(*) FROM activity WHERE kind IN ('workflow_definition_published','route_exited'))",
        [], |r| Ok((r.get(0)?,r.get(1)?)),
    ).unwrap();
    assert_eq!(counts, (1, 1));
    db.execute_batch("DROP TRIGGER reject_definition_event")
        .unwrap();
    drop(db);
    let (server, instance) = instance.reopen();
    let call = |args: &[&str]| {
        let output = instance
            .instance_cli()
            .args(["workflow"])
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
    let path = root.path().join("edit.json");
    fs::write(&path, edited.to_string()).unwrap();
    let published = call(&["edit", STARTER, path.to_str().unwrap()]);
    assert_eq!(published["description"], edited["description"]);
    assert_eq!(call(&["show", STARTER]), published);
    assert_eq!(call(&["show", STARTER, "--revision", "2"]), original);
    stop_activity_server(server);

    let (server, instance) = instance.reopen();
    assert_eq!(head_as(&instance.url, STARTER, &instance.owner), published);
    stop_activity_server(server);

    Connection::open(instance.database())
        .unwrap()
        .execute(
            "UPDATE activity SET actor='external:tracer' WHERE kind='workflow_definition_published' AND actor='user'",
            [],
        )
        .unwrap();
    let bundle = root.path().join("corrupt-bundle");
    let backup = instance.backup(&bundle).output().unwrap();
    assert!(!backup.status.success());
    let stderr = String::from_utf8_lossy(&backup.stderr);
    assert!(
        stderr.contains("invalid integration instance configuration audit"),
        "{stderr}"
    );
    assert!(!bundle.exists());
}

#[test]
fn historical_workflow_ids_stay_owned_through_writes_and_restore() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = &instance.owner;
    let (_, integration) = register_actor_with(
        instance.instance_cli(),
        url,
        owner,
        "tracer",
        &root.path().join("integration.key"),
    );
    grant_actor_projects_with(url, owner, "tracer", &["default"]);
    instance.set_policy(1, ROUTING);
    let other =
        instance.install_default_workflow(serde_json::from_str(activation::DEFINITION).unwrap());
    let other_issue = issue_id(&instance, "unaffected");
    let original_route = observe_named(url, &integration, &other_issue);
    let original = head_as(url, STARTER, owner);
    let transition = original["transitions"][0]["id"].as_str().unwrap();
    let retired_state = Uuid::new_v4().to_string();
    let retired =
        json!({"id":retired_state,"name":"Historical state","category":"active","position":2});
    let mut extended = original.clone();
    extended["states"].as_array_mut().unwrap().push(retired);
    let extended: Value = edit(url, owner, &extended)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let mut removed = extended.clone();
    removed["states"]
        .as_array_mut()
        .unwrap()
        .retain(|row| row["id"] != retired_state);
    removed["transitions"] = json!([]);
    let removed: Value = edit(url, owner, &removed)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();

    let own_revision = |graph: &Value| graph["revision"].as_u64().unwrap() as u32;
    let other_revision = own_revision(&other);
    let extended_revision = own_revision(&extended);
    let removed_revision = own_revision(&removed);
    let put_other = |graph: &Value| edit_for(url, IMPORTED, owner, graph);
    let mut reused = other.clone();
    reused["transitions"][0]["id"] = json!(transition);
    let rejected = put_other(&reused);
    assert_eq!(rejected.status(), 422);
    assert!(
        rejected
            .text()
            .unwrap()
            .contains("transition ID belongs to another workflow")
    );
    let mut reuse_state = other.clone();
    reuse_state["states"].as_array_mut().unwrap().push(
        json!({"id":retired_state,"name":"Historical state","category":"active","position":99}),
    );
    let rejected = put_other(&reuse_state);
    assert_eq!(rejected.status(), 422);
    assert_eq!(
        rejected.text().unwrap(),
        "state ID belongs to another workflow"
    );
    assert_eq!(head_as(url, STARTER, owner), removed);
    assert_eq!(head_as(url, IMPORTED, owner), other);
    assert_eq!(
        observe_named(url, &integration, &other_issue),
        original_route
    );
    assert_eq!(
        read(url, STARTER, Some(2), owner).json::<Value>().unwrap(),
        original
    );
    assert_eq!(
        read(url, STARTER, Some(extended_revision), owner)
            .json::<Value>()
            .unwrap(),
        extended
    );

    let mut new_workflow = original.clone();
    new_workflow["id"] = json!(Uuid::new_v4());
    new_workflow.as_object_mut().unwrap().remove("revision");
    new_workflow["name"] = json!("Separate workflow");
    let initial = Uuid::new_v4();
    let terminal = Uuid::new_v4();
    new_workflow["initial_state_id"] = json!(initial);
    new_workflow["states"][0]["id"] = json!(initial);
    new_workflow["states"][1]["id"] = json!(terminal);
    new_workflow["transitions"][0]["source_state_id"] = json!(initial);
    new_workflow["transitions"][0]["destination_state_id"] = json!(terminal);
    let publish =
        |graph: &Value| quarantine::post(&format!("{url}/v1/workflows"), owner, graph.clone());
    let rejected = publish(&new_workflow);
    assert_eq!(rejected.status(), 422);
    assert!(
        rejected
            .text()
            .unwrap()
            .contains("transition ID belongs to another workflow")
    );
    new_workflow["transitions"] = json!([]);
    new_workflow["states"].as_array_mut().unwrap().push(
        json!({"id":retired_state,"name":"Historical state","category":"active","position":2}),
    );
    let rejected = publish(&new_workflow);
    assert_eq!(rejected.status(), 422);
    assert!(
        rejected
            .text()
            .unwrap()
            .contains("state ID belongs to another workflow")
    );

    let mut revised = other.clone();
    revised["transitions"][0]["id"] = json!(Uuid::new_v4());
    let revised: Value = put_other(&revised)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let revised_revision = own_revision(&revised);
    select_fixture_workflow_as(url, owner, "default", STARTER);
    select_fixture_workflow_as(url, owner, "default", IMPORTED);
    stop_activity_server(server);
    {
        let db = Connection::open(instance.database()).unwrap();
        let stores: (u32, u32, u32) = db
            .query_row(
                "SELECT (SELECT count(*) FROM workflow_heads),
              (SELECT count(*) FROM workflow_definitions),
              (SELECT count(*) FROM activity WHERE kind='workflow_definition_published')",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(stores, (2, 5, 5));
        let revisions = db.prepare(
            "SELECT definition_revision FROM activity WHERE kind='project_default_workflow_changed' ORDER BY sequence"
        ).unwrap().query_map([], |r| r.get::<_,u32>(0)).unwrap()
            .collect::<rusqlite::Result<Vec<_>>>().unwrap();
        assert_eq!(
            revisions,
            [other_revision, removed_revision, revised_revision]
        );
    }

    let snapshot = super::named_backup::Snapshot::new(root.path(), &instance).unwrap();
    let restored = root.path().join("restored");
    let image = snapshot.verify_and_restore(&restored);
    {
        let held = Connection::open(&image).unwrap();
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
    }
    let rejected = root.path().join("rejected-restore");
    snapshot.reject_corruption("historical transition ownership", |db| {
        db.pragma_update(None, "foreign_keys", false)?;
        assert_eq!(db.execute(
            "UPDATE workflow_edge_external_actors SET edge_id=?1 WHERE revision=?2
                AND edge_id=(SELECT id FROM workflow_edges WHERE revision=?2 AND action='activate')",
            rusqlite::params![transition, other_revision])?, 1);
        assert_eq!(db.execute(
            "UPDATE workflow_edges SET id=?1 WHERE revision=?2 AND action='activate'",
            rusqlite::params![transition, other_revision])?, 1);
        Ok(())
    }, false, "transition ID belongs to another workflow", &rejected).unwrap();
    snapshot
        .reject_with(
            "INSERT INTO workflow_states VALUES (?1, ?2, 'active', 'Historical state', 99)",
            rusqlite::params![other_revision, retired_state],
            "state ID belongs to another workflow",
            &rejected,
        )
        .unwrap();
    snapshot
        .reject_with(
            "UPDATE workflow_states SET kind='backlog' WHERE revision=2 AND id=?",
            [WorkflowStateId::DONE.as_str()],
            "state ID must retain its historical category",
            &rejected,
        )
        .unwrap();

    for revision in [revised_revision, other_revision] {
        snapshot.reject_with(
            "DELETE FROM activity WHERE kind='workflow_definition_published' AND definition_revision=?",
            [revision], "inconsistent workflow publication history", &rejected,
        ).unwrap();
    }
    snapshot
        .reject_with(
            "UPDATE workflow_heads SET revision=?1 WHERE revision=?2",
            [other_revision, revised_revision],
            "inconsistent workflow publication history",
            &rejected,
        )
        .unwrap();
    let wrong_default = "project default workflow event does not match the historical head";
    for (sql, expected) in [
        (
            "DELETE FROM activity WHERE kind='project_created'",
            "inconsistent project default workflow history",
        ),
        (
            "UPDATE activity SET sequence=0 WHERE kind='project_created'",
            wrong_default,
        ),
    ] {
        snapshot.reject_with(sql, [], expected, &rejected).unwrap();
    }
    for (revision, default_revision) in [(revised_revision, 2), (other_revision, 4)] {
        snapshot.reject_with(
            "UPDATE activity SET definition_revision=?1 WHERE project_default_workflow_revision=?2",
            [revision,default_revision], wrong_default, &rejected,
        ).unwrap();
    }
    snapshot
        .reject_corruption(
            "orphan workflow state",
            |db| {
                db.pragma_update(None, "foreign_keys", false)?;
                assert_eq!(
                    db.execute(
                        "INSERT INTO workflow_states VALUES (?1, ?2, 'active', 'Orphan state', 0)",
                        rusqlite::params![revised_revision + 1, Uuid::new_v4().to_string()]
                    )?,
                    1
                );
                Ok(())
            },
            true,
            "unresolved database references",
            &rejected,
        )
        .unwrap();
    snapshot
        .require_startup_rejection(
            &restored,
            &image,
            "workflow state revision has no definition",
        )
        .unwrap();
}

fn restore_workflow_fixture(source: &NamedInstance, root: &Path) -> (Process, NamedInstance) {
    let restored = root.join("restored");
    source.restore_copy(&root.join("bundle"), &restored);
    NamedInstance::open(restored, "work", source.owner.clone())
}

fn issue_id(instance: &NamedInstance, title: &str) -> String {
    instance.issue(&["create", "--title", title])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn workflow_list_pages_current_active_definitions_without_project_links() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = &instance.owner;
    let list = |after: Option<String>| {
        let mut cli = instance.instance_cli();
        cli.args(["workflow", "list"]);
        if let Some(after) = after {
            cli.arg("--after").arg(after);
        }
        success(&mut cli)
    };
    let empty_of_custom = list(None);
    assert_eq!(empty_of_custom["items"].as_array().unwrap().len(), 1);
    assert_eq!(empty_of_custom["items"][0]["id"], STARTER);

    for n in 1..=32 {
        let id = Uuid::from_u128(n);
        let state = Uuid::new_v4();
        quarantine::post(
            &format!("{url}/v1/workflows"),
            owner,
            json!({
                "id": id, "name": format!("Unassigned {n}"), "initial_state_id": state,
                "states": [{"id": state, "name": "Work", "position": 0, "category": "active"}],
                "transitions": []
            }),
        )
        .error_for_status()
        .unwrap();
    }
    let id = Uuid::from_u128(1).to_string();
    let mut graph = head_as(url, &id, owner);
    let earlier_revision = graph["revision"].as_u64().unwrap();
    graph["name"] = json!("Renamed");
    let current: Value = edit_for(url, &id, owner, &graph)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_ne!(current["revision"], earlier_revision);
    let first = list(None);
    let subjects = first["items"].as_array().unwrap();
    assert_eq!(subjects.len(), 32);
    assert_eq!(
        subjects[0],
        json!({"id": id, "name": "Renamed", "revision": current["revision"]})
    );
    let token = first["next_after"].as_str().unwrap().to_owned();
    assert_eq!(token, Uuid::from_u128(32).to_string());
    let second = list(Some(token));
    assert_eq!(second["items"], empty_of_custom["items"]);
    assert!(second.get("next_after").is_none_or(Value::is_null));

    http()
        .delete(format!("{url}/v1/workflows/{id}"))
        .bearer_auth(owner)
        .query(&[("base_revision", current["revision"].as_u64().unwrap())])
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    let after_retire = list(None);
    assert_eq!(after_retire["items"].as_array().unwrap().len(), 32);
    assert!(after_retire.get("next_after").is_none_or(Value::is_null));
    assert_eq!(
        after_retire["items"][0]["id"],
        Uuid::from_u128(2).to_string()
    );
}

#[test]
fn owner_retires_unused_definition_and_reads_it_under_held_restore() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = &instance.owner;
    let (_, integration) = register_actor_with(
        instance.instance_cli(),
        url,
        owner,
        "tracer",
        &root.path().join("integration.key"),
    );
    let id = Uuid::new_v4();
    let state = Uuid::new_v4();
    let definition = json!({
        "id":id,"revision":0,"name":"Retire this workflow","initial_state_id":state,
        "states":[{"id":state,"name":"Work","position":0,"category":"active"}],"transitions":[]
    });
    let create = |url: &str| -> Value {
        quarantine::post(&format!("{url}/v1/workflows"), owner, definition.clone())
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    let published = create(url);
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
    assert_eq!(retire(owner, revision + 1).status(), 409);

    quarantine::post(
        &format!("{url}/v1/projects"),
        owner,
        json!({"id":"ops","name":"Operations","workflow_id":id,"workflow_revision":revision}),
    )
    .error_for_status()
    .unwrap();
    let retirement_cli = |key: &str| {
        instance
            .instance_cli()
            .env("SHUNT_API_KEY", key)
            .args([
                "workflow",
                "retire",
                &id.to_string(),
                "--base-revision",
                &revision.to_string(),
            ])
            .output()
            .unwrap()
    };
    let denied = retirement_cli(&integration);
    assert!(!denied.status.success() && denied.stdout.is_empty());
    let stderr = String::from_utf8(denied.stderr).unwrap();
    assert!(
        stderr.contains("HTTP 403") && !stderr.contains("referenced by"),
        "{stderr}"
    );
    let refused = retirement_cli(owner);
    assert!(!refused.status.success() && refused.stdout.is_empty());
    let stderr = String::from_utf8(refused.stderr).unwrap();
    assert!(
        stderr.contains("HTTP 409") && stderr.contains("referenced by project default ops"),
        "{stderr}"
    );
    assert_eq!(head_as(url, &id.to_string(), owner), published);
    http()
        .put(format!("{url}/v1/projects/ops/default-workflow"))
        .bearer_auth(owner)
        .json(&json!({"base_revision":1,"workflow_id":STARTER}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    let result = retirement_cli(owner);
    assert!(result.status.success(), "{result:?}");
    let check_history = |url: &str| {
        assert_eq!(read(url, &id.to_string(), None, owner).status(), 404);
        let recorded: Value = read(url, &id.to_string(), Some(revision), owner)
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(recorded, published);
        assert_eq!(create(url), published);
    };
    check_history(url);

    stop_activity_server(server);
    let (_server, restored) = restore_workflow_fixture(&instance, root.path());
    check_history(&restored.url);
}

#[test]
fn owner_creates_shared_workflow_and_replays_original_after_edit_and_restore() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = &instance.owner;
    let (_, integration) = register_actor_with(
        instance.instance_cli(),
        url,
        owner,
        "tracer",
        &root.path().join("integration.key"),
    );

    let old_issue = issue_id(&instance, "keep the starter state");
    let old_before = instance.issue(&["show", &old_issue]);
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
    for key in [RUNNER, integration.as_str()] {
        assert_eq!(post(url, key, &definition).status(), 403);
    }
    let mut invalid = definition.clone();
    invalid["initial_state_id"] = json!(Uuid::new_v4());
    assert_eq!(post(url, owner, &invalid).status(), 422);
    let oversized = " ".repeat(shunt::workflow_graph::MAX_WORKFLOW_EDIT_BYTES + 1);
    assert_eq!(
        http()
            .post(format!("{url}/v1/workflows"))
            .bearer_auth(owner)
            .body(oversized)
            .send()
            .unwrap()
            .status(),
        413
    );
    assert_eq!(read(url, &id, None, owner).status(), 404);

    let file = root.path().join("live-workflow.json");
    fs::write(&file, serde_json::to_vec_pretty(&definition).unwrap()).unwrap();
    let create = || {
        let output = instance
            .instance_cli()
            .args(["workflow", "create"])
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
        let second = post(url, owner, &definition)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap();
        (first.join().unwrap(), second)
    });
    assert_eq!(created, concurrent);
    assert_eq!(created, head_as(url, &id, owner));
    let revision = created["revision"].as_u64().unwrap() as u32;
    assert_eq!(revision, 3);

    let mut name_conflict = definition.clone();
    name_conflict["id"] = json!(Uuid::new_v4());
    name_conflict["states"] =
        json!([{"id": Uuid::new_v4(),"name":"Ready","category":"active","position":0}]);
    name_conflict["initial_state_id"] = name_conflict["states"][0]["id"].clone();
    assert_eq!(post(url, owner, &name_conflict).status(), 422);

    let default = || {
        http()
            .get(format!("{url}/v1/projects/default/pickup"))
            .bearer_auth(owner)
            .send()
            .unwrap()
            .json::<Value>()
            .unwrap()
    };
    assert_eq!(default()["default_workflow_id"], STARTER);
    http()
        .put(format!("{url}/v1/projects/default/default-workflow"))
        .bearer_auth(owner)
        .json(&json!({"workflow_id":id,"base_revision":1}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    let new_issue = issue_id(&instance, "use the live default");
    let new_view = instance.issue(&["show", &new_issue]);
    assert_eq!(new_view["workflow_state"], initial);
    assert_eq!(new_view["workflow_revision"], revision);
    assert_eq!(instance.issue(&["show", &old_issue]), old_before);

    let mut edited = created.clone();
    edited["description"] = json!("A later edit");
    let current: Value = http()
        .put(format!("{url}/v1/workflows/{id}"))
        .bearer_auth(owner)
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
            post(url, owner, &reordered)
                .error_for_status()
                .unwrap()
                .json::<Value>()
                .unwrap(),
            created
        );
        let mut changed = definition.clone();
        changed["description"] = json!("A conflicting create");
        assert_eq!(post(url, owner, &changed).status(), 409);
        assert_eq!(head_as(url, &id, owner), current);
    };
    check_replay(url);
    stop_activity_server(server);
    let (server, instance) = NamedInstance::open(
        root.path().join("deployment"),
        "work",
        instance.owner.clone(),
    );
    check_replay(&instance.url);
    stop_activity_server(server);
    let snapshot = super::named_backup::Snapshot::new(root.path(), &instance).unwrap();
    let destination = root.path().join("restored");
    snapshot.verify_and_restore(&destination);
    let (server, restored) = NamedInstance::open(destination, "work", instance.owner.clone());
    check_replay(&restored.url);
    let mut fresh = name_conflict;
    fresh["name"] = json!("Valid workflow while held");
    assert_eq!(post(&restored.url, owner, &fresh).status(), 409);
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
    assert_eq!(published(&instance.database()), 1);
    assert_eq!(published(&restored.database()), 1);
    snapshot.reject_with(
        "DELETE FROM activity WHERE kind='workflow_definition_published' AND definition_revision=?",
        [revision], "inconsistent workflow publication history",
        &root.path().join("rejected-create-restore"),
    ).unwrap();
}

#[test]
fn near_limit_workflow_round_trips_cli_and_api() {
    use shunt::workflow_graph::{MAX_DEFINITION_BYTES, MAX_WORKFLOW_EDIT_BYTES};
    let root = tempfile::tempdir().unwrap();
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
    let path = root.path().join("large.json");
    let compact = serde_json::to_vec(&graph).unwrap();
    assert_eq!(compact.len(), MAX_DEFINITION_BYTES);
    fs::write(&path, compact).unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = &instance.owner;
    let published = instance.install_default_workflow(graph.clone());
    let revision = published["revision"].as_u64().unwrap();
    let address_id = Uuid::from_u128(900).to_string();
    let call = |args: &[&str]| {
        let output = instance
            .instance_cli()
            .args(["workflow"])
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
    assert!(!serve.contains("--workflow-definition"));
    assert!(!serve.contains("JSON Output"));
    let mut changed = old.clone();
    changed["name"] = json!("Workflow after owner edit");
    let pretty = serde_json::to_vec_pretty(&changed).unwrap();
    assert!(pretty.len() > MAX_WORKFLOW_EDIT_BYTES);
    fs::write(&path, pretty).unwrap();
    let saved = call(&["edit", &address_id, path.to_str().unwrap()]);
    assert_eq!(saved, call(&["show", &address_id]));
    let saved: Value = serde_json::from_slice(&saved).unwrap();
    assert_eq!(saved["revision"], revision + 1);
    assert_eq!(saved["transitions"], old["transitions"]);
    assert_eq!(saved["states"], old["states"]);
    assert_eq!(
        call(&["show", &address_id, "--revision", &revision.to_string()]),
        original
    );

    let endpoint = format!("{url}/v1/workflows/{address_id}");
    let mut body = read(url, &address_id, None, owner)
        .bytes()
        .unwrap()
        .to_vec();
    let raw = |bytes: Vec<u8>| {
        http()
            .put(&endpoint)
            .bearer_auth(owner)
            .header("Content-Type", "application/json")
            .body(bytes)
            .send()
            .unwrap()
    };
    body.resize(MAX_WORKFLOW_EDIT_BYTES + 1, b' ');
    assert_eq!(raw(body).status(), 413);
    assert_eq!(head_as(url, &address_id, owner), saved);
    let fresh = raw(serde_json::to_vec(&saved).unwrap());
    assert_eq!(fresh.status(), 200);
    assert_eq!(fresh.json::<Value>().unwrap()["revision"], revision + 2);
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
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = &instance.owner;
    let id = Uuid::new_v4().to_string();
    let initial = Uuid::new_v4().to_string();
    let removable = Uuid::new_v4().to_string();
    let original: Value = quarantine::post(
        &format!("{url}/v1/workflows"),
        owner,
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
    select_fixture_workflow_as(url, owner, "default", &id);
    quarantine::post(
        &format!("{url}/v1/projects"),
        owner,
        json!({"id":"ops","name":"Operations","workflow_id":id,"workflow_revision":original["revision"]}),
    )
    .error_for_status()
    .unwrap();

    let sibling = success(instance.cli().args([
        "--project",
        "work/ops",
        "issue",
        "create",
        "--title",
        "Real sibling issue",
    ]));
    let issue = sibling["issue_id"].as_str().unwrap();
    let move_issue = |state: &str, workflow: Option<&str>| {
        let before = instance.issue(&["show", "work/ops/1"]);
        let mut command = instance.cli();
        command.args([
            "issue",
            "move",
            "work/ops/1",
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
        let after = instance.issue(&["show", "work/ops/1"]);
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
    let refused = edit_for(url, &id, owner, &reduced);
    assert_eq!(refused.status(), 409);
    assert_eq!(
        refused.text().unwrap(),
        format!("cannot remove state {removable}: referenced by issue {issue}")
    );
    assert_eq!(head_as(url, &id, owner), original);
    assert_eq!(instance.issue(&["show", "work/ops/1"]), occupied);

    let definition_cli = |instance: &NamedInstance, args: &[&str]| {
        instance
            .instance_cli()
            .args(["workflow"])
            .args(args)
            .output()
            .unwrap()
    };
    let retire = |graph: &Value| {
        definition_cli(
            &instance,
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
        assert_eq!(head_as(url, &id, owner), *graph);
    };

    select_fixture_workflow_as(url, owner, "default", STARTER);
    refuse_retirement(&original, "referenced by project default ops");
    select_fixture_workflow_as(url, owner, "ops", STARTER);
    refuse_retirement(&original, &format!("referenced by issue {issue}"));

    move_issue(&initial, None);
    let edited: Value = edit_for(url, &id, owner, &reduced)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(head_as(url, &id, owner), edited);
    assert_eq!(edited["states"], reduced["states"]);
    assert_ne!(edited["revision"], original["revision"]);
    // Removing the state does not remove the issue's reference to the definition.
    refuse_retirement(&edited, &format!("referenced by issue {issue}"));
    let target = WorkflowStateId::IMPLEMENT.as_str();
    let moved = move_issue(target, Some(STARTER));
    let retired = retire(&edited);
    assert!(retired.status.success(), "{retired:?}");

    let check_history = |instance: &NamedInstance| {
        assert_eq!(read(&instance.url, &id, None, owner).status(), 404);
        for graph in [&original, &edited] {
            let history = definition_cli(
                instance,
                &["show", &id, "--revision", &graph["revision"].to_string()],
            );
            assert!(history.status.success(), "{history:?}");
            assert_eq!(
                serde_json::from_slice::<Value>(&history.stdout).unwrap(),
                *graph
            );
        }
        let current = instance.issue(&["show", "work/ops/1"]);
        assert_eq!(current["issue_id"], issue);
        assert_eq!(current["workflow_state"], target);
        assert_eq!(current["state_entry_version"], moved["state_entry_version"]);
    };
    check_history(&instance);

    stop_activity_server(server);
    let (_server, restored) = restore_workflow_fixture(&instance, root.path());
    let url = &restored.url;
    let held: Value = http()
        .get(format!("{url}/v1/restore"))
        .bearer_auth(owner)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert!(held["restore_id"].is_string());
    check_history(&restored);
}

#[test]
fn state_removal_keeps_rejected_proposal_and_context_history_through_held_restore() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let url = &instance.url;
    let origin = &instance.origin;
    let owner = &instance.owner;
    let target = Uuid::new_v4().to_string();
    let mut graph = head_as(url, STARTER, owner);
    graph["states"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":target,"name":"Removable work","category":"active","position":2}));
    let original: Value = edit(url, owner, &graph)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let sibling: Value = quarantine::post(
        &format!("{url}/v1/projects"),
        owner,
        json!({"id":"ops","name":"Ops","workflow_id":STARTER,
            "workflow_revision":original["revision"]}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    assert_eq!(sibling["id"], "ops");
    let parent = issue_id(&instance, "Parent");
    let begin = |instance: &NamedInstance, state: &str| {
        let mut scope = instance.default_scope();
        scope.state = state.to_owned();
        let mut declaration = instance.default_declaration();
        declaration["enabled_agents"] = json!([scope]);
        let mut stream = BufReader::new(
            declarations::connect_work(&instance.origin, RUNNER, &declaration, WAIT)
                .error_for_status()
                .unwrap(),
        );
        let offer = frame(&mut stream);
        let registration: Value = declarations::register(&instance.origin, Uuid::new_v4(), &offer)
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        let agent = Agent::registered(&registration);
        agent.start(&instance.origin).error_for_status().unwrap();
        (stream, agent)
    };
    let (first_stream, agent) = begin(&instance, WorkflowStateId::IMPLEMENT.as_str());
    let first_claim = declarations::claim_fixture(origin, &agent.id, &agent.key, agent.execution);
    assert_eq!(
        instance.issue(&["show", &parent])["claim"]["id"],
        first_claim
    );
    let report = json!({"process":{"status":"exited","code":0,"checkouts":[]},"usage":null});
    let issue: Value = quarantine::post(
        &quarantine::proposal_path(origin, &agent.id),
        &agent.key,
        json!({"execution_id":agent.execution,"request_id":Uuid::new_v4(),
            "title":"Pending issue"}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    let issue = issue["issue_id"].as_str().unwrap();
    let pending = instance.issue(&["show", issue]);
    assert!(pending["workflow_state"].is_null());
    let mut removal = original.clone();
    removal["states"]
        .as_array_mut()
        .unwrap()
        .retain(|state| state["id"] != target);
    let refused = |kind: &str, reference: &str| {
        let response = edit(url, owner, &removal);
        assert_eq!(response.status(), 409);
        assert_eq!(
            response.text().unwrap(),
            format!("cannot remove state {target}: referenced by {kind} {reference}")
        );
        assert_eq!(head_as(url, STARTER, owner), original);
    };
    assert_eq!(instance.issue(&["show", issue]), pending);
    quarantine::post(
        &format!("{url}/v1/issues/{issue}/review"),
        owner,
        json!({"base_version":pending["version"],"decision":"reject"}),
    )
    .error_for_status()
    .unwrap();

    let item = Uuid::new_v4().to_string();
    let context = format!("{url}/v1/projects/default/context/items/{item}");
    http()
        .put(&context)
        .bearer_auth(owner)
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
        .bearer_auth(owner)
        .query(&[("base_revision", 1)])
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();

    let move_parent = |state: &str| {
        let observed = instance.issue(&["show", &parent]);
        quarantine::post(
            &format!("{url}/v1/projects/default/issues/{parent}/move"),
            owner,
            json!({
                "state":state, "base_version":observed["version"]
            }),
        )
        .error_for_status()
        .unwrap();
    };
    move_parent(&target);
    agent.finish(origin, &report);
    agent.stop(origin, agent.execution);
    drop(first_stream);

    let (work_stream, agent) = begin(&instance, &target);
    assert_eq!(instance.history(&agent.id)["state"], target);
    move_parent(WorkflowStateId::IMPLEMENT.as_str());
    refused("unsettled run", &agent.id);
    agent.finish(origin, &report);
    let settled = instance.history(&agent.id);
    assert_eq!(settled["stop_pending"], true);
    let execution = agent.execution.to_string();
    let run = agent.id.clone();
    drop(work_stream);

    let declaration = |sequence: u64, scopes: Value| {
        let mut declaration =
            declarations::declaration(sequence, "local", &[("local-command", "fixed")]);
        declaration["enabled_agents"] = scopes;
        declaration
    };
    let target_scope =
        json!([{"instance_id":"work","project_id":"default","workflow":STARTER,"state":target}]);
    let stream =
        declarations::connect_work(origin, RUNNER, &declaration(1, target_scope.clone()), WAIT);
    assert_eq!(stream.status(), 200);
    let generation = declarations::generation(&stream);
    refused("runner declaration for project", "default");
    assert_eq!(
        declarations::replace(origin, RUNNER, generation, &declaration(2, json!([]))),
        204
    );
    let current: Value = edit(url, owner, &removal)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(current["states"], removal["states"]);
    assert_eq!(current["transitions"], removal["transitions"]);
    assert_ne!(current["revision"], original["revision"]);
    assert_eq!(instance.history(&run), settled);
    let rejected = instance.issue(&["show", issue]);
    assert_eq!(rejected["proposal"]["decision"], "rejected");
    drop(stream);

    stop_activity_server(server);
    let snapshot = super::named_backup::Snapshot::new(root.path(), &instance).unwrap();
    let restored_path = root.path().join("restored");
    snapshot.verify_and_restore(&restored_path);
    let restored_for_boot = root.path().join("invalid-boot");
    let boot_image = snapshot.verify_and_restore(&restored_for_boot);
    let (_server, instance) = NamedInstance::open(restored_path, "work", instance.owner);
    let url = &instance.url;
    let origin = &instance.origin;
    let owner = &instance.owner;
    assert_eq!(head_as(url, STARTER, owner), current);
    assert_eq!(
        read(
            url,
            STARTER,
            Some(original["revision"].as_u64().unwrap() as u32),
            owner
        )
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .unwrap(),
        original
    );
    assert_eq!(instance.issue(&["show", issue]), rejected);
    assert_eq!(instance.history(&run), settled);
    let context_history: Value = http()
        .get(format!("{url}/v1/context/items/{item}"))
        .bearer_auth(owner)
        .query(&[("revision", 1)])
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(context_history["payload"]["body"], "Archived context");
    let held = edit(url, owner, &current);
    assert_eq!(held.status(), 409);
    assert_eq!(held.text().unwrap(), "dispatch held after restore");

    quarantine::stop(origin, &run, &execution);
    let hold: Value = http()
        .get(format!("{url}/v1/restore"))
        .bearer_auth(owner)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    quarantine::post(
        &format!("{url}/v1/restore"),
        owner,
        json!({
            "restore_id":hold["restore_id"], "original_fenced":true
        }),
    )
    .error_for_status()
    .unwrap();

    let stream = declarations::connect_work(
        origin,
        RUNNER,
        &declaration(1, target_scope),
        Duration::from_millis(500),
    );
    assert_eq!(stream.status(), 200);
    let offered = json!({
        "generation":declarations::generation(&stream),
        "instance_id":"work","project_id":"default","workflow":STARTER,"state":target
    });
    let denied = declarations::register(origin, Uuid::new_v4(), &offered);
    assert_eq!(denied.status(), 409);
    assert_eq!(
        denied.text().unwrap(),
        "agent requires an active workflow state"
    );
    blockers::assert_no_offer(BufReader::new(stream));

    let (_stream, agent) = begin(&instance, WorkflowStateId::IMPLEMENT.as_str());
    declarations::claim_fixture(origin, &agent.id, &agent.key, agent.execution);
    let denied = quarantine::post(
        &quarantine::proposal_path(origin, &agent.id),
        &agent.key,
        json!({"execution_id":agent.execution,"request_id":Uuid::new_v4(),
            "title":"Removed destination","requested_state":target}),
    );
    assert_eq!(denied.status(), 422);
    let denied = http()
        .put(format!(
            "{url}/v1/projects/default/context/items/{}",
            Uuid::new_v4()
        ))
        .bearer_auth(owner)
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
        owner,
        json!({"request_id":Uuid::new_v4(),"entry":"Stale state"}),
    );
    assert_eq!(denied.status(), 422);
    assert_eq!(denied.text().unwrap(), "unknown current workflow state");

    let context_error = format!("missing current workflow state for context item {item}");
    snapshot
        .reject_corruption(
            "rejected-live-context",
            |db| {
                let sequence: i64 = db.query_row(
            "DELETE FROM context_item_versions WHERE item_id=? AND revision=2 AND payload IS NULL
             RETURNING activity_sequence", [&item], |row| row.get(0))?;
                assert_eq!(
                    db.execute("DELETE FROM activity WHERE sequence=?", [sequence])?,
                    1
                );
                Ok(())
            },
            false,
            &context_error,
            &root.path().join("rejected-live-context"),
        )
        .unwrap();
    snapshot
        .require_startup_rejection(&restored_for_boot, &boot_image, &context_error)
        .unwrap();
}

#[test]
fn readding_a_removed_state_keeps_its_historical_category() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = &instance.owner;
    let original = head_as(url, STARTER, owner);
    let removed: Value = edit(url, owner, &without_starter_done(original.clone()))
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
    let refused = edit(url, owner, &changed);
    assert_eq!(refused.status(), 422);
    assert_eq!(
        refused.text().unwrap(),
        "state ID must retain its historical category"
    );
    assert_eq!(head_as(url, STARTER, owner), removed);
    let current: Value = edit(url, owner, &readded)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_ne!(current["revision"], removed["revision"]);
    assert_eq!(current["states"], original["states"]);
    assert_eq!(current["transitions"], original["transitions"]);
    assert_eq!(
        read(
            url,
            STARTER,
            Some(shunt::workflow::WORKFLOW_REVISION),
            owner
        )
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .unwrap(),
        original
    );
}
