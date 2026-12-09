use super::deployment::NamedInstance;
use super::integration_key::register_actor_with;
use super::quarantine::{post, register_scope, stop};
use super::restore::stop_server;
use super::*;

fn lifecycle_definition(open_action: &str) -> (Value, Uuid, Uuid, Uuid) {
    let backlog = Uuid::new_v4();
    let active = Uuid::new_v4();
    let terminal = Uuid::new_v4();
    let edge = |action, source, destination, actors: Value, requirements: Value| {
        json!({"id":Uuid::new_v4(),"action":action,"source_state_id":source,
            "destination_state_id":destination,"actors":actors,"requirements":requirements})
    };
    let user = json!([{"kind":"user"}]);
    let external = json!([{"kind":"external","name":"tracer"}]);
    let gate = json!([{"name":"proof","kind":"file","content_type_prefix":null}]);
    let graph = json!({
        "id":Uuid::new_v4(),"name":"Lifecycle fixture","description":null,
        "initial_state_id":backlog,
        "states":[
            {"id":backlog,"name":"Intake","position":0,"category":"backlog"},
            {"id":active,"name":"Build","position":1,"category":"active"},
            {"id":terminal,"name":"Done","position":2,"category":"terminal"}],
        "transitions":[
            edge("activate",backlog,active,user.clone(),gate.clone()),
            edge(open_action,backlog,active,Value::Null,json!([])),
            edge("activate-external",backlog,active,external.clone(),json!([])),
            edge("complete",active,terminal,Value::Null,json!([])),
            edge("reopen",terminal,active,user,gate),
            edge("reopen-external",terminal,active,external,json!([]))]
    });
    (graph, backlog, active, terminal)
}

