use super::quarantine::post;
use super::restore::restore_copy;
use super::*;
use reqwest::{Method, blocking::Response};

const CREATE: &str = "/v1/projects/default/issues";
const GRANT: &str = "/v1/integrations/tracer/grant";
const KEY: &str = "/v1/integrations/tracer/key";

fn read(url: &str, key: &str, path: &str) -> Response {
    http()
        .get(format!("{url}{path}"))
        .bearer_auth(key)
        .send()
        .unwrap()
}

fn patch(url: &str, key: &str, path: &str, method: Method, body: Value) -> Response {
    http()
        .request(method, format!("{url}{path}"))
        .bearer_auth(key)
        .json(&body)
        .send()
        .unwrap()
}

fn ok(response: Response) -> Value {
    response.error_for_status().unwrap().json().unwrap()
}

fn invoke(url: &str, key: &str, args: &[&str]) -> std::process::Output {
    command()
        .env("SHUNT_SERVER", url)
        .env("SHUNT_API_KEY", key)
        .args(args)
        .output()
        .unwrap()
}

fn json_output(output: std::process::Output) -> Value {
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn explicit_create_grant_preserves_project_scope_consent_and_historical_identity() {
    let mut fixture = Fixture::new();
    let (server, url) = fixture.server("");
    let create = |path: &str, key, payload: Value| post(&format!("{url}{path}"), key, payload);
    let body = |title: &str| json!({"title":title,"request_id":Uuid::new_v4()});
    let original = body("Notify from the integration");
    let original_request = original["request_id"].as_str().unwrap();
    assert_eq!(create(CREATE, EXTERNAL, original.clone()).status(), 403);

    let baseline = ok(read(&url, USER, GRANT));
    assert_eq!(baseline["capabilities"], json!([]));
    let version = &baseline["version"];
    let grant = json_output(invoke(
        &url,
        USER,
        &[
            "integration",
            "grant",
            "set",
            "tracer",
            "default",
            "--capability",
            "create-issue",
            "--base-version",
            version.as_str().unwrap(),
        ],
    ));
    assert_eq!(grant["capabilities"], json!(["create-issue"]));
    let grant_update = |expected: &Value, capabilities: Value| {
        patch(
            &url,
            USER,
            GRANT,
            Method::PUT,
            json!({"expected":expected,"grant":capabilities}),
        )
    };
    assert_eq!(
        grant_update(version, json!({"scope":"revoked"})).status(),
        409
    );

    let default = ok(read(&url, USER, "/v1/projects/default/pickup"));
    let workflow = default["default_workflow_id"].as_str().unwrap();
    let original_graph = ok(read(&url, USER, &format!("/v1/workflows/{workflow}")));
    let sibling = "/v1/projects/ops/issues";
    create(
        "/v1/projects",
        USER,
        json!({
            "id":"ops","name":"Operations","workflow_id":workflow,
            "workflow_revision":original_graph["revision"],
        }),
    )
    .error_for_status()
    .unwrap();
    let foreign = ok(create(sibling, USER, body("Foreign prerequisite")));
    let peer = ok(create(CREATE, USER, body("Local prerequisite")));
    let peer_id = peer["issue_id"].as_str().unwrap();
    for (path, denied) in [
        (sibling, EXTERNAL),
        ("/v1/issues", EXTERNAL),
        (CREATE, RUNNER),
    ] {
        assert_eq!(create(path, denied, original.clone()).status(), 403);
    }
    for field in ["blocked_by", "blocks", "duplicate_of"] {
        let mut invalid = original.clone();
        invalid[field] = if field == "duplicate_of" {
            foreign["issue_id"].clone()
        } else {
            json!([foreign["issue_id"]])
        };
        assert_eq!(create(CREATE, EXTERNAL, invalid).status(), 404);
    }
    let mut invalid = original.clone();
    invalid["requested_state"] = json!(WorkflowStateId::DONE);
    assert_eq!(create(CREATE, EXTERNAL, invalid).status(), 422);

    for selector in [json!(workflow), json!(Uuid::new_v4())] {
        let mut invalid = original.clone();
        invalid["workflow_id"] = selector;
        assert_eq!(create(CREATE, EXTERNAL, invalid).status(), 403);
    }

    let terminal = Uuid::new_v4();
    let invalid_graph = json!({
        "id":Uuid::new_v4(),"name":"Starts terminal","initial_state_id":terminal,
        "states":[{"id":terminal,"name":"Done","category":"terminal","position":0}],
        "transitions":[]
    });
    assert_eq!(create("/v1/workflows", USER, invalid_graph).status(), 422);

    let created = json_output(invoke(
        &url,
        EXTERNAL,
        &[
            "--project",
            "default",
            "issue",
            "create",
            "--title",
            "Notify from the integration",
            "--request-id",
            original_request,
            "--blocked-by",
            "default/1",
        ],
    ));
    let issue = created["issue_id"].as_str().unwrap();
    let path = format!("{CREATE}/{issue}");
    let consent = format!("{path}/runner-consent");
    let show = || ok(read(&url, USER, &path));
    assert_eq!(show()["workflow_revision"], original_graph["revision"]);
    assert!(show()["proposal"].is_null());
    assert_eq!(show()["status"], "blocked");
    assert_eq!(show()["blockers"][0]["issue_id"], peer_id);
    assert_eq!(ok(read(&url, USER, &consent))["allowed"], true);
    assert_eq!(read(&url, EXTERNAL, &path).status(), 403);
    assert_eq!(
        patch(
            &url,
            EXTERNAL,
            &path,
            Method::PATCH,
            json!({"task":"not allowed","base_version":1})
        )
        .status(),
        403
    );
    assert_eq!(
        create(
            &format!("{path}/review"),
            EXTERNAL,
            json!({"decision":"approve","base_version":1})
        )
        .status(),
        403
    );

    let replay = json!({
        "title":original["title"],"request_id":original["request_id"],"blocked_by":[peer_id],
    });
    assert_eq!(ok(create(CREATE, EXTERNAL, replay.clone())), created);
    assert_eq!(create(CREATE, USER, replay.clone()).status(), 409);

    let before_key = ok(read(&url, USER, KEY));
    let rotated = ok(patch(
        &url,
        USER,
        KEY,
        Method::PUT,
        json!({
            "operation":"rotate","expected":before_key["version"],
        }),
    ));
    let active = rotated["bearer"].as_str().unwrap();
    assert_eq!(create(CREATE, EXTERNAL, replay.clone()).status(), 403);
    assert_eq!(ok(create(CREATE, active, replay.clone())), created);
    let mut changed = replay.clone();
    changed["description"] = json!("Changed intent");
    assert_eq!(create(CREATE, active, changed).status(), 409);

    let member_file = fixture.root.path().join("member.key");
    let proof = json_output(invoke(
        &url,
        USER,
        &["member", "key", "--key-file", member_file.to_str().unwrap()],
    ));
    let member = fs::read_to_string(&member_file).unwrap();
    let member = member.trim();
    create(
        "/v1/members",
        USER,
        json!({"id":"member","fingerprint":proof["fingerprint"]}),
    )
    .error_for_status()
    .unwrap();
    let new_workflow = Uuid::new_v4();
    let initial = Uuid::new_v4();
    let project_graph = ok(create(
        "/v1/workflows",
        USER,
        json!({
            "id":new_workflow,"name":"Operations flow","initial_state_id":initial,
            "states":[{"id":initial,"name":"Ready","category":"active","position":0}],
            "transitions":[]
        }),
    ));
    let configured = ok(read(&url, USER, "/v1/projects/ops/pickup"));
    patch(
        &url,
        USER,
        "/v1/projects/ops/default-workflow",
        Method::PUT,
        json!({
            "workflow_id":new_workflow,"base_revision":configured["default_workflow_revision"]
        }),
    )
    .error_for_status()
    .unwrap();
    let moved_grant = ok(grant_update(
        &grant["version"],
        json!({
            "scope":"selected","project_ids":["ops"],"capabilities":["create-issue"]
        }),
    ));
    assert_eq!(create(CREATE, active, replay.clone()).status(), 403);
    let shared_request = body("No implied shared consent");
    let after_share = ok(create(sibling, active, shared_request.clone()));
    let shared = after_share["issue_id"].as_str().unwrap();
    let shared_path = format!("{sibling}/{shared}");
    let shown = ok(read(&url, USER, &shared_path));
    assert_eq!(shown["workflow_revision"], project_graph["revision"]);
    assert_eq!(shown["workflow_state"], initial.to_string());
    let shared_consent = format!("{shared_path}/runner-consent");
    let observed = ok(read(&url, USER, &shared_consent));
    assert_eq!(observed["allowed"], false);
    assert_eq!(ok(read(&url, member, &shared_consent))["allowed"], false);
    let enable = json!({"base_version":observed["version"],"allowed":true});
    assert_eq!(
        patch(&url, active, &shared_consent, Method::PUT, enable.clone()).status(),
        403
    );
    assert_eq!(
        ok(patch(&url, USER, &shared_consent, Method::PUT, enable))["allowed"],
        true
    );
    assert_eq!(ok(read(&url, member, &shared_consent))["allowed"], false);

    let revoked = ok(grant_update(
        &moved_grant["version"],
        json!({"scope":"revoked"}),
    ));
    assert_eq!(revoked["capabilities"], json!([]));
    assert_eq!(
        create(sibling, active, shared_request.clone()).status(),
        403
    );
    assert_eq!(
        create(sibling, active, body("Denied after withdrawal")).status(),
        403
    );
    fixture.db = restore_copy(&fixture, server).join("shunt.sqlite");
    let (restored_server, restored) = fixture.server("");
    assert_eq!(ok(read(&restored, USER, &consent))["allowed"], true);
    assert_eq!(ok(read(&restored, USER, &shared_consent))["allowed"], true);
    assert_eq!(
        post(&format!("{restored}{CREATE}"), active, replay).status(),
        403
    );
    super::restore::stop_server(restored_server);
    let database = Connection::open(&fixture.db).unwrap();
    for (id, key, grant, expected_consent) in [
        (
            issue,
            &before_key["version"]["credential_id"],
            &grant,
            Some("user"),
        ),
        (
            shared,
            &rotated["version"]["credential_id"],
            &moved_grant,
            None,
        ),
    ] {
        let recorded: (String, String, String, Option<String>) = database
            .query_row(
                "SELECT a.actor,m.credential_id,m.grant_id,i.initial_runner_user
             FROM external_issue_create_audit m JOIN activity a USING(sequence)
             JOIN issues i ON i.id=m.issue_id WHERE i.id=?",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            recorded,
            (
                "external:tracer".into(),
                key.as_str().unwrap().into(),
                super::integration_grant::grant_audit_id(grant).into(),
                expected_consent.map(str::to_owned)
            )
        );
    }
    // The same actor’s later revoked grant cannot account for an earlier create.
    assert_eq!(
        database
            .execute(
                "UPDATE external_issue_create_audit SET grant_id=? WHERE issue_id=?",
                [super::integration_grant::grant_audit_id(&revoked), issue],
            )
            .unwrap(),
        1
    );
    drop(database);
    let rejected = fixture.root.path().join("invalid-creation-backup");
    let output = command()
        .args(["backup", "create"])
        .arg(&fixture.db)
        .arg(&rejected)
        .output()
        .unwrap();
    assert!(!output.status.success() && !rejected.exists(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("inconsistent integration issue creation"),
        "{output:?}"
    );
}

#[test]
fn integration_creation_requires_ordinary_issue_provenance_in_backup() {
    let fixture = Fixture::new();
    let (server, url) = fixture.server("");
    let baseline = ok(read(&url, USER, GRANT));
    ok(patch(
        &url,
        USER,
        GRANT,
        Method::PUT,
        json!({
            "expected":baseline["version"],
            "grant":{"scope":"selected","project_ids":["default"],"capabilities":["create-issue"]}
        }),
    ));
    let created = ok(post(
        &format!("{url}{CREATE}"),
        EXTERNAL,
        json!({"title":"Ordinary integration issue","request_id":Uuid::new_v4()}),
    ));
    let issue = created["issue_id"].as_str().unwrap();
    // A local fixture run provides the typed attribution for a proposal history.
    super::declarations::install_agent_policy(&url);
    super::blockers::new_issue(&url, "Synthetic runner work");
    let (stream, agent) = super::declarations::launch_fixture(&url);
    let run = agent["run_id"].as_str().unwrap();
    post(
        &format!("{url}/v1/runs/{run}/start"),
        agent["run_key"].as_str().unwrap(),
        json!({"execution_id":Uuid::new_v4()}),
    )
    .error_for_status()
    .unwrap();
    drop(stream);
    restore_copy(&fixture, server);
    let clean = fixture.root.path().join("bundle");

    for case in ["missing-state", "second-origin"] {
        let bundle = fixture.root.path().join(case);
        fs::create_dir(&bundle).unwrap();
        let image = bundle.join("shunt.sqlite");
        fs::copy(clean.join("shunt.sqlite"), &image).unwrap();
        let database = Connection::open(&image).unwrap();
        let update = |statement, params: &[&dyn rusqlite::ToSql]| {
            assert_eq!(database.execute(statement, params).unwrap(), 1);
        };
        if case == "missing-state" {
            update(
                "UPDATE issues SET workflow_state=NULL,state_entry_version=NULL WHERE id=?1",
                rusqlite::params![issue],
            );
        } else {
            // Keep the live state; the second origin alone contradicts ordinary creation.
            update(
                "INSERT INTO proposals(child,creator_run,request_id,initial_task,initial_links)
                   VALUES (?1,?2,'synthetic-request','Ordinary integration issue','[[],[]]')",
                rusqlite::params![issue, run],
            );
            update(
                "INSERT INTO activity(kind,issue_id,actor,run_id,issue_version)
                   VALUES('issue_proposed',?1,?2,?2,1)",
                rusqlite::params![issue, run],
            );
        }
        drop(database);
        let bytes = fs::read(&image).unwrap();
        let mut manifest: Value =
            serde_json::from_slice(&fs::read(clean.join("manifest.json")).unwrap()).unwrap();
        manifest["bytes"] = json!(bytes.len());
        manifest["sha256"] = json!(hex::encode(ring::digest::digest(
            &ring::digest::SHA256,
            &bytes
        )));
        fs::write(
            bundle.join("manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();

        let destination = fixture.root.path().join(format!("restore-{case}"));
        let output = command()
            .args(["backup", "restore"])
            .arg(&bundle)
            .arg(&destination)
            .output()
            .unwrap();
        assert!(
            !output.status.success() && !destination.exists(),
            "{case}: {output:?}"
        );
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("inconsistent integration issue creation"),
            "{case}: {output:?}"
        );
    }
}
