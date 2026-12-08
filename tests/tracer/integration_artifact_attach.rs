use super::activity::queue_definition;
use super::deployment::{NamedInstance, success};
use super::integration_key::register_actor_with;
use super::named_backup::Snapshot;
use super::restore::stop_server;
use super::*;

use anyhow::Result;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::{Method, blocking::Response};
use ring::digest::{SHA256, digest};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;

const CI: &str = r#"package shunt.routing
destination := {"kind":"external_actor","actor":"ci"}
"#;
const ANY: &str = r#"package shunt.routing
destination := {"kind":"any_actor"}
"#;
const QA: &str = r#"package shunt.routing
destination := {"kind":"external_actor","actor":"qa"}
"#;
const FILE: &[u8] = b"synthetic evidence";

fn send(
    instance: &NamedInstance,
    key: &str,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> Response {
    let request = http()
        .request(method, format!("{}{path}", instance.url))
        .bearer_auth(key);
    match body {
        Some(body) => request.json(&body),
        None => request,
    }
    .send()
    .unwrap()
}

fn ok(response: Response) -> Value {
    if !response.status().is_success() {
        panic!("HTTP {}: {}", response.status(), response.text().unwrap());
    }
    response.json().unwrap()
}

fn grant(instance: &NamedInstance, actor: &str, project: &str, capabilities: &[&str]) {
    replace_grant(
        instance,
        actor,
        json!({"scope":"selected","project_ids":[project],"capabilities":capabilities}),
    );
}

fn replace_grant(instance: &NamedInstance, actor: &str, choice: Value) -> Value {
    let path = format!("/v1/integrations/{actor}/grant");
    let version = ok(send(instance, &instance.owner, Method::GET, &path, None));
    ok(send(
        instance,
        &instance.owner,
        Method::PUT,
        &path,
        Some(json!({
            "expected":version["version"],
            "grant":choice,
        })),
    ))
}

fn actor(instance: &NamedInstance, name: &str, path: &Path) -> (Value, String) {
    register_actor_with(
        instance.instance_cli(),
        &instance.url,
        &instance.owner,
        name,
        path,
    )
}

fn issue(instance: &NamedInstance, project: &str, title: &str) -> String {
    success(instance.cli().args([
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

fn observation(instance: &NamedInstance, project: &str, key: &str) -> Value {
    let path = format!("/v1/integration/projects/{project}/issues/1/workflow");
    let mut result = Value::Null;
    wait_until(|| {
        let response = send(instance, key, Method::GET, &path, None);
        if response.status() == 403 {
            return false;
        }
        result = ok(response);
        true
    });
    result
}

fn hash(bytes: &[u8]) -> String {
    hex::encode(digest(&SHA256, bytes))
}

fn file(path: &str, bytes: &[u8]) -> Value {
    json!({
        "entry":{"path":path,"bytes":bytes.len(),"sha256":hash(bytes)},
        "content_base64":STANDARD.encode(bytes)
    })
}

fn blob_query(request: &str, base: i64, name: &str, body: &[u8]) -> String {
    format!(
        "name={name}&request_id={request}&base_version={base}&sha256={}",
        hash(body)
    )
}

fn folder_query(request: &str, base: i64) -> String {
    format!("name=proof&request_id={request}&base_version={base}")
}

fn upload(instance: &NamedInstance, key: &str, path: &str, bytes: &[u8]) -> Response {
    http()
        .post(format!("{}{path}", instance.url))
        .bearer_auth(key)
        .body(bytes.to_vec())
        .send()
        .unwrap()
}

#[test]
fn routed_attachments_replay_only_authorized_intent_and_pin_exact_folder_evidence() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let owner = &instance.owner;
    let mut definition = queue_definition();
    definition["transitions"][0]["actors"] = json!([{"kind":"external","name":"ci"}]);
    definition["transitions"][0]["requirements"] = json!([{"name":"proof","kind":"folder"}]);
    let workflow = instance.install_default_workflow(definition);
    ok(send(
        &instance,
        owner,
        Method::POST,
        "/v1/projects",
        Some(json!({
            "id":"peer","name":"Peer","workflow_id":workflow["id"],
            "workflow_revision":workflow["revision"],
        })),
    ));
    let id = issue(&instance, "default", "Check artifact evidence");
    let peer = issue(&instance, "peer", "Do not publish here");
    let (ci_view, ci) = actor(&instance, "ci", &root.path().join("ci.key"));
    let (_, qa) = actor(&instance, "qa", &root.path().join("qa.key"));
    grant(&instance, "ci", "default", &["read-artifacts"]);
    grant(&instance, "qa", "default", &["attach-artifacts"]);
    instance.set_policy(1, CI);
    let before = observation(&instance, "default", &ci);
    let issue_path = "/v1/projects/default/issues/1";
    let first_id = Uuid::new_v4().to_string();
    let folder_id = Uuid::new_v4().to_string();
    let query = blob_query(&first_id, 1, "proof", FILE);
    let blob = format!("{issue_path}/artifacts?{query}");
    assert_eq!(before["version"], 1);
    assert_eq!(upload(&instance, &ci, &blob, FILE).status(), 403);
    grant(&instance, "ci", "default", &["attach-artifacts"]);
    for (key, path) in [
        (&qa, blob.clone()),
        (&ci, format!("/v1/projects/peer/issues/1/artifacts?{query}")),
        (
            &ci,
            format!("/v1/projects/default/issues/{peer}/artifacts?{query}"),
        ),
        (&ci, format!("/v1/issues/{id}/artifacts?{query}")),
    ] {
        assert_eq!(upload(&instance, key, &path, FILE).status(), 403);
    }

    let local = root.path().join("proof.txt");
    fs::write(&local, FILE)?;
    let first = success(instance.cli().env("SHUNT_API_KEY", &ci).args([
        "artifact",
        "attach",
        "work/default/1",
        "proof",
        "--file",
        local.to_str().unwrap(),
        "--base-version",
        "1",
        "--request-id",
        &first_id,
    ]));
    assert_eq!(first["version"], 1);
    assert_eq!(first["issue_version"], 2);
    let after_file = observation(&instance, "default", &ci);
    assert_eq!(after_file["route_decision"], before["route_decision"]);
    let id_retry = format!("/v1/projects/default/issues/{id}/artifacts?{query}");
    assert_eq!(ok(upload(&instance, &ci, &id_retry, FILE)), first);
    let other_bytes = b"not the existing evidence";
    let conflicting = format!(
        "{issue_path}/artifacts?{}",
        blob_query(&first_id, 1, "proof", other_bytes)
    );
    assert_eq!(
        upload(&instance, &ci, &conflicting, other_bytes).status(),
        409
    );

    let rotated = ok(send(
        &instance,
        owner,
        Method::PUT,
        "/v1/integrations/ci/key",
        Some(json!({"operation":"rotate","expected":ci_view["version"]})),
    ));
    let replacement = rotated["bearer"].as_str().unwrap();
    assert_eq!(upload(&instance, &ci, &blob, FILE).status(), 403);
    assert_eq!(ok(upload(&instance, replacement, &blob, FILE)), first);

    let dir = root.path().join("folder");
    fs::create_dir(&dir)?;
    fs::write(dir.join("receipt.txt"), b"folder evidence")?;
    fs::write(dir.join("empty"), b"")?;
    let second = success(instance.cli().env("SHUNT_API_KEY", replacement).args([
        "artifact",
        "attach",
        "work/default/1",
        "proof",
        "--folder",
        dir.to_str().unwrap(),
        "--base-version",
        "2",
        "--request-id",
        &folder_id,
    ]));
    let after_folder = observation(&instance, "default", replacement);
    assert_eq!(second["version"], 2);
    assert_eq!(second["issue_version"], 3);
    assert_eq!(after_folder["route_decision"], before["route_decision"]);
    let folder = format!("{issue_path}/folders?{}", folder_query(&folder_id, 2));
    let payload = serde_json::to_vec(
        &json!({"files":[file("receipt.txt",b"folder evidence"),file("empty",b"")]}),
    )?;
    assert_eq!(
        ok(upload(&instance, replacement, &folder, &payload)),
        second
    );
    let unqualified = format!("/v1/issues/{id}/folders?{}", folder_query(&folder_id, 2));
    assert_eq!(
        upload(&instance, replacement, &unqualified, &payload).status(),
        403
    );
    let cross_kind = format!("{issue_path}/folders?{}", folder_query(&first_id, 3));
    assert_eq!(
        upload(&instance, replacement, &cross_kind, &payload).status(),
        409
    );
    let ids = [
        first["version_id"].as_str().unwrap(),
        second["version_id"].as_str().unwrap(),
    ];
    for path in [
        format!("{issue_path}/artifacts/names"),
        format!("{issue_path}/artifacts/{}", ids[0]),
        format!("{issue_path}/folders/{}", ids[1]),
        format!("{issue_path}/folders/{}/member?path=receipt.txt", ids[1]),
    ] {
        assert_eq!(
            send(&instance, replacement, Method::GET, &path, None).status(),
            403
        );
    }
    assert_eq!(
        send(
            &instance,
            replacement,
            Method::POST,
            &format!("{issue_path}/artifacts/reaffirm"),
            Some(json!({
                "name":"proof","source_version":ids[1],"base_version":3,"request_id":Uuid::new_v4(),
            })),
        )
        .status(),
        403
    );

    instance.set_policy(2, ANY);
    observation(&instance, "default", &qa);
    observation(&instance, "default", replacement);
    assert_eq!(upload(&instance, &qa, &blob, FILE).status(), 409);
    assert_eq!(upload(&instance, &qa, &folder, &payload).status(), 409);
    assert_eq!(ok(upload(&instance, replacement, &blob, FILE)), first);
    let advance = |proof| {
        send(
            &instance,
            replacement,
            Method::POST,
            "/v1/integration/projects/default/issues/1/transition/activate",
            Some(json!({
                "base_version":3,"workflow_revision":workflow["revision"],"evidence_versions":[proof],
            })),
        )
    };
    assert_eq!(advance(ids[0]).status(), 409);
    assert_eq!(ok(advance(ids[1]))["version"], 4);
    stop_server(server);

    let db = Connection::open(instance.database())?;
    let pinned: String = db.query_row(
        "SELECT folder_id FROM transition_evidence WHERE issue=?",
        [&id],
        |row| row.get(0),
    )?;
    assert_eq!(pinned, ids[1]);
    let query = |table: &str, version: &str| -> Result<(i64, String)> {
        let sql = format!(
            "SELECT a.sequence,a.external_credential_id FROM {table} v
             JOIN activity a ON a.sequence=v.publication_sequence
             JOIN actor_route_activity r ON (r.sequence,r.issue_id,r.grant_id,r.project_id)
                =(a.sequence,v.issue,a.route_grant_id,a.route_project_id)
             WHERE v.id=? AND a.kind='artifact_published' AND a.actor='external:ci'
               AND a.route_actor='ci' AND r.related=0"
        );
        Ok(db.query_row(&sql, [version], |row| Ok((row.get(0)?, row.get(1)?)))?)
    };
    let (file_seq, file_credential) = query("artifact_versions", ids[0])?;
    let (folder_seq, folder_credential) = query("artifact_folders", ids[1])?;
    assert_eq!(file_credential, ci_view["credential_id"].as_str().unwrap());
    assert_eq!(
        folder_credential,
        rotated["credential_id"].as_str().unwrap()
    );
    drop(db);

    let snapshot = Snapshot::new(root.path(), &instance)?;
    let restored_root = root.path().join("restored");
    snapshot.verify_and_restore(&restored_root);
    let rejected = root.path().join("rejected");
    snapshot.reject_with(
        "UPDATE artifact_folders SET publication_sequence=?1 WHERE id=?2",
        rusqlite::params![file_seq, ids[1]],
        "inconsistent artifact publication activity",
        &rejected,
    )?;
    snapshot.reject_with(
        "DELETE FROM actor_route_activity WHERE sequence=?1
          AND grant_id=(SELECT route_grant_id FROM activity WHERE sequence=?1) AND related=0",
        [folder_seq],
        "inconsistent artifact publication activity",
        &rejected,
    )?;
    snapshot.reject_with(
        "INSERT INTO activity_related(sequence,issue_id,kind,workflow_state,issue_version)
         SELECT ?1,id,'artifact_published',workflow_state,version FROM issues WHERE id=?2",
        rusqlite::params![folder_seq, peer],
        "inconsistent artifact publication activity",
        &rejected,
    )?;
    snapshot.reject_with(
        "UPDATE external_project_grants SET attach_artifacts=0
          WHERE grant_id=(SELECT route_grant_id FROM activity WHERE sequence=?)",
        [folder_seq],
        "inconsistent artifact publication activity",
        &rejected,
    )?;
    snapshot.reject_with(
        "UPDATE activity SET external_credential_id=?1 WHERE sequence=?2",
        rusqlite::params![file_credential, folder_seq],
        "invalid integration credential history",
        &rejected,
    )?;

    let (_server, restored) = NamedInstance::open(restored_root, "work", instance.owner);
    assert_eq!(upload(&restored, replacement, &blob, FILE).status(), 403);
    let hold = success(restored.instance_cli().args(["restore", "status"]));
    success(restored.instance_cli().args([
        "restore",
        "activate",
        hold["restore_id"].as_str().unwrap(),
        "--original-fenced",
    ]));
    let (_, fresh) = actor(&restored, "ci", &root.path().join("restored-ci.key"));
    grant(&restored, "ci", "default", &["attach-artifacts"]);
    observation(&restored, "default", &fresh);
    assert_eq!(upload(&restored, &fresh, &blob, FILE).status(), 409);
    assert_eq!(upload(&restored, &fresh, &folder, &payload).status(), 409);
    assert_eq!(restored.issue(&["show", "1"])["version"], 4);
    Ok(())
}

fn staged_request(
    instance: &NamedInstance,
    key: &str,
    path: &str,
    body_len: usize,
) -> Result<(BufReader<TcpStream>, String)> {
    let mut stream = TcpStream::connect(instance.origin.trim_start_matches("http://"))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    write!(
        stream,
        "POST /instances/work{path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {key}\r\nContent-Length: {body_len}\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n",
    )?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let mut status = String::new();
    reader.read_line(&mut status)?;
    Ok((reader, status))
}

#[test]
fn attachment_preflight_runs_before_body_and_commit_rechecks_route_and_grant() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.install_default_workflow(queue_definition());
    let id = issue(&instance, "default", "Staged upload");
    let (_, ci) = actor(&instance, "ci", &root.path().join("ci.key"));
    let (_, qa) = actor(&instance, "qa", &root.path().join("qa.key"));
    grant(&instance, "ci", "default", &["attach-artifacts"]);
    grant(&instance, "qa", "default", &["attach-artifacts"]);
    instance.set_policy(1, CI);
    observation(&instance, "default", &ci);
    let issue_path = "/v1/projects/default/issues/1";
    let blob = format!(
        "{issue_path}/artifacts?{}",
        blob_query(&Uuid::new_v4().to_string(), 1, "proof", FILE)
    );
    let folder = format!(
        "{issue_path}/folders?{}",
        folder_query(&Uuid::new_v4().to_string(), 1)
    );
    let snapshot = || -> Result<(i64, i64, i64, i64, i64)> {
        Ok(Connection::open(instance.database())?.query_row(
            "SELECT version,
                (SELECT count(*) FROM artifact_versions),
                (SELECT count(*) FROM artifact_folders),
                (SELECT count(*) FROM artifact_blobs),
                (SELECT count(*) FROM activity WHERE kind='artifact_published')
             FROM issues WHERE id=?",
            [&id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?)
    };
    for path in [&blob, &folder] {
        let (_, status) = staged_request(&instance, &qa, path, FILE.len())?;
        assert!(status.starts_with("HTTP/1.1 403"), "{status}");
    }
    assert_eq!(
        upload(&instance, &ci, &blob, &vec![0; 64 * 1024 + 1]).status(),
        413
    );
    assert_eq!(
        upload(&instance, &ci, &folder, &vec![b' '; 512 * 1024 + 1]).status(),
        413
    );

    let payload = serde_json::to_vec(&json!({"files":[file("receipt.txt",FILE)]}))?;
    #[derive(Clone, Copy, Debug)]
    enum Change {
        CapabilityRemoved,
        GrantReplaced,
        RouteReplaced,
        RoutedAway,
    }
    for (path, body, change) in [
        (&blob, FILE, Change::CapabilityRemoved),
        (&folder, payload.as_slice(), Change::GrantReplaced),
        (&blob, FILE, Change::RouteReplaced),
        (&folder, payload.as_slice(), Change::RoutedAway),
    ] {
        let (mut staged, status) = staged_request(&instance, &ci, path, body.len())?;
        assert!(status.starts_with("HTTP/1.1 100"), "{change:?}: {status}");
        let mut sep = String::new();
        staged.read_line(&mut sep)?;
        assert_eq!(sep, "\r\n");
        match change {
            Change::CapabilityRemoved => grant(&instance, "ci", "default", &[]),
            Change::GrantReplaced => {
                let replaced = replace_grant(
                    &instance,
                    "ci",
                    json!({"scope":"all","capabilities":["attach-artifacts"]}),
                );
                assert_eq!(replaced["scope"], "all");
                assert_eq!(replaced["capabilities"], json!(["attach-artifacts"]));
                observation(&instance, "default", &ci);
            }
            Change::RouteReplaced => {
                let old = observation(&instance, "default", &ci);
                instance.set_policy(2, &format!("{CI}\n# Reevaluate the same actor."));
                let new = observation(&instance, "default", &ci);
                assert_ne!(old["route_decision"], new["route_decision"]);
                assert_eq!(old["version"], new["version"]);
            }
            Change::RoutedAway => {
                instance.set_policy(3, QA);
                observation(&instance, "default", &qa);
            }
        }
        staged.get_mut().write_all(body)?;
        staged.get_mut().flush()?;
        let mut response = String::new();
        staged.read_to_string(&mut response)?;
        assert!(
            response.starts_with("HTTP/1.1 403"),
            "{change:?}: {response}"
        );
        assert_eq!(
            instance.issue(&["show", "1"])["version"],
            1,
            "{change:?} advanced the issue version"
        );
        if matches!(change, Change::CapabilityRemoved) {
            grant(&instance, "ci", "default", &["attach-artifacts"]);
            observation(&instance, "default", &ci);
        }
    }
    for (resource, body) in [
        ("pickup", json!({"base_revision":1,"paused":true})),
        ("archive", json!({"base_revision":1,"archived":true})),
    ] {
        ok(send(
            &instance,
            &instance.owner,
            Method::PUT,
            &format!("/v1/projects/default/{resource}"),
            Some(body),
        ));
    }
    assert_eq!(upload(&instance, &qa, &folder, &payload).status(), 403);
    assert_eq!(upload(&instance, &qa, &blob, FILE).status(), 403);
    // The server holds the instance database exclusively. Count the durable
    // rows after it stops; every rejected publication above left version 1.
    stop_server(server);
    assert_eq!(snapshot()?, (1, 0, 0, 0, 0));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn integration_artifact_attach_uses_one_qualified_request_per_kind() -> Result<()> {
    use axum::{
        Json, Router,
        body::Bytes,
        http::{HeaderMap, Uri},
    };
    use std::net::Ipv4Addr;

    let root = tempfile::tempdir()?;
    let direct = root.path().join("upload.txt");
    fs::write(&direct, FILE)?;
    let directory = root.path().join("tree");
    fs::create_dir(&directory)?;
    fs::write(directory.join("upload.txt"), FILE)?;
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let url = format!("http://{}", listener.local_addr()?);
    let (sender, mut received) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(
            move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
                let sender = sender.clone();
                async move {
                    assert_eq!(headers["authorization"], "Bearer sk-she-upload-fixture");
                    sender.send((method, uri, body)).unwrap();
                    Json(json!({"version_id":Uuid::new_v4(),"issue_version":2,"version":1}))
                }
            },
        );
        axum::serve(listener, app).await.unwrap();
    });
    for (flag, path, resource) in [
        ("--file", direct, "artifacts"),
        ("--folder", directory, "folders"),
    ] {
        let mut cmd = command();
        cmd.env("SHUNT_SERVER", &url)
            .env_remove("SHUNT_INSTANCE")
            .env_remove("SHUNT_PROJECT")
            .env("SHUNT_API_KEY", "sk-she-upload-fixture")
            .args(["artifact", "attach", "work/ops/42", "proof", flag])
            .arg(path)
            .args(["--base-version", "1"]);
        let output = tokio::task::spawn_blocking(move || cmd.output()).await??;
        assert!(output.status.success(), "{output:?}");
        let (method, uri, body) = received.try_recv()?;
        assert_eq!(method, Method::POST);
        assert_eq!(
            uri.path(),
            format!("/instances/work/v1/projects/ops/issues/42/{resource}")
        );
        let fields: std::collections::BTreeMap<_, _> = uri
            .query()
            .unwrap()
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .collect();
        assert_eq!(fields["name"], "proof");
        assert_eq!(fields["base_version"], "1");
        assert!(Uuid::parse_str(fields["request_id"]).is_ok());
        if flag == "--file" {
            assert_eq!(body.as_ref(), FILE);
            assert_eq!(fields["sha256"], hash(FILE));
        } else {
            assert_eq!(
                serde_json::from_slice::<Value>(&body)?,
                json!({"files":[file("upload.txt",FILE)]})
            );
        }
        assert!(received.try_recv().is_err());
    }
    server.abort();
    Ok(())
}
