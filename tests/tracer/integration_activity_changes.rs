use super::activity::queue_definition;
use super::deployment::NamedInstance;
use super::integration_key::register_actor_with;
use super::named_backup::Snapshot;
use super::restore::stop_server;
use super::*;

use anyhow::Result;
use reqwest::{Method, blocking::Response};

const PROJECT: &str = "/v1/projects/default/changes";
const PEER: &str = "/v1/projects/peer/changes";
const ISSUE: &str = "/v1/projects/default/issues/1/changes";
const ANY: &str = r#"package shunt.routing
destination := {"kind":"any_actor"}
"#;
const SAME_ACTOR: &str = r#"package shunt.routing
destination := {"kind":"external_actor","actor":"reader"}
"#;

fn send(
    instance: &NamedInstance,
    method: Method,
    path: &str,
    key: &str,
    payload: Option<Value>,
) -> Response {
    let request = http()
        .request(method, format!("{}{path}", instance.url))
        .bearer_auth(key);
    match payload {
        Some(payload) => request.json(&payload),
        None => request,
    }
    .send()
    .unwrap()
}

fn json_ok(response: Response) -> Value {
    if !response.status().is_success() {
        panic!("HTTP {}: {}", response.status(), response.text().unwrap());
    }
    response.json().unwrap()
}

fn grant(instance: &NamedInstance, choice: Value) {
    let path = "/v1/integrations/reader/grant";
    let before = json_ok(send(instance, Method::GET, path, &instance.owner, None));
    json_ok(send(
        instance,
        Method::PUT,
        path,
        &instance.owner,
        Some(json!({"expected":before["version"],"grant":choice})),
    ));
}

fn fixture_projects(instance: &NamedInstance) {
    let workflow = instance.install_default_workflow(queue_definition());
    json_ok(send(
        instance,
        Method::POST,
        "/v1/projects",
        &instance.owner,
        Some(json!({
            "id":"peer","name":"Peer","workflow_id":workflow["id"],
            "workflow_revision":workflow["revision"],
        })),
    ));
}

fn actor(instance: &NamedInstance, path: &Path) -> (Value, String) {
    register_actor_with(
        instance.instance_cli(),
        &instance.url,
        &instance.owner,
        "reader",
        path,
    )
}

