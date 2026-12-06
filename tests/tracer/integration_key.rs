use super::quarantine::post;
use super::*;
use std::io::Read as _;
use std::os::unix::fs::PermissionsExt as _;

const PATH: &str = "/v1/integration/key";

fn version(url: &str) -> Value {
    http()
        .get(format!("{url}{PATH}"))
        .bearer_auth(USER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap()
}

fn update(
    url: &str,
    owner: &str,
    operation: &str,
    expected: &Value,
) -> reqwest::blocking::Response {
    http()
        .put(format!("{url}{PATH}"))
        .bearer_auth(owner)
        .json(&json!({"operation":operation,"expected":expected}))
        .send()
        .unwrap()
}

pub(super) fn register(url: &str, path: &Path) -> (Value, String) {
    let observed = version(url);
    let current = &observed["version"];
    let out = command()
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", url)
        .args(["integration", "key", "register", "--base-generation"])
        .arg(current["generation"].to_string())
        .arg("--base-state-id")
        .arg(current["state_id"].as_str().unwrap())
        .args(["--base-credential-id", "none", "--key-out"])
        .arg(path)
        .output()
        .unwrap();
    assert!(out.status.success(), "register CLI failed");
    let mode = path.metadata().unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let key = fs::read_to_string(path).unwrap().trim().to_owned();
    assert!(key.starts_with("sk-she-"));
    assert_eq!(key.len(), "sk-she-".len() + 64);
    assert!(!String::from_utf8_lossy(&out.stdout).contains(&key));
    assert!(!String::from_utf8_lossy(&out.stderr).contains(&key));
    (serde_json::from_slice(&out.stdout).unwrap(), key)
}

fn backup(operation: &str, paths: &[&Path]) {
    let result = command()
        .arg("backup")
        .arg(operation)
        .args(paths)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
}

fn unprovisioned(fixture: &Fixture) -> (Process, String) {
    fixture.server_unprovisioned_with_command(command(), "", "127.0.0.1:0", None)
}

fn stop(mut server: Process) {
    rustix::process::kill_process(
        rustix::process::Pid::from_child(&server.0),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(server.wait_for_exit().success());
}

fn get(url: &str, path: &str, key: &str) -> reqwest::blocking::Response {
    http()
        .get(format!("{url}{path}"))
        .bearer_auth(key)
        .send()
        .unwrap()
}

fn read_sse(
    response: reqwest::blocking::Response,
) -> (BufReader<reqwest::blocking::Response>, Option<String>) {
    assert!(response.status().is_success());
    assert_eq!(response.headers()["cache-control"], "no-store");
    let mut stream = BufReader::new(response);
    let mut found = None;
    let mut data = false;
    for line in stream.by_ref().lines() {
        let line = line.unwrap();
        if let Some(id) = line.strip_prefix("id:") {
            found = Some(id.trim().to_owned());
        }
        if line.starts_with("data:") {
            data = true;
        }
        if line.is_empty() && data {
            break;
        }
    }
    // BufReader may already have buffered bytes. Return the original reader
    // rather than extracting either the response or a fresh stream.
    assert!(data);
    (stream, found)
}

#[test]
fn rotation_preserves_grant_but_cuts_off_every_open_external_feed() {
    let f = Fixture::new();
    let (server, url) = unprovisioned(&f);
    let initial = version(&url);
    assert_eq!(initial["version"]["generation"], 0);
    assert!(initial["version"]["credential_id"].is_null());
    for key in [RUNNER, EXTERNAL, "sk-shu-invalid"] {
        assert_eq!(get(&url, PATH, key).status(), 403);
        assert_eq!(
            update(&url, key, "register", &initial["version"]).status(),
            403
        );
    }
    assert_eq!(get(&url, "/v1/activity", EXTERNAL).status(), 403);
    let (a, old) = register(&url, &f.root.path().join("integration-a"));
    assert_eq!(a["integration_id"], initial["integration_id"]);
    assert_eq!(a["version"]["generation"], 1);

    let project = cli_post_project(&url);
    let grant: Value = http().put(format!("{url}/v1/integration/grant")).bearer_auth(USER)
        .json(&json!({"expected":{"generation":0,"grant_id":null},"grant":{"scope":"selected","project_ids":[project]}}))
        .send().unwrap().error_for_status().unwrap().json().unwrap();

    super::declarations::install_routing_policy(
        &url,
        r#"package shunt.routing
destination := {"kind":"external_actor","actor":"tracer"}"#,
    );
    let before = default_issue_cli(
        &url,
        &["create", "--title", "configured authority before rotation"],
    )["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let qualified_issue = issue_cli(
        &url,
        Some(project),
        &["create", "--title", "qualified authority after rotation"],
    )["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let configured_path = format!("/v1/integration/issues/{before}/transition/complete");
    let qualification_path =
        format!("/v1/integration/projects/{project}/issues/{qualified_issue}/transition/complete");
    let owner_before = default_issue_cli(&url, &["show", &before]);
    let before_body = json!({"base_version":owner_before["version"],"workflow_revision":owner_before["workflow_revision"]});
    wait_until(|| {
        post(
            &format!("{url}{configured_path}"),
            &old,
            before_body.clone(),
        )
        .status()
        .is_success()
    });
    let issue =
        default_issue_cli(&url, &["create", "--title", "integration rotation event"])["issue_id"]
            .as_str()
            .unwrap()
            .to_owned();
    let workflow = format!("/v1/issues/{issue}/workflow");
    let issue_activity = format!("/v1/issues/{issue}/activity");
    let qualified = format!("/v1/projects/{project}/activity");
    assert_eq!(get(&url, &workflow, &old).status(), 200);
    let (mut issue_stream, _) = read_sse(get(&url, &issue_activity, &old));
    let (mut queue_stream, _) = read_sse(get(&url, "/v1/activity", &old));
    let (mut qualified_stream, token) = read_sse(get(&url, &qualified, &old));
    let token = token.expect("qualified snapshot token");

    let responses = thread::scope(|scope| {
        let left = scope.spawn(|| update(&url, USER, "rotate", &a["version"]));
        let right = scope.spawn(|| update(&url, USER, "rotate", &a["version"]));
        [left.join().unwrap(), right.join().unwrap()]
    });
    let mut next = None;
    for response in responses {
        match response.status().as_u16() {
            200 => {
                assert!(next.is_none());
                assert_eq!(response.headers()["cache-control"], "no-store");
                next = Some(response.json::<Value>().unwrap());
            }
            409 => (),
            code => panic!("unexpected competing rotation status {code}"),
        }
    }
    let next = next.expect("exactly one key rotation");
    let replacement = next["bearer"].as_str().unwrap();
    assert_eq!(next["version"]["generation"], 2);
    assert_ne!(
        next["version"]["credential_id"],
        a["version"]["credential_id"]
    );
    assert_eq!(next["integration_id"], a["integration_id"]);
    assert_eq!(update(&url, USER, "rotate", &a["version"]).status(), 409);
    let current: Value = get(&url, "/v1/integration/grant", USER).json().unwrap();
    assert_eq!(current, grant);
    assert_eq!(get(&url, &workflow, &old).status(), 403);
    assert_eq!(get(&url, &workflow, replacement).status(), 200);
    assert_eq!(get(&url, &issue_activity, &old).status(), 403);
    assert_eq!(get(&url, "/v1/activity", &old).status(), 403);
    assert_eq!(get(&url, &qualified, &old).status(), 403);
    assert_eq!(get(&url, &qualified, replacement).status(), 200);
    assert_eq!(
        http()
            .get(format!("{url}{qualified}"))
            .bearer_auth(replacement)
            .header("last-event-id", token)
            .send()
            .unwrap()
            .status(),
        422
    );

    let _ = default_issue_cli(
        &url,
        &["comment", &issue, "--blind", "--body", "after key rotation"],
    );
    let qualified_owner = issue_cli(&url, Some(project), &["show", "1"]);
    assert_eq!(qualified_owner["issue_id"], qualified_issue);
    let qualified_body = json!({"base_version":qualified_owner["version"],"workflow_revision":qualified_owner["workflow_revision"]});
    assert_eq!(
        post(
            &format!("{url}{qualification_path}"),
            &old,
            qualified_body.clone()
        )
        .status(),
        403
    );
    wait_until(|| {
        post(
            &format!("{url}{qualification_path}"),
            replacement,
            qualified_body.clone(),
        )
        .status()
        .is_success()
    });
    for stream in [&mut issue_stream, &mut queue_stream, &mut qualified_stream] {
        let mut trailing = String::new();
        std::io::Read::read_to_string(stream, &mut trailing).unwrap();
        // A response may have buffered frames from before rotation. The two
        // later mutations must not appear on any retired stream.
        assert!(!trailing.contains("after key rotation"), "{trailing}");
        assert!(!trailing.contains("comment_added"), "{trailing}");
        assert!(
            !trailing.contains("\"membership\":\"exited\""),
            "{trailing}"
        );
    }

    let revoked: Value = update(&url, USER, "revoke", &next["version"])
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(
        update(&url, USER, "revoke", &revoked["version"])
            .json::<Value>()
            .unwrap(),
        revoked
    );
    assert_eq!(get(&url, &workflow, replacement).status(), 403);
    assert_eq!(get(&url, &qualified, replacement).status(), 403);
    let (_, third) = register(&url, &f.root.path().join("integration-c"));
    assert_eq!(get(&url, &workflow, &third).status(), 200);
    assert_eq!(get(&url, &qualified, &third).status(), 403);
    stop(server);
    let db = Connection::open(&f.db).unwrap();
    let count: i64 = db
        .query_row(
            "SELECT count(*) FROM activity WHERE kind='integration_key_rotated'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
    let mut events = db
        .prepare(
            "SELECT issue_id,external_credential_id FROM activity
        WHERE kind='issue_transitioned' AND actor='external:tracer' ORDER BY sequence",
        )
        .unwrap();
    let issued = events
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        issued,
        [
            (
                before,
                a["version"]["credential_id"].as_str().unwrap().to_owned()
            ),
            (
                qualified_issue,
                next["version"]["credential_id"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            ),
        ]
    );
    let raw = fs::read(&f.db).unwrap();
    for key in [&old, replacement, &third] {
        assert!(
            !raw.windows(key.len())
                .any(|window| window == key.as_bytes())
        );
    }
}

fn cli_post_project(url: &str) -> &'static str {
    let observed = command()
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", url)
        .args(["project", "show"])
        .output()
        .unwrap();
    assert!(observed.status.success(), "{observed:?}");
    let settings: Value = serde_json::from_slice(&observed.stdout).unwrap();
    let workflow = settings["default_workflow_id"].as_str().unwrap();
    let result = command()
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", url)
        .args(["workflow", "definition", "show", workflow])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let definition: Value = serde_json::from_slice(&result.stdout).unwrap();
    let result = command()
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", url)
        .args([
            "project",
            "create",
            "ops",
            "--name",
            "Operations",
            "--workflow-id",
        ])
        .arg(settings["default_workflow_id"].as_str().unwrap())
        .arg("--workflow-revision")
        .arg(definition["revision"].to_string())
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    "ops"
}

#[test]
fn restoring_a_pre_rotation_backup_never_reactivates_either_bearer() {
    let mut f = Fixture::new();
    let (server, url) = unprovisioned(&f);
    let (one, old) = register(&url, &f.root.path().join("integration-a"));
    stop(server);
    let bundle = f.root.path().join("before-rotation");
    backup("create", &[&f.db, &bundle]);
    let (server, source) = unprovisioned(&f);
    let b: Value = update(&source, USER, "rotate", &one["version"])
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let replacement = b["bearer"].as_str().unwrap();
    assert_eq!(get(&source, "/v1/activity", &old).status(), 403);
    assert_eq!(get(&source, "/v1/activity", replacement).status(), 200);
    stop(server);
    let restored = f.root.path().join("restored");
    backup("restore", &[&bundle, &restored]);
    f.db = restored.join("shunt.sqlite");
    let (server, url) = unprovisioned(&f);
    let restored_version = version(&url);
    assert_eq!(restored_version["version"]["credential_id"], Value::Null);
    assert_ne!(
        restored_version["version"]["state_id"],
        b["version"]["state_id"]
    );
    let status: Value = get(&url, "/v1/restore", USER)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    for key in [&old, replacement] {
        assert_eq!(get(&url, "/v1/activity", key).status(), 403);
    }
    assert_eq!(
        update(&url, USER, "register", &version(&url)["version"]).status(),
        409
    );
    assert!(
        post(
            &format!("{url}/v1/restore"),
            USER,
            json!({"restore_id":status["restore_id"],"original_fenced":true})
        )
        .status()
        .is_success()
    );
    for key in [&old, replacement] {
        assert_eq!(get(&url, "/v1/activity", key).status(), 403);
    }
    let (_, fresh) = register(&url, &f.root.path().join("integration-c"));
    assert_eq!(get(&url, "/v1/activity", &fresh).status(), 200);
    stop(server);
}

#[test]
fn restore_invalidates_even_an_inactive_source_observation_and_refuses_env_fallback() {
    let mut f = Fixture::new();
    let (server, url) = unprovisioned(&f);
    let inactive = version(&url)["version"].clone();
    stop(server);
    let bundle = f.root.path().join("inactive-backup");
    backup("create", &[&f.db, &bundle]);
    let restored = f.root.path().join("inactive-restore");
    backup("restore", &[&bundle, &restored]);
    f.db = restored.join("shunt.sqlite");
    let (server, url) = unprovisioned(&f);
    let hold: Value = get(&url, "/v1/restore", USER).json().unwrap();
    post(
        &format!("{url}/v1/restore"),
        USER,
        json!({"restore_id":hold["restore_id"],"original_fenced":true}),
    )
    .error_for_status()
    .unwrap();
    let renewed = version(&url)["version"].clone();
    assert_ne!(inactive["state_id"], renewed["state_id"]);
    assert_eq!(update(&url, USER, "register", &inactive).status(), 409);
    let stale_branch = json!({"generation":renewed["generation"],"state_id":inactive["state_id"],"credential_id":null});
    assert_eq!(update(&url, USER, "register", &stale_branch).status(), 409);
    assert!(version(&url)["version"]["credential_id"].is_null());
    stop(server);

    let mut denied = Process(
        command()
            .env("SHUNT_USER_KEY", USER)
            .env("SHUNT_RUNNER_KEY", RUNNER)
            .env("SHUNT_SERVER_SEED", SEED)
            .env("SHUNT_EXTERNAL_KEY", EXTERNAL)
            .args(["serve", "--listen", "127.0.0.1:0", "--database"])
            .arg(&f.db)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    assert!(!denied.wait_for_exit().success());
    let log = std::io::read_to_string(denied.0.stderr.take().unwrap()).unwrap();
    assert!(log.contains("SHUNT_EXTERNAL_KEY is no longer supported"));
    assert!(!log.contains(EXTERNAL));
}
