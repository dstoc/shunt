use super::activity::queue_definition;
use super::deployment::{NamedInstance, success};
use super::integration_key::{grant_actor_projects_with, register_actor_with};
use super::named_backup::Snapshot;
use super::quarantine::post;
use super::restore::stop_server;
use super::*;
use anyhow::Result;

fn comment_path(instance: &NamedInstance, project: &str, issue: &str) -> String {
    format!(
        "{}/v1/projects/{project}/issues/{issue}/comments",
        instance.url
    )
}

fn register(instance: &NamedInstance, actor: &str, path: &Path) -> (Value, String) {
    register_actor_with(
        instance.instance_cli(),
        &instance.url,
        &instance.owner,
        actor,
        path,
    )
}

fn rotate(instance: &NamedInstance, actor: &str, expected: &Value) -> Value {
    http()
        .put(format!("{}/v1/integrations/{actor}/key", instance.url))
        .bearer_auth(&instance.owner)
        .json(&json!({"operation":"rotate","expected":expected}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap()
}

fn observation(instance: &NamedInstance, key: &str, project: &str) -> Value {
    let path = format!(
        "{}/v1/integration/projects/{project}/issues/1/workflow",
        instance.url
    );
    let mut view = Value::Null;
    wait_until(|| {
        let response = http().get(&path).bearer_auth(key).send().unwrap();
        if response.status() == 403 {
            return false;
        }
        view = response.error_for_status().unwrap().json().unwrap();
        true
    });
    view
}

const CI: &str = r#"package shunt.routing
destination := {"kind":"external_actor","actor":"ci"}
"#;
const QA: &str = r#"package shunt.routing
destination := {"kind":"external_actor","actor":"qa"}
"#;
const ANY: &str = r#"package shunt.routing
destination := {"kind":"any_actor"}
"#;

#[test]
fn routed_integration_comments_require_current_authority_even_on_retry() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let workflow = instance.install_default_workflow(queue_definition());
    let mut peer = String::new();
    for project in ["ops", "peer"] {
        post(
            &format!("{}/v1/projects", instance.url),
            &instance.owner,
            json!({"id":project,"name":project,"workflow_id":workflow["id"],
                   "workflow_revision":workflow["revision"]}),
        )
        .error_for_status()
        .unwrap();
        let qualified = success(instance.cli().args([
            "--project",
            &format!("work/{project}"),
            "issue",
            "create",
            "--title",
            "Sibling issue",
        ]));
        if project == "peer" {
            peer = qualified["issue_id"].as_str().unwrap().to_owned();
        }
    }
    let (key_view, ci) = register(&instance, "ci", &root.path().join("ci.key"));
    let (_, qa) = register(&instance, "qa", &root.path().join("qa.key"));
    for actor in ["ci", "qa"] {
        grant_actor_projects_with(&instance.url, &instance.owner, actor, &["ops"]);
    }
    instance.set_policy(1, CI);
    let before = observation(&instance, &ci, "ops");
    let path = comment_path(&instance, "ops", "1");
    let peer_path = comment_path(&instance, "peer", "1");
    let request = Uuid::new_v4().to_string();
    let note = "Started checking the proposed change.";
    let base = before["version"].as_i64().unwrap();
    let draft = json!({"request_id":request,"body":note});
    for (target, key) in [
        (path.clone(), qa.as_str()),
        (path.clone(), "sk-she-unregistered"),
        (peer_path.clone(), ci.as_str()),
        (comment_path(&instance, "ops", &peer), ci.as_str()),
        (comment_path(&instance, "ops", "999"), ci.as_str()),
    ] {
        assert_eq!(post(&target, key, draft.clone()).status(), 403);
    }

    let receipt = success(instance.cli().env("SHUNT_API_KEY", &ci).args([
        "issue",
        "comment",
        "work/ops/1",
        "--request-id",
        &request,
        "--body",
        note,
    ]));
    assert_eq!(receipt["issue_version"], base + 1);
    let retry = |key| post(&path, key, draft.clone());
    let read = |key: &str| http().get(&path).bearer_auth(key).send().unwrap();
    assert_eq!(retry(&ci).json::<Value>().unwrap(), receipt);
    assert_eq!(
        post(
            &path,
            &ci,
            json!({"request_id":request,"blind":true,"body":note})
        )
        .json::<Value>()
        .unwrap(),
        receipt
    );
    assert_eq!(
        post(
            &path,
            &ci,
            json!({"request_id":request,"base_version":base,"body":note})
        )
        .status(),
        409
    );

    let current = observation(&instance, &ci, "ops");
    assert_eq!(current["route_decision"], before["route_decision"]);
    assert_eq!(current["version"], receipt["issue_version"]);
    let stale = post(
        &path,
        &ci,
        json!({"request_id":Uuid::new_v4(),"base_version":base,"body":"stale"}),
    );
    assert_eq!(stale.status(), 409);
    assert!(
        stale
            .text()
            .unwrap()
            .contains("GET /v1/integration/projects/ops/issues/1/workflow")
    );
    let nonbase = |body| json!({"request_id":Uuid::new_v4(),"blind":true,"body":body});
    assert_eq!(post(&path, &ci, nonbase("   ")).status(), 422);
    let current =
        success(
            instance
                .cli()
                .env("SHUNT_API_KEY", &ci)
                .args(["issue", "comments", "work/ops/1"]),
        );
    assert_eq!(current["items"][0]["body"], note);
    assert!(current["items"][0].get("sequence").is_none());
    let edit = format!("{path}/{}", base + 1);
    assert_eq!(
        http()
            .get(format!("{edit}/history"))
            .bearer_auth(&ci)
            .send()
            .unwrap()
            .status(),
        403
    );
    for key in [&ci, &instance.owner] {
        assert_eq!(
            http()
                .patch(&edit)
                .bearer_auth(key)
                .json(&json!({"request_id":Uuid::new_v4(),"base_revision":1,"body":"replacement"}))
                .send()
                .unwrap()
                .status(),
            403
        );
    }
    let page = read(&instance.owner).json::<Value>().unwrap();
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    assert_eq!(page["items"][0]["body"], note);

    // A replacement preserving access and then a key rotation keep the retry identity.
    grant_actor_projects_with(&instance.url, &instance.owner, "ci", &["ops", "peer"]);
    assert_eq!(retry(&ci).json::<Value>().unwrap(), receipt);
    let rotated = rotate(&instance, "ci", &key_view["version"]);
    let new_ci = rotated["bearer"].as_str().unwrap();
    assert_eq!(retry(&ci).status(), 403);
    assert_eq!(retry(new_ci).json::<Value>().unwrap(), receipt);

    // Route away without bumping the issue version. Current authority, not the receipt,
    // determines whether a retry can succeed.
    instance.set_policy(2, QA);
    assert_eq!(observation(&instance, &qa, "ops")["version"], base + 1);
    assert_eq!(read(new_ci).status(), 403);
    assert_eq!(retry(new_ci).status(), 403);
    assert_eq!(retry(&qa).status(), 409);

    instance.set_policy(3, ANY);
    observation(&instance, new_ci, "ops");
    observation(&instance, new_ci, "peer");
    assert_eq!(post(&peer_path, new_ci, draft.clone()).status(), 409);
    assert_eq!(
        post(&path, new_ci, nonbase("Wildcard route."))
            .json::<Value>()
            .unwrap()["issue_version"],
        base + 2
    );
    grant_actor_projects_with(&instance.url, &instance.owner, "ci", &["peer"]);
    assert_eq!(read(new_ci).status(), 403);
    assert_eq!(retry(new_ci).status(), 403);
    assert_eq!(
        instance.issue(&["comments", "work/peer/1"])["items"],
        json!([])
    );

    assert_eq!(
        read(&instance.owner).json::<Value>().unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    // Inspect the durable audit after shutdown, not alongside the routing scan.
    stop_server(server);
    let db = Connection::open(instance.database()).unwrap();
    let audit: (String, String, String, String, i64) = db
        .query_row(
            "SELECT a.actor,a.route_actor,a.route_project_id,a.external_credential_id,g.generation
         FROM activity a JOIN external_project_grants g ON g.grant_id=a.route_grant_id
         JOIN actor_route_activity ar ON (ar.sequence,ar.issue_id,ar.grant_id,ar.project_id)
             =(a.sequence,a.issue_id,g.grant_id,a.route_project_id)
         WHERE a.sequence=? AND a.kind='comment_added' AND ar.related=0",
            [receipt["sequence"].as_i64().unwrap()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        audit,
        (
            "external:ci".into(),
            "ci".into(),
            "ops".into(),
            key_view["credential_id"].as_str().unwrap().into(),
            1
        )
    );
}

#[test]
fn offline_commands_verify_routed_integration_comments_and_fence_prior_receipts() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let (key_view, ci) = register(&instance, "ci", &root.path().join("ci.key"));
    grant_actor_projects_with(&instance.url, &instance.owner, "ci", &["default"]);
    instance.install_default_workflow(queue_definition());
    instance.issue(&["create", "--title", "Verify comment attribution"]);
    instance.set_policy(1, CI);
    observation(&instance, &ci, "default");
    let request = Uuid::new_v4().to_string();
    let args = [
        "issue",
        "comment",
        "work/default/1",
        "--request-id",
        &request,
        "--body",
        "Preserve this observation",
    ];
    let original = success(instance.cli().env("SHUNT_API_KEY", &ci).args(args));
    let rotated = rotate(&instance, "ci", &key_view["version"]);
    let replacement = rotated["bearer"].as_str().unwrap();
    assert_eq!(
        success(instance.cli().env("SHUNT_API_KEY", replacement).args(args)),
        original
    );
    let later = success(instance.cli().env("SHUNT_API_KEY", replacement).args([
        "issue",
        "comment",
        "work/default/1",
        "--body",
        "After key rotation",
    ]));
    let original_sequence = original["sequence"].as_i64().unwrap();
    let later_sequence = later["sequence"].as_i64().unwrap();
    let original_credential = key_view["credential_id"].as_str().unwrap();
    let replacement_credential = rotated["credential_id"].as_str().unwrap();
    assert_ne!(original_credential, replacement_credential);
    stop_server(server);
    let snapshot = Snapshot::new(root.path(), &instance)?;
    let restored_root = root.path().join("restored");
    let restored_image = snapshot.verify_and_restore(&restored_root);
    {
        let db = Connection::open(restored_image)?;
        for (sequence, credential) in [
            (original_sequence, original_credential),
            (later_sequence, replacement_credential),
        ] {
            let recorded: String = db.query_row(
                "SELECT external_credential_id FROM activity WHERE sequence=? AND kind='comment_added'",
                [sequence],
                |row| row.get(0),
            )?;
            assert_eq!(recorded, credential);
        }
    }
    let rejected = root.path().join("rejected");
    for sql in [
        "UPDATE activity SET route_actor='other' WHERE sequence=?",
        "DELETE FROM actor_route_activity WHERE sequence=?",
    ] {
        snapshot.reject_with(
            sql,
            [original_sequence],
            "inconsistent comment activity",
            &rejected,
        )?;
    }
    // Same actor, route, grant, and a valid checksum are not enough. Reject
    // both a key not yet issued and a key already retired at the write.
    for (sequence, wrong_credential) in [
        (original_sequence, replacement_credential),
        (later_sequence, original_credential),
    ] {
        snapshot.reject_with(
            "UPDATE activity SET external_credential_id=?1 WHERE sequence=?2",
            rusqlite::params![wrong_credential, sequence],
            "invalid integration credential history",
            &rejected,
        )?;
    }

    let (_restored_server, restored) = NamedInstance::open(restored_root, "work", instance.owner);
    let status = success(restored.instance_cli().args(["restore", "status"]));
    let path = comment_path(&restored, "default", "1");
    let body = json!({"request_id":request,"blind":true,"body":"Preserve this observation"});
    assert_eq!(post(&path, &ci, body.clone()).status(), 403);
    success(restored.instance_cli().args([
        "restore",
        "activate",
        status["restore_id"].as_str().unwrap(),
        "--original-fenced",
    ]));
    let (_, fresh) = register(&restored, "ci", &root.path().join("restored-ci.key"));
    grant_actor_projects_with(&restored.url, &restored.owner, "ci", &["default"]);
    observation(&restored, &fresh, "default");
    assert_eq!(post(&path, &fresh, body).status(), 409);
    assert_eq!(
        restored.issue(&["show", "1"])["version"],
        later["issue_version"]
    );
    let next = success(restored.cli().env("SHUNT_API_KEY", &fresh).args([
        "issue",
        "comment",
        "work/default/1",
        "--body",
        "New restore epoch",
    ]));
    assert_eq!(
        next["issue_version"],
        later["issue_version"].as_i64().unwrap() + 1
    );
    Ok(())
}

#[test]
fn edit_issue_grant_allows_unrouted_and_terminal_appends_but_not_revisions() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let workflow = instance.install_default_workflow(queue_definition());
    let terminal = workflow["states"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["category"] == "terminal")
        .unwrap()["id"]
        .as_str()
        .unwrap();
    for title in ["Unrouted", "Terminal"] {
        instance.issue(&["create", "--title", title]);
    }
    let moved = instance
        .cli()
        .args([
            "issue",
            "move",
            "work/default/2",
            "--state",
            terminal,
            "--base-version",
            "1",
        ])
        .output()?;
    assert!(moved.status.success(), "{moved:?}");
    let (_, key) = register(&instance, "editor", &root.path().join("editor.key"));
    instance.set_policy(1, QA);
    let grant = |caps: &[&str]| {
        let url = format!("{}/v1/integrations/editor/grant", instance.url);
        let before: Value = http()
            .get(&url)
            .bearer_auth(&instance.owner)
            .send()?
            .error_for_status()?
            .json()?;
        http().put(url).bearer_auth(&instance.owner).json(&json!({
            "expected":before["version"],"grant":{"scope":"selected","project_ids":["default"],"capabilities":caps}
        })).send()?.error_for_status()?;
        anyhow::Ok(())
    };
    grant(&["edit-labels", "edit-issue-relations"])?;
    let denied = json!({"request_id":Uuid::new_v4(),"body":"No route to this integration"});
    assert_eq!(
        post(&comment_path(&instance, "default", "1"), &key, denied).status(),
        403
    );

    grant(&["edit-issue"])?;
    let request = Uuid::new_v4().to_string();
    let path = comment_path(&instance, "default", "2");
    let draft = json!({"request_id":request,"body":"Postmortem on a closed issue"});
    assert_eq!(
        post(
            &comment_path(&instance, "default", "1"),
            &key,
            json!({"request_id":Uuid::new_v4(),"body":"Not routed here either"})
        )
        .status(),
        200
    );
    let command = instance
        .cli()
        .env("SHUNT_API_KEY", &key)
        .args([
            "issue",
            "comment",
            "work/default/2",
            "--request-id",
            &request,
            "--body",
            "Postmortem on a closed issue",
        ])
        .output()?;
    assert!(command.status.success(), "{command:?}");
    let receipt: Value = serde_json::from_slice(&command.stdout)?;
    assert_eq!(receipt["issue_version"], 3);
    assert_eq!(post(&path, &key, draft.clone()).json::<Value>()?, receipt);
    assert_eq!(
        post(
            &path,
            &key,
            json!({
                "request_id":Uuid::new_v4(),"body":"Stale","base_version":2
            })
        )
        .status(),
        409
    );
    assert_eq!(
        http()
            .patch(format!("{path}/3"))
            .bearer_auth(&key)
            .json(&json!({"request_id":Uuid::new_v4(),"base_revision":1,"body":"Denied"}))
            .send()?
            .status(),
        403
    );

    grant(&["edit-labels"])?;
    assert_eq!(post(&path, &key, draft).status(), 403);
    stop_server(server);
    let snapshot = Snapshot::new(root.path(), &instance)?;
    let restored = snapshot.verify_and_restore(&root.path().join("restored"));
    let audit = Connection::open_with_flags(restored, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    assert_eq!(
        audit.query_row(
            "SELECT count(*) FROM external_issue_metadata_audit m JOIN activity a USING(sequence)
         JOIN external_project_grants g USING(grant_id)
         WHERE a.kind='comment_added' AND a.route_grant_id IS NULL AND g.edit_issue=1",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        2
    );
    snapshot.reject_with(
        "DELETE FROM external_issue_metadata_audit WHERE sequence=(SELECT max(sequence) FROM external_issue_metadata_audit)",
        [], "invalid integration issue metadata audit", &root.path().join("missing-witness")
    )?;
    Ok(())
}
