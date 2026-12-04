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
    http()
        .put(format!("{url}/v1/workflows/{STARTER}"))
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
        cli(&url, &["create", "--task", task])["issue_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let claimed = create("claimed");
    let candidate = create("candidate");
    let routed = create("actor");
    let unrelated = activation::imported(&url, "unaffected");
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
    graph["transitions"] = json!([]);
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
    assert_eq!(
        agent
            .pickup(&url, agent.request(stale_candidate.clone()))
            .status(),
        409
    );
    let fresh = agent.candidate(&url, &candidate);
    assert_ne!(fresh["decision"], stale_candidate["decision"]);
    assert_eq!(fresh["version"], stale_candidate["version"]);
    let actor_after = observed(&url, &routed);
    assert_ne!(
        actor_after["route_decision"],
        actor_before["route_decision"]
    );
    assert_eq!(actor_after["version"], actor_before["version"]);
    assert_eq!(actor_after["workflow_revision"], current["revision"]);
    let mut stale_route = actor_after.clone();
    stale_route["route_decision"] = actor_before["route_decision"].clone();
    assert_eq!(
        actor_write(
            &url,
            &routed,
            "complete",
            EXTERNAL,
            &stale_route,
            actor_base.clone()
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
        "SELECT actor,definition_revision FROM activity WHERE kind='workflow_definition_published'",
    ).unwrap().query_map([], |row| Ok((row.get(0)?,row.get(1)?))).unwrap()
        .collect::<rusqlite::Result<_>>().unwrap();
    assert_eq!(
        published,
        [("user".into(), current["revision"].as_u64().unwrap() as u32)]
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

#[test]
fn publication_failure_rolls_back_the_head_and_route_before_cli_retry() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    install_routing_policy(&url, ROUTING);
    let issue = cli(&url, &["create", "--task", "actor"])["issue_id"]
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
    assert_eq!(head(&url, STARTER), original);
    assert_eq!(observed(&url, &issue), route);
    stop_activity_server(server);
    let db = Connection::open(&f.db).unwrap();
    let counts: (u32,u32) = db.query_row(
        "SELECT (SELECT count(*) FROM workflow_definitions),
                (SELECT count(*) FROM activity WHERE kind IN ('workflow_definition_published','route_exited'))",
        [], |r| Ok((r.get(0)?,r.get(1)?)),
    ).unwrap();
    assert_eq!(counts, (1, 0));
    db.execute_batch("DROP TRIGGER reject_definition_event")
        .unwrap();
    drop(db);
    let (server, url) = f.server("");
    let call = |args: &[&str]| {
        let output = command()
            .env("SHUNT_USER_KEY", USER)
            .env_remove("SHUNT_EXTERNAL_KEY")
            .args(["--server", &url, "workflow", "definition"])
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
    let mut rejected = Process(
        command()
            .env("SHUNT_USER_KEY", USER)
            .env("SHUNT_RUNNER_KEY", RUNNER)
            .env("SHUNT_SERVER_SEED", SEED)
            .args(["serve", "--listen", "127.0.0.1:0", "--database"])
            .arg(&f.db)
            .arg("--repository")
            .arg(&f.repo)
            .args(["--revision", "main", "--workflow-definition"])
            .arg(&path)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    assert!(!rejected.wait_for_exit().success());
    let stderr = std::io::read_to_string(rejected.0.stderr.take().unwrap()).unwrap();
    assert!(
        stderr.contains("startup installation cannot edit an existing workflow"),
        "{stderr}"
    );

    Connection::open(&f.db)
        .unwrap()
        .execute(
            "UPDATE activity SET actor='external:tracer' WHERE kind='workflow_definition_published'",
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