fn command_output(command: &mut Command) -> std::process::Output {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "shunt {:?}: {}",
        command.get_args().collect::<Vec<_>>(),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn json_cli(command: &mut Command) -> Value {
    let output = command_output(command);
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "shunt {:?} did not return JSON ({error}): {}",
            command.get_args().collect::<Vec<_>>(),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn new_issue(instance: &NamedInstance, project: &str, title: &str) -> String {
    json_cli(instance.cli().args([
        "--project",
        &format!("work/{project}"),
        "issue",
        "create",
        "--title",
        title,
    ]))["issue_id"]
        .as_str()
        .unwrap()
        .into()
}

fn edit(instance: &NamedInstance, title: &str, base: &str) {
    let output = command_output(instance.cli().args([
        "issue",
        "edit",
        "work/default/1",
        "--task",
        title,
        "--base-version",
        base,
    ]));
    assert!(output.stdout.is_empty(), "member edit returns no JSON");
}

fn stream(instance: &NamedInstance, path: &str, key: &str, resume: Option<&str>) -> Response {
    let request = http()
        .get(format!("{}{path}", instance.url))
        .bearer_auth(key);
    match resume {
        Some(token) => request.header("last-event-id", token),
        None => request,
    }
    .send()
    .unwrap()
}

fn packet(input: &mut impl BufRead) -> (String, Value) {
    let mut id = None;
    let mut body = None;
    for line in input.lines() {
        let line = line.unwrap();
        if line.is_empty()
            && let Some(data) = body
        {
            return (id.unwrap(), data);
        }
        if let Some(token) = line.strip_prefix("id: ") {
            assert!(id.replace(token.to_owned()).is_none());
        }
        if let Some(data) = line.strip_prefix("data: ") {
            assert!(body.replace(serde_json::from_str(data).unwrap()).is_none());
        }
    }
    panic!("missing changes frame");
}

fn opened(instance: &NamedInstance, path: &str, key: &str) -> (BufReader<Response>, String) {
    let response = stream(instance, path, key, None);
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let mut reader = BufReader::new(response);
    let (token, data) = packet(&mut reader);
    assert_eq!(data, json!({"type":"opened"}));
    assert!(
        token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    );
    (reader, token)
}

fn change(input: &mut impl BufRead, issue: &str, kind: &str) -> String {
    let (cursor, data) = packet(input);
    assert_eq!(
        data,
        json!({"type":"change","event":{"issue_id":issue,"kind":kind}}),
    );
    cursor
}

#[test]
fn explicit_activity_filters_hidden_changes_and_fences_the_current_grant() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    fixture_projects(&instance);
    let id = new_issue(&instance, "default", "Original title");
    let (_, key) = actor(&instance, &root.path().join("reader.key"));
    grant(
        &instance,
        json!({"scope":"selected","project_ids":["default"],"capabilities":[]}),
    );
    instance.set_policy(1, ANY);
    let routed = "/v1/projects/default/issues/1/activity";
    wait_until(|| stream(&instance, routed, &key, None).status() == 200);
    let legacy = format!("/v1/issues/{id}/activity");
    assert_eq!(stream(&instance, &legacy, &key, None).status(), 403);
    assert_eq!(
        stream(&instance, &legacy, &instance.owner, None).status(),
        200
    );
    assert_eq!(stream(&instance, "/v1/activity", &key, None).status(), 200);
    for path in [PROJECT, ISSUE] {
        assert_eq!(stream(&instance, path, &key, None).status(), 403);
    }

    grant(
        &instance,
        json!({"scope":"selected","project_ids":["default"],"capabilities":["read-activity"]}),
    );
    assert_eq!(stream(&instance, routed, &key, None).status(), 200);
    assert_eq!(stream(&instance, &legacy, &key, None).status(), 403);
    assert_eq!(stream(&instance, PEER, &key, None).status(), 403);
    assert_eq!(
        stream(
            &instance,
            "/v1/projects/default/issues/999/changes",
            &key,
            None
        )
        .status(),
        403
    );
    for path in [
        "/v1/projects/default/issues/1",
        "/v1/projects/default/issues/1/artifacts/names",
        "/v1/projects/default/issues/1/comments",
    ] {
        assert_eq!(send(&instance, Method::GET, path, &key, None).status(), 403);
    }
    assert_eq!(
        send(
            &instance,
            Method::PATCH,
            "/v1/projects/default/issues/1",
            &key,
            Some(json!({"base_version":1,"task":"Denied"}))
        )
        .status(),
        403
    );
    for path in [
        "/v1/projects/default/changes?after=0",
        "/v1/projects/default/changes?since=1",
    ] {
        assert_eq!(stream(&instance, path, &key, None).status(), 422);
    }
    assert_eq!(stream(&instance, PROJECT, &key, Some("0")).status(), 422);

    let (mut project_watch, project_start) = opened(&instance, PROJECT, &key);
    let (mut issue_watch, issue_start) = opened(&instance, ISSUE, &key);
    assert_eq!(
        stream(&instance, ISSUE, &key, Some(&project_start)).status(),
        422
    );
    assert_eq!(
        stream(&instance, PROJECT, &key, Some(&issue_start)).status(),
        422
    );
    new_issue(&instance, "peer", "Outside the granted project");
    // The policy change creates route boundaries, not public issue changes.
    instance.set_policy(2, SAME_ACTOR);
    wait_until(|| stream(&instance, routed, &key, None).status() == 200);
    edit(&instance, "Edited title", "1");
    let first = change(&mut project_watch, &id, "updated");
    change(&mut issue_watch, &id, "updated");

    let local = new_issue(&instance, "default", "Another local issue");
    edit(&instance, "Edited again", "2");
    change(&mut project_watch, &local, "created");
    change(&mut project_watch, &id, "updated");
    change(&mut issue_watch, &id, "updated");
    let other = format!("/v1/projects/default/issues/{local}/changes");
    assert_eq!(
        stream(&instance, &other, &key, Some(&issue_start)).status(),
        422
    );
    let mut resumed = BufReader::new(stream(&instance, PROJECT, &key, Some(&first)));
    change(&mut resumed, &local, "created");
    change(&mut resumed, &id, "updated");
    drop(resumed);

    grant(
        &instance,
        json!({"scope":"all","capabilities":["read-activity"]}),
    );
    for watch in [&mut project_watch, &mut issue_watch] {
        let mut trailing = String::new();
        std::io::Read::read_to_string(watch, &mut trailing)?;
        assert!(trailing.is_empty(), "{trailing}");
    }
    assert_eq!(stream(&instance, PROJECT, &key, Some(&first)).status(), 422);
    let (mut after_regrant, token) = opened(&instance, PROJECT, &key);
    assert_eq!(stream(&instance, PEER, &key, Some(&token)).status(), 422);
    grant(&instance, json!({"scope":"revoked"}));
    assert!(after_regrant.fill_buf()?.is_empty());
    assert_eq!(stream(&instance, PROJECT, &key, Some(&token)).status(), 403);
    Ok(())
}

#[test]
fn projected_activity_audits_scope_and_cursor_lifetimes_on_restore() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (server, instance) = NamedInstance::start(root.path(), "work");
    fixture_projects(&instance);
    let id = new_issue(&instance, "default", "Private title stays outside the feed");
    new_issue(&instance, "peer", "Other scope");
    let (view, key) = actor(&instance, &root.path().join("reader.key"));
    let access =
        json!({"scope":"selected","project_ids":["default"],"capabilities":["read-activity"]});
    grant(&instance, access.clone());
    let (mut opened_before, old) = opened(&instance, PROJECT, &key);
    let rotated = json_ok(send(
        &instance,
        Method::PUT,
        "/v1/integrations/reader/key",
        &instance.owner,
        Some(json!({"operation":"rotate","expected":view["version"]})),
    ));
    let replacement = rotated["bearer"].as_str().unwrap();
    assert!(opened_before.fill_buf()?.is_empty());
    assert_eq!(stream(&instance, PROJECT, &key, Some(&old)).status(), 403);
    assert_eq!(
        stream(&instance, PROJECT, replacement, Some(&old)).status(),
        422
    );
    let (mut new_scope, _) = opened(&instance, PROJECT, replacement);
    edit(&instance, "A durable edit", "1");
    let durable = change(&mut new_scope, &id, "updated");
    drop(new_scope);
    stop_server(server);

    let snapshot = Snapshot::new(root.path(), &instance)?;
    let restored_root = root.path().join("restored");
    snapshot.verify_and_restore(&restored_root);
    let rejected = root.path().join("rejected");
    for sql in [
        "DELETE FROM issue_change_log WHERE issue_id=? AND kind='updated'",
        "UPDATE issue_change_log SET project_id='peer' WHERE issue_id=? AND kind='updated'",
    ] {
        snapshot.reject_with(
            sql,
            [&id],
            "invalid public issue changes projection",
            &rejected,
        )?;
    }
    let (_server, restored) = NamedInstance::open(restored_root, "work", instance.owner);
    assert_eq!(
        stream(&restored, PROJECT, replacement, Some(&durable)).status(),
        403
    );
    let hold = json_cli(restored.instance_cli().args(["restore", "status"]));
    json_cli(restored.instance_cli().args([
        "restore",
        "activate",
        hold["restore_id"].as_str().unwrap(),
        "--original-fenced",
    ]));
    let (_, restored_key) = actor(&restored, &root.path().join("restored-reader.key"));
    grant(&restored, access);
    assert_eq!(
        stream(&restored, PROJECT, &restored_key, Some(&durable)).status(),
        422
    );
    let (mut current, _) = opened(&restored, PROJECT, &restored_key);
    let fresh = new_issue(&restored, "default", "After restore");
    change(&mut current, &fresh, "created");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn issue_changes_cli_opens_one_qualified_request() -> Result<()> {
    use axum::{
        Router,
        http::{HeaderMap, Uri, header},
    };
    use std::net::Ipv4Addr;

    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let token = "x".repeat(71);
    let server_token = token.clone();
    let (sent, mut observed) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap| {
            let sent = sent.clone();
            let token = server_token.clone();
            async move {
                assert_eq!(headers["authorization"], "Bearer sk-she-activity-fixture");
                sent.send((method, uri, headers.get("last-event-id").cloned()))
                    .unwrap();
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    format!("id: {token}\ndata: {{\"type\":\"opened\"}}\n\n"),
                )
            }
        });
        axum::serve(listener, app).await.unwrap();
    });
    let cli = || {
        let mut cmd = command();
        cmd.env("SHUNT_SERVER", &origin)
            .env_remove("SHUNT_INSTANCE")
            .env_remove("SHUNT_PROJECT")
            .env("SHUNT_API_KEY", "sk-she-activity-fixture");
        cmd
    };
    for (args, path, resume) in [
        (
            &["--project", "work/ops", "issue", "watch", "--changes"][..],
            "/instances/work/v1/projects/ops/changes",
            None,
        ),
        (
            &[
                "issue",
                "watch",
                "work/ops/42",
                "--changes",
                "--after",
                &token,
            ][..],
            "/instances/work/v1/projects/ops/issues/42/changes",
            Some(token.as_str()),
        ),
    ] {
        let mut cmd = cli();
        cmd.args(args);
        let output = tokio::task::spawn_blocking(move || cmd.output()).await??;
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout)?,
            json!({"type":"opened","through":token}),
        );
        let (method, uri, after) = observed.try_recv()?;
        assert_eq!(method, Method::GET);
        assert_eq!(uri.path(), path);
        assert!(uri.query().is_none());
        assert_eq!(after.as_ref().map(|v| v.to_str().unwrap()), resume);
        assert!(observed.try_recv().is_err());
    }
    let mut invalid = cli();
    invalid.args(["issue", "watch", "work/ops/42", "--changes", "--after", "0"]);
    let output = tokio::task::spawn_blocking(move || invalid.output()).await??;
    assert!(!output.status.success());
    assert!(observed.try_recv().is_err());
    server.abort();
    Ok(())
}