fn install_graph(instance: &NamedInstance, graph: Value) -> Value {
    post(
        &format!("{}/v1/workflows", instance.url),
        &instance.owner,
        graph,
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap()
}

#[test]
fn sibling_agent_completes_its_proposal_after_evidenced_owner_activation() {
    use super::blockers::run_executor;
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let url = &instance.url;
    let origin = &instance.origin;
    let owner = &instance.owner;
    let root = root.path();
    let (graph, backlog, active, terminal) = lifecycle_definition("activate-open");
    let graph = install_graph(&instance, graph);
    let repo = root.join("repo");
    fixture_repository(&repo);
    let workflow = graph["id"].as_str().unwrap();
    post(
        &format!("{url}/v1/projects"),
        owner,
        json!({"id":"ops","name":"Ops Team","workflow_id":workflow,"workflow_revision":graph["revision"]}),
    )
    .error_for_status()
    .unwrap();
    http()
        .put(format!(
            "{url}/v1/projects/ops/context/items/{}",
            Uuid::new_v4()
        ))
        .bearer_auth(owner)
        .json(&json!({"base_revision":0,"item":{
            "scope":{"scope":"project","project_id":"ops"},"position":0,"name":"repo",
            "payload":{"kind":"repository","source":repo,"reference":"HEAD","checkout_dir":"ops"}
        }}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    let parent: Value = post(
        &format!("{url}/v1/projects/ops/issues"),
        owner,
        json!({"title":"propose a child","request_id":Uuid::new_v4()}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    let parent = parent["issue_id"].as_str().unwrap();
    instance.issue(&[
        "transition",
        "work/ops/1",
        "activate-open",
        "--base-version",
        "1",
        "--workflow-revision",
        &graph["revision"].to_string(),
    ]);
    let (_stream, assignment) = register_scope(&instance, "ops", workflow, &active.to_string());
    let run = assignment["run_id"].as_str().unwrap();
    let mut executor = run_executor(
        origin,
        &assignment,
        r#"
        jq -e '.context.project_id == "ops"' >/dev/null
        test "$(cat ops/fixture)" = "committed fixture"
        agent() { "$SHUNT_AGENT_CLI" issue "$@"; }
        candidate() { agent queue | jq -ce --arg id "$1" '.[] | select(.issue == $id)'; }
        complete() {
            observed=$(agent actions "$1")
            base=$(printf '%s' "$observed" | jq -er .version)
            revision=$(printf '%s' "$observed" | jq -er .workflow_revision)
            agent transition "$1" complete --base-version "$base" --workflow-revision "$revision" >/dev/null
        }
        agent claim --candidate "$(candidate "$2")" >/dev/null
        child=$(agent create --title 'child needs evidence' | jq -er .issue_id)
        complete "$2"
        printf '%s\n' "$child" > "$1/proposed.tmp"
        mv "$1/proposed.tmp" "$1/proposed"
        for attempt in $(seq 1 300); do
            test ! -f "$1/approved" || break
            sleep .05
        done
        test -f "$1/approved"
        agent queue | jq -e --arg id "$child" 'all(.[]; .issue != $id)' >/dev/null
        touch "$1/backlog-checked"
        for attempt in $(seq 1 300); do
            if selected=$(candidate "$child"); then
                agent claim --candidate "$selected" >/dev/null
                complete "$child"
                exit 0
            fi
            sleep .05
        done
        exit 98
        "#,
        &[root, Path::new(parent)],
    );
    let execution = executor.execution_id();
    wait_until_named("sibling proposal", || root.join("proposed").exists());
    let child = fs::read_to_string(root.join("proposed")).unwrap();
    let child = child.trim();
    let reference = "work/ops/2";
    let detail = || {
        http()
            .get(format!("{url}/v1/projects/ops/issues/{child}"))
            .bearer_auth(owner)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .unwrap()
    };
    let proposed = instance.issue(&["show", reference]);
    assert_eq!(proposed["issue_id"], child);
    assert_eq!(proposed["status"], "quarantined");
    assert_eq!(proposed["workflow_state"], Value::Null);
    assert_eq!(proposed["state_entry_version"], Value::Null);
    assert_eq!(
        proposed["proposal"],
        json!({
            "creator_run":run,"decision":"pending","reviewer":null
        })
    );
    assert!(proposed.get("transition_evidence").is_none());
    assert_eq!(detail(), proposed.to_string());

    let owner_command = |args: &[&str]| {
        let output = command()
            .env("SHUNT_API_KEY", owner)
            .env("SHUNT_SERVER", origin)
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
    owner_command(&[
        "issue",
        "approve",
        reference,
        "--base-version",
        &proposed["version"].to_string(),
    ]);
    let approved = instance.issue(&["show", reference]);
    assert_eq!(approved["workflow_state"], backlog.to_string());
    fs::write(root.join("approved"), "").unwrap();
    wait_until_named("approved child absent from pickup", || {
        root.join("backlog-checked").exists()
    });

    let evidence = root.join("evidence.txt");
    fs::write(&evidence, "owner evidence for this backlog visit").unwrap();
    let receipt: Value = serde_json::from_slice(&owner_command(&[
        "artifact",
        "attach",
        reference,
        "proof",
        "--file",
        evidence.to_str().unwrap(),
        "--base-version",
        &approved["version"].to_string(),
    ]))
    .unwrap();
    let observed = instance.issue(&["actions", reference]);
    assert_eq!(observed["version"], receipt["issue_version"]);
    assert_eq!(
        observed["state_entry_version"],
        approved["state_entry_version"]
    );
    assert_eq!(
        observed["artifact_gates"]["activate"][0]["version_id"],
        receipt["version_id"]
    );
    let activated = instance.issue(&[
        "transition",
        reference,
        "activate",
        "--base-version",
        &observed["version"].to_string(),
        "--workflow-revision",
        &observed["workflow_revision"].to_string(),
        "--evidence-version",
        receipt["version_id"].as_str().unwrap(),
    ]);
    assert_eq!(activated["workflow_state"], active.to_string());
    assert_ne!(
        activated["state_entry_version"],
        observed["state_entry_version"]
    );
    assert!(executor.wait_for_exit().success());
    stop(origin, run, &execution);

    let completed = instance.issue(&["show", reference]);
    assert_eq!(detail(), completed.to_string());
    assert_eq!(completed["workflow_state"], terminal.to_string());
    let terminal_actions = instance.issue(&["actions", reference]);
    assert_eq!(terminal_actions["workflow_state"], terminal.to_string());
    assert_eq!(terminal_actions["available_actions"], json!(["reopen"]));
    let pin = &completed["transition_evidence"];
    assert_eq!(pin["actor"], "user");
    assert_eq!(pin["action"], "activate");
    assert_eq!(pin["from_entry_version"], approved["state_entry_version"]);
    assert_eq!(pin["artifacts"][0]["version_id"], receipt["version_id"]);
    let history = instance.history(run);
    assert_eq!(history["project_id"], "ops");
    assert_eq!(history["settlement"]["outcome"], "progress");
    let claims = history["claims"].as_array().unwrap();
    assert_eq!(claims.len(), 2);
    let child_claim = claims
        .iter()
        .find(|claim| claim["issue_id"] == child)
        .unwrap();
    assert_eq!(child_claim["state_entry"], activated["state_entry_version"]);
    assert_eq!(child_claim["outcome"], "transitioned");
}

#[test]
fn human_routed_sibling_actions_require_current_route_and_pin_evidence() {
    fn read(url: &str, key: &str) -> Value {
        http()
            .get(url)
            .bearer_auth(key)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    }

    let root = tempfile::tempdir().unwrap();
    let (mut graph, _, active, done) = lifecycle_definition("open");
    graph["initial_state_id"] = json!(active);
    graph["transitions"][3]["actors"] = json!([{"kind":"user"}]);
    graph["transitions"][3]["requirements"] = json!([
        {"name":"proof","kind":"file","content_type_prefix":null}
    ]);
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let graph = install_graph(&instance, graph);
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
    post(
        &format!("{url}/v1/projects"),
        owner,
        json!({
            "id":"ops","name":"Operations","workflow_id":graph["id"],"workflow_revision":graph["revision"]
        }),
    )
    .error_for_status()
    .unwrap();
    let key_path = root.path().join("member.key");
    let generated = command()
        .args(["member", "key", "--key-file"])
        .arg(&key_path)
        .output()
        .unwrap();
    assert!(generated.status.success(), "{generated:?}");
    let proof: Value = serde_json::from_slice(&generated.stdout).unwrap();
    let member = fs::read_to_string(key_path).unwrap();
    let member = member.trim();
    post(
        &format!("{url}/v1/members"),
        owner,
        json!({"id":"reviewer","fingerprint":proof["fingerprint"]}),
    )
    .error_for_status()
    .unwrap();
    for title in ["Await evidence", "Remaining issue"] {
        post(
            &format!("{url}/v1/projects/ops/issues"),
            owner,
            json!({"title":title,"request_id":Uuid::new_v4()}),
        )
        .error_for_status()
        .unwrap();
    }

    let path = "/v1/projects/ops/issues/1";
    let preview = |origin: &str, key: &str, number| {
        read(
            &format!("{origin}/v1/projects/ops/issues/{number}/workflow"),
            key,
        )
    };
    let take = |origin: &str, key: &str, number, view: &Value, evidence: &[Value]| {
        post(
            &format!("{origin}/v1/projects/ops/issues/{number}/transition/complete"),
            key,
            json!({
                "base_version":view["version"],"workflow_revision":view["workflow_revision"],
                "evidence_versions":evidence
            }),
        )
    };
    let revision = std::cell::Cell::new(1);
    let policy = |destination: Value| {
        instance.set_policy(
            revision.get(),
            &format!("package shunt.routing\ndestination := {destination}"),
        );
        revision.set(revision.get() + 1);
    };
    let no_route = preview(url, member, 1);
    assert_eq!(no_route["available_actions"], json!([]));
    policy(json!({"kind":"user","user_id":"reviewer"}));
    let named = preview(url, member, 1);
    assert_eq!(named["available_actions"], json!(["complete"]));
    assert_eq!(named["artifact_gates"]["complete"][0]["status"], "missing");
    assert!(named["route_decision"].is_null());
    assert_eq!(preview(url, owner, 1)["available_actions"], json!([]));
    for wrong in [integration.as_str(), RUNNER] {
        assert_eq!(take(url, wrong, 1, &named, &[]).status(), 403);
    }
    assert_eq!(take(url, owner, 1, &named, &[]).status(), 409);
    let missing = take(url, member, 1, &named, &[]);
    assert_eq!(missing.status(), 409);
    assert_eq!(
        missing.json::<Value>().unwrap()["artifact_gates"],
        named["artifact_gates"]["complete"]
    );

    // Policy revision alone can revoke a previously eligible actor.
    policy(json!({"kind":"user","user_id":"alice"}));
    let stale_route = take(url, member, 1, &named, &[]);
    assert_eq!(stale_route.status(), 409);
    assert_eq!(
        stale_route.text().unwrap(),
        "issue is not currently routed to this user"
    );
    assert_eq!(preview(url, owner, 1)["version"], named["version"]);
    assert_eq!(
        preview(url, owner, 1)["available_actions"],
        json!(["complete"])
    );
    for route in [
        json!({"kind":"agent","pairs":[{"model":"local-command","effort":"fixed"}]}),
        json!({"kind":"external_actor","actor":"tracer"}),
    ] {
        policy(route);
        assert_eq!(preview(url, owner, 1)["available_actions"], json!([]));
        assert_eq!(take(url, owner, 1, &named, &[]).status(), 409);
    }

    policy(json!({"kind":"any_user"}));
    assert_eq!(
        preview(url, owner, 1)["available_actions"],
        json!(["complete"])
    );
    assert_eq!(
        preview(url, member, 1)["available_actions"],
        json!(["complete"])
    );
    policy(json!({"kind":"any_actor"}));
    let owner_change = |resource: &str, body: Value| {
        http()
            .put(format!("{url}/v1/projects/ops/{resource}"))
            .bearer_auth(owner)
            .json(&body)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
    };
    owner_change("pickup", json!({"base_revision":1,"paused":true}));
    let upload = |bytes: &'static str, observed: &Value| -> Value {
        let sha = hex::encode(ring::digest::digest(
            &ring::digest::SHA256,
            bytes.as_bytes(),
        ));
        http()
            .post(format!("{url}{path}/artifacts"))
            .bearer_auth(owner)
            .query(&[
                ("name", "proof".to_owned()),
                ("base_version", observed["version"].to_string()),
                ("request_id", Uuid::new_v4().to_string()),
                ("sha256", sha),
            ])
            .body(bytes)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    let first = upload("old proof", &named);
    let second = upload("current proof", &preview(url, member, 1));
    let current = preview(url, member, 1);
    assert_eq!(current["available_actions"], json!(["complete"]));
    let superseded = take(url, member, 1, &current, &[first["version_id"].clone()]);
    assert_eq!(superseded.status(), 409);
    assert_eq!(
        superseded.json::<Value>().unwrap()["artifact_gates"],
        current["artifact_gates"]["complete"]
    );

    let done_by_user = command()
        .env("SHUNT_SERVER", origin)
        .env("SHUNT_API_KEY", member)
        .args([
            "--project",
            "work/ops",
            "issue",
            "transition",
            "1",
            "complete",
            "--base-version",
            &current["version"].to_string(),
            "--workflow-revision",
            &graph["revision"].to_string(),
            "--evidence-version",
            second["version_id"].as_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(done_by_user.status.success(), "{done_by_user:?}");
    let done_view: Value = serde_json::from_slice(&done_by_user.stdout).unwrap();
    assert_eq!(done_view["workflow_state"], done.to_string());
    assert_eq!(done_view["available_actions"], json!([]));
    let pin = |origin: &str| {
        read(&format!("{origin}{path}"), owner)["transition_evidence"]["artifacts"][0]["version_id"]
            .clone()
    };
    assert_eq!(pin(url), second["version_id"]);
    // The explicit reopen action does not reuse proof from the prior visit.
    let closed = preview(url, member, 1);
    assert_eq!(closed["available_actions"], json!(["reopen"]));
    let refused = post(
        &format!("{url}{path}/transition/reopen"),
        member,
        json!({
            "base_version":closed["version"],"workflow_revision":graph["revision"]
        }),
    );
    assert_eq!(refused.status(), 409);
    assert_eq!(
        refused.json::<Value>().unwrap()["artifact_gates"][0]["status"],
        "stale"
    );

    let park = |verb: &str, view: &Value| {
        let output = command()
            .env("SHUNT_SERVER", origin)
            .env("SHUNT_API_KEY", owner)
            .args([
                "issue",
                verb,
                "work/ops/2",
                "--base-version",
                &view["version"].to_string(),
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    let ready = preview(url, member, 2);
    assert_eq!(ready["available_actions"], json!(["complete"]));
    let dependent = ready["issue_id"].as_str().unwrap();
    let prerequisite = instance.issue(&["create", "--title", "Unfinished prerequisite"]);
    let prerequisite = prerequisite["issue_id"].as_str().unwrap();
    assert_eq!(
        super::blockers::set(url, reqwest::Method::PUT, dependent, prerequisite, owner),
        204
    );
    let blocked = preview(url, member, 2);
    assert_eq!(blocked["available_actions"], json!([]));
    assert_eq!(take(url, member, 2, &blocked, &[]).status(), 409);
    assert_eq!(
        super::blockers::set(url, reqwest::Method::DELETE, dependent, prerequisite, owner),
        204
    );
    park("park", &preview(url, member, 2));
    let parked = preview(url, member, 2);
    assert_eq!(parked["available_actions"], json!([]));
    assert_eq!(take(url, member, 2, &parked, &[]).status(), 409);
    park("resume", &parked);
    owner_change("archive", json!({"base_revision":1,"archived":true}));
    let archived = preview(url, member, 2);
    assert_eq!(archived["available_actions"], json!([]));
    assert_eq!(
        take(url, member, 2, &archived, &[]).text().unwrap(),
        "project is archived"
    );
    owner_change("archive", json!({"base_revision":2,"archived":false}));
    stop_server(server);
    let audit = Connection::open(instance.database())
        .unwrap()
        .query_row(
            "SELECT actor,run_id,claim_id FROM activity
             WHERE issue_id=? AND kind='issue_transitioned' AND action='complete'",
            [closed["issue_id"].as_str().unwrap()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(audit, ("reviewer".into(), None, None));

    let restored = root.path().join("restored");
    instance.restore_copy(&root.path().join("bundle"), &restored);
    let (_server, instance) = NamedInstance::open(restored, "work", owner.clone());
    let url = &instance.url;
    let owner = &instance.owner;
    assert_eq!(pin(url), second["version_id"]);
    let held = preview(url, owner, 2);
    assert_eq!(held["available_actions"], json!([]));
    assert_eq!(take(url, owner, 2, &held, &[]).status(), 409);
}
