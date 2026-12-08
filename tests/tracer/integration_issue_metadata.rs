use super::deployment::{NamedInstance, maintenance, success};
use super::integration_key::register_actor_with;
use super::named_backup::Snapshot;
use super::quarantine::post;
use super::restore::stop_server;
use super::*;
use reqwest::{Method, blocking::Response};

fn request(
    instance: &NamedInstance,
    key: &str,
    method: Method,
    path: &str,
    body: Value,
) -> Response {
    let request = http()
        .request(method, format!("{}{path}", instance.url))
        .bearer_auth(key);
    if body.is_null() {
        request.send().unwrap()
    } else {
        request.json(&body).send().unwrap()
    }
}

fn grant(instance: &NamedInstance, capabilities: &[&str]) -> Value {
    let path = "/v1/integrations/editor/grant";
    let before: Value = request(instance, &instance.owner, Method::GET, path, Value::Null)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let desired = if capabilities.is_empty() {
        json!({"scope":"revoked"})
    } else {
        json!({"scope":"selected","project_ids":["default"],"capabilities":capabilities})
    };
    request(
        instance,
        &instance.owner,
        Method::PUT,
        path,
        json!({"expected":before["version"],"grant":desired}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap()
}

fn label(base: i64, operation: &str, label: &str) -> Value {
    json!({"base_version":base,"operation":operation,"label":label})
}

#[test]
fn scoped_integration_metadata_edits_preserve_versions_routes_and_audit() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let workflow = Uuid::new_v4();
    let state = Uuid::new_v4();
    let done = Uuid::new_v4();
    let definition = instance.install_default_workflow(json!({
        "id":workflow,"name":"Review","initial_state_id":state,
        "states":[
            {"id":state,"name":"Check","position":0,"category":"active"},
            {"id":done,"name":"Done","position":1,"category":"terminal"}],
        "transitions":[{
            "id":Uuid::new_v4(),"action":"complete","source_state_id":state,
            "destination_state_id":done,"actors":[{"kind":"user"}],"requirements":[]}]
    }));
    post(
        &format!("{}/v1/projects", instance.url),
        &instance.owner,
        json!({"id":"sibling","name":"Sibling","workflow_id":workflow,
            "workflow_revision":definition["revision"]}),
    )
    .error_for_status()?;
    let issue = instance.issue(&[
        "create",
        "--title",
        "Original title",
        "--description",
        "Preserved description",
    ])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let sibling = success(instance.cli().args([
        "--project",
        "work/sibling",
        "issue",
        "create",
        "--title",
        "Sibling title",
    ]))["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        instance.issue(&["label", "add", "1", "owner-label", "--base-version", "1"]),
        json!({"labels":["owner-label"],"version":2})
    );

    let (key_view, key) = register_actor_with(
        instance.instance_cli(),
        &instance.url,
        &instance.owner,
        "editor",
        &root.path().join("editor.key"),
    );
    let scoped = "/v1/projects/default/issues/1";
    let labels = format!("{scoped}/labels");
    let edit = |key: &str, path: &str, base: i64| {
        request(
            &instance,
            key,
            Method::PATCH,
            path,
            json!({"base_version":base,"task":"Disallowed title"}),
        )
    };
    let change = |key: &str, path: &str, body| request(&instance, key, Method::PATCH, path, body);
    let actions = || {
        request(
            &instance,
            &instance.owner,
            Method::GET,
            &format!("{scoped}/workflow"),
            Value::Null,
        )
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .unwrap()["available_actions"]
            .clone()
    };
    let cli = |actor: &str| {
        let mut command = instance.cli();
        command.env("SHUNT_API_KEY", actor);
        command
    };
    assert_eq!(
        grant(&instance, &["edit-issue"])["capabilities"],
        json!(["edit-issue"])
    );
    assert_eq!(
        change(&key, &labels, label(2, "add", "manual-check")).status(),
        403
    );
    assert_eq!(edit(&key, "/v1/projects/sibling/issues/1", 1).status(), 403);
    assert_eq!(
        edit(&key, &format!("/v1/projects/default/issues/{sibling}"), 1).status(),
        404
    );
    assert_eq!(edit(&key, &format!("/v1/issues/{issue}"), 2).status(), 403);
    assert_eq!(edit(&key, scoped, 1).status(), 409);
    let edited = cli(&key)
        .args([
            "issue",
            "edit",
            "work/default/1",
            "--task",
            "Edited title",
            "--base-version",
            "2",
        ])
        .output()?;
    assert!(
        edited.status.success() && edited.stdout.is_empty(),
        "{edited:?}"
    );
    let shown = instance.issue(&["show", "1"]);
    assert_eq!(shown["title"], "Edited title");
    assert_eq!(shown["description"], "Preserved description");
    assert_eq!(shown["version"], 3);

    assert_eq!(
        grant(&instance, &["edit-labels"])["capabilities"],
        json!(["edit-labels"])
    );
    assert_eq!(edit(&key, scoped, 3).status(), 403);
    for path in [scoped, labels.as_str()] {
        assert_eq!(
            request(&instance, &key, Method::GET, path, Value::Null).status(),
            403
        );
    }
    assert_eq!(
        change(
            &key,
            "/v1/projects/sibling/issues/1/labels",
            label(1, "add", "manual-check")
        )
        .status(),
        403
    );
    assert_eq!(
        change(
            &key,
            &format!("/v1/projects/default/issues/{sibling}/labels"),
            label(1, "add", "manual-check")
        )
        .status(),
        404
    );
    assert_eq!(
        change(&key, &labels, label(2, "add", "manual-check")).status(),
        409
    );
    instance.set_policy(1, r#"package shunt.routing
manual_check if "manual-check" in input.issue.labels
destination := {"kind":"any_user"} if manual_check
destination := {"kind":"agent","pairs":[{"model":"local-command","effort":"fixed"}]} if not manual_check"#);
    assert_eq!(actions(), json!([]));
    let update_label = |actor: &str, operation, base| {
        success(cli(actor).args([
            "issue",
            "label",
            operation,
            "work/default/1",
            "manual-check",
            "--base-version",
            base,
        ]))
    };
    assert_eq!(
        update_label(&key, "add", "3"),
        json!({"version":4,"changed":true})
    );
    assert_eq!(
        update_label(&key, "add", "4"),
        json!({"version":4,"changed":false})
    );
    assert_eq!(actions(), json!(["complete"]));

    let rotated: Value = request(
        &instance,
        &instance.owner,
        Method::PUT,
        "/v1/integrations/editor/key",
        json!({"expected":key_view["version"],"operation":"rotate"}),
    )
    .error_for_status()?
    .json()?;
    let current = rotated["bearer"].as_str().unwrap();
    assert_eq!(
        change(&key, &labels, label(4, "remove", "manual-check")).status(),
        403
    );
    assert_eq!(
        update_label(current, "remove", "4"),
        json!({"version":5,"changed":true})
    );
    assert_eq!(actions(), json!([]));
    assert_eq!(
        instance.issue(&["label", "list", "1"]),
        json!({"labels":["owner-label"],"version":5})
    );
    assert_eq!(
        update_label(current, "remove", "5"),
        json!({"version":5,"changed":false})
    );

    grant(&instance, &["edit-issue", "edit-labels"]);
    for (resource, body) in [
        ("pickup", json!({"base_revision":1,"paused":true})),
        ("archive", json!({"base_revision":1,"archived":true})),
    ] {
        request(
            &instance,
            &instance.owner,
            Method::PUT,
            &format!("/v1/projects/default/{resource}"),
            body,
        )
        .error_for_status()?;
    }
    assert_eq!(edit(current, scoped, 5).status(), 409);
    assert_eq!(
        change(current, &labels, label(5, "add", "manual-check")).status(),
        409
    );
    grant(&instance, &[]);
    assert_eq!(edit(current, scoped, 5).status(), 403);
    assert_eq!(
        change(current, &labels, label(5, "add", "manual-check")).status(),
        403
    );

    stop_server(server);
    let snapshot = Snapshot::new(root.path(), &instance)?;
    let restored = snapshot.verify_and_restore(&root.path().join("restored"));
    let db = Connection::open_with_flags(restored, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let report = db
        .prepare(
            "SELECT a.kind,a.actor,a.issue_version,h.generation,g.generation
         FROM external_issue_metadata_audit m JOIN activity a USING(sequence)
         JOIN integration_key_history h ON h.credential_id=a.external_credential_id
         JOIN external_project_grants g ON g.grant_id=m.grant_id
         WHERE a.issue_id=? ORDER BY a.sequence",
        )?
        .query_map([&issue], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    assert_eq!(
        report,
        [
            ("issue_edited".into(), "external:editor".into(), 3, 1, 1),
            (
                "issue_labels_added".into(),
                "external:editor".into(),
                4,
                1,
                2
            ),
            (
                "issue_labels_removed".into(),
                "external:editor".into(),
                5,
                2,
                2
            ),
        ]
    );
    drop(db);
    for (case, sql, error) in [
        ("missing-audit",
            "DELETE FROM external_issue_metadata_audit WHERE sequence=(SELECT min(sequence) FROM external_issue_metadata_audit)",
            "invalid integration issue metadata audit"),
        ("wrong-actor",
            "UPDATE activity SET actor='user'
             WHERE sequence=(SELECT min(sequence) FROM external_issue_metadata_audit)",
            "invalid integration issue metadata audit"),
        ("wrong-capability",
            "UPDATE external_project_grants SET edit_issue=0 WHERE generation=1",
            "invalid integration issue metadata audit"),
        ("future-grant",
            "UPDATE external_issue_metadata_audit SET grant_id=(SELECT grant_id FROM external_project_grants WHERE generation=3)
             WHERE sequence=(SELECT min(sequence) FROM external_issue_metadata_audit)",
            "invalid integration issue metadata audit"),
        ("rotated-credential",
            "UPDATE activity SET external_credential_id=(SELECT credential_id FROM integration_key_history WHERE generation=2)
             WHERE sequence=(SELECT min(sequence) FROM external_issue_metadata_audit)",
            "invalid integration credential history"),
    ] {
        snapshot.reject_with(sql, [], error, &root.path().join(case))?;
    }
    Ok(())
}

#[test]
fn an_integration_metadata_grant_cannot_cross_instances() {
    let root = tempfile::tempdir().unwrap();
    let (server, work) = NamedInstance::start(root.path(), "work");
    let (_, key) = register_actor_with(
        work.instance_cli(),
        &work.url,
        &work.owner,
        "editor",
        &root.path().join("editor.key"),
    );
    grant(&work, &["edit-issue", "edit-labels"]);
    stop_server(server);
    let result = maintenance("create")
        .arg("--deployment")
        .arg(root.path().join("deployment"))
        .args(["lab", "--owner", "alice"])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let (_server, work) = work.reopen();
    let issue = success(work.cli().args([
        "--project",
        "lab/default",
        "issue",
        "create",
        "--title",
        "Lab title",
    ]));
    let path = format!(
        "{}/instances/lab/v1/projects/default/issues/{}",
        work.origin,
        issue["issue_id"].as_str().unwrap()
    );
    for (tail, body) in [
        ("", json!({"base_version":1,"task":"Denied"})),
        ("/labels", label(1, "add", "denied")),
    ] {
        assert_eq!(
            http()
                .patch(format!("{path}{tail}"))
                .bearer_auth(&key)
                .json(&body)
                .send()
                .unwrap()
                .status(),
            403
        );
    }
    let visible: Value = http()
        .get(&path)
        .bearer_auth(&work.owner)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(visible["title"], "Lab title");
    assert_eq!(visible["version"], 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn integration_metadata_mutations_make_one_qualified_request() {
    use axum::{
        Json, Router,
        body::Bytes,
        http::{HeaderMap, Uri},
    };
    use std::net::Ipv4Addr;

    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(
            move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
                let tx = tx.clone();
                async move {
                    assert_eq!(headers["authorization"], "Bearer sk-she-fixture");
                    let payload = serde_json::from_slice::<Value>(&body).unwrap();
                    tx.send((method, uri.path().to_owned(), payload)).unwrap();
                    Json(json!({"version":8,"changed":true}))
                }
            },
        );
        axum::serve(listener, app).await.unwrap();
    });
    for (args, suffix, body) in [
        (
            &[
                "issue",
                "edit",
                "42",
                "--task",
                "New title",
                "--base-version",
                "7",
            ][..],
            "",
            json!({"base_version":7,"task":"New title"}),
        ),
        (
            &[
                "issue",
                "label",
                "add",
                "42",
                "needs-check",
                "--base-version",
                "7",
            ],
            "/labels",
            json!({"base_version":7,"operation":"add","label":"needs-check"}),
        ),
        (
            &[
                "issue",
                "label",
                "remove",
                "work/ops/42",
                "old",
                "--base-version",
                "7",
            ],
            "/labels",
            json!({"base_version":7,"operation":"remove","label":"old"}),
        ),
    ] {
        let mut cmd = command();
        cmd.env("SHUNT_SERVER", &origin)
            .env("SHUNT_PROJECT", "work/ops")
            .env("SHUNT_API_KEY", "sk-she-fixture")
            .args(args);
        let output = tokio::task::spawn_blocking(move || cmd.output().unwrap())
            .await
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert_eq!(
            rx.try_recv().unwrap(),
            (
                Method::PATCH,
                format!("/instances/work/v1/projects/ops/issues/42{suffix}"),
                body
            )
        );
        assert!(rx.try_recv().is_err(), "{args:?} sent another request");
        if suffix.is_empty() {
            assert!(output.stdout.is_empty());
        } else {
            assert_eq!(
                serde_json::from_slice::<Value>(&output.stdout).unwrap(),
                json!({"version":8,"changed":true})
            );
        }
    }
    for (key, verb, expected, forbidden) in [
        (
            "sk-she-fixture",
            "add",
            "type LabelChangeReceipt",
            "labels:",
        ),
        (
            "sk-she-fixture",
            "remove",
            "type LabelChangeReceipt",
            "labels:",
        ),
        ("sk-she-fixture", "list", "type Labels", "changed:"),
        ("sk-shu-fixture", "add", "type Labels", "changed:"),
    ] {
        let mut cmd = command();
        cmd.env("SHUNT_API_KEY", key)
            .args(["issue", "label", verb, "--help"]);
        let output = tokio::task::spawn_blocking(move || cmd.output().unwrap())
            .await
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let help = String::from_utf8(output.stdout).unwrap();
        assert!(
            help.contains(expected) && !help.contains(forbidden),
            "{help}"
        );
        assert!(rx.try_recv().is_err(), "help sent a network request");
    }
    server.abort();
}
