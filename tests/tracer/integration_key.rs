use super::deployment::{NamedInstance, success};
use super::quarantine::post;
use super::*;
use std::io::Read as _;
use std::os::unix::fs::PermissionsExt as _;

const PATH: &str = "/v1/integrations/tracer/key";
const GRANT_PATH: &str = "/v1/integrations/tracer/grant";

fn version(url: &str, owner: &str) -> Value {
    http()
        .get(format!("{url}{PATH}"))
        .bearer_auth(owner)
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

pub(super) fn register_actor_with(
    mut cmd: Command,
    url: &str,
    owner: &str,
    actor: &str,
    path: &Path,
) -> (Value, String) {
    let observed = get(url, &format!("/v1/integrations/{actor}/key"), owner);
    cmd.args(["integration", "key", "register", actor, "--key-out"])
        .arg(path);
    if observed.status() != reqwest::StatusCode::NOT_FOUND {
        let observed: Value = observed.error_for_status().unwrap().json().unwrap();
        assert!(observed["credential_id"].is_null());
        cmd.arg("--base-version")
            .arg(observed["version"].as_str().unwrap());
    }
    let out = cmd.output().unwrap();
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

pub(super) fn grant_actor_projects_with(
    url: &str,
    owner: &str,
    actor: &str,
    projects: &[&str],
) -> Value {
    let path = format!("/v1/integrations/{actor}/grant");
    let current: Value = get(url, &path, owner)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    http()
        .put(format!("{url}{path}"))
        .bearer_auth(owner)
        .json(&json!({
            "expected":current["version"],
            "grant":{"scope":"selected","project_ids":projects}
        }))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap()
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
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = &instance.owner;
    assert_eq!(get(url, PATH, owner).status(), 404);
    assert_eq!(
        get(url, "/v1/integrations/Uppercase/key", owner).status(),
        422
    );
    for key in [RUNNER, EXTERNAL, "sk-shu-invalid"] {
        assert_eq!(get(url, PATH, key).status(), 403);
        assert_eq!(update(url, key, "register", &Value::Null).status(), 403);
    }
    assert_eq!(get(url, "/v1/activity", EXTERNAL).status(), 403);
    let (a, old) = register_actor_with(
        instance.instance_cli(),
        url,
        owner,
        "tracer",
        &root.path().join("integration-a"),
    );
    assert_eq!(version(url, owner), a);
    assert!(a["version"].is_string());

    let project = create_operations_project(&instance);
    assert_eq!(get(url, "/v1/activity", &old).status(), 403);
    let grant = grant_actor_projects_with(url, owner, "tracer", &["default", project]);

    instance.set_policy(
        1,
        r#"package shunt.routing
destination := {"kind":"external_actor","actor":"tracer"}"#,
    );
    let before =
        instance.issue(&["create", "--title", "configured authority before rotation"])["issue_id"]
            .as_str()
            .unwrap()
            .to_owned();
    let in_ops = |args: &[&str]| {
        success(
            instance
                .cli()
                .env("SHUNT_PROJECT", "work/ops")
                .arg("issue")
                .args(args),
        )
    };
    let qualified_issue =
        in_ops(&["create", "--title", "qualified authority after rotation"])["issue_id"]
            .as_str()
            .unwrap()
            .to_owned();
    let configured_path =
        format!("/v1/integration/projects/default/issues/{before}/transition/complete");
    let qualification_path =
        format!("/v1/integration/projects/{project}/issues/{qualified_issue}/transition/complete");
    let owner_before = instance.issue(&["show", &before]);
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
    let issue = instance.issue(&["create", "--title", "integration rotation event"])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let workflow = format!("/v1/integration/projects/default/issues/{issue}/workflow");
    let legacy_issue_activity = format!("/v1/issues/{issue}/activity");
    assert_eq!(get(url, &legacy_issue_activity, &old).status(), 403);
    let issue_activity = format!("/v1/projects/default/issues/{issue}/activity");
    let qualified = format!("/v1/projects/{project}/activity");
    assert_eq!(get(url, &workflow, &old).status(), 200);
    let (mut issue_stream, _) = read_sse(get(url, &issue_activity, &old));
    let (mut queue_stream, _) = read_sse(get(url, "/v1/activity", &old));
    let (mut qualified_stream, token) = read_sse(get(url, &qualified, &old));
    let token = token.expect("qualified snapshot token");

    let responses = thread::scope(|scope| {
        let left = scope.spawn(|| update(url, owner, "rotate", &a["version"]));
        let right = scope.spawn(|| update(url, owner, "rotate", &a["version"]));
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
    assert_ne!(next["version"], a["version"]);
    assert_ne!(next["credential_id"], a["credential_id"]);
    assert_eq!(next["integration_id"], a["integration_id"]);
    assert_eq!(update(url, owner, "rotate", &a["version"]).status(), 409);
    let current: Value = get(url, GRANT_PATH, owner).json().unwrap();
    assert_eq!(current, grant);
    assert_eq!(get(url, &workflow, &old).status(), 403);
    assert_eq!(get(url, &workflow, replacement).status(), 200);
    assert_eq!(get(url, &issue_activity, &old).status(), 403);
    assert_eq!(get(url, "/v1/activity", &old).status(), 403);
    assert_eq!(get(url, &qualified, &old).status(), 403);
    assert_eq!(get(url, &qualified, replacement).status(), 200);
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

    let _ = instance.issue(&["comment", &issue, "--blind", "--body", "after key rotation"]);
    let qualified_owner = in_ops(&["show", "1"]);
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

    let revoked: Value = update(url, owner, "revoke", &next["version"])
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(
        update(url, owner, "revoke", &revoked["version"])
            .json::<Value>()
            .unwrap(),
        revoked
    );
    assert_eq!(get(url, &workflow, replacement).status(), 403);
    assert_eq!(get(url, &qualified, replacement).status(), 403);
    let (_, third) = register_actor_with(
        instance.instance_cli(),
        url,
        owner,
        "tracer",
        &root.path().join("integration-c"),
    );
    assert_eq!(get(url, &workflow, &third).status(), 403);
    assert_eq!(get(url, &qualified, &third).status(), 403);
    grant_actor_projects_with(url, owner, "tracer", &["default"]);
    assert_eq!(get(url, &workflow, &third).status(), 200);
    assert_eq!(get(url, &qualified, &third).status(), 403);
    stop(server);
    let db = Connection::open(instance.database()).unwrap();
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
            (before, a["credential_id"].as_str().unwrap().to_owned()),
            (
                qualified_issue,
                next["credential_id"].as_str().unwrap().to_owned()
            ),
        ]
    );
    let raw = fs::read(instance.database()).unwrap();
    for key in [&old, replacement, &third] {
        assert!(
            !raw.windows(key.len())
                .any(|window| window == key.as_bytes())
        );
    }
}

fn create_operations_project(instance: &NamedInstance) -> &'static str {
    let settings = success(
        instance
            .cli()
            .args(["--project", "work/default", "project", "show"]),
    );
    let workflow = settings["default_workflow_id"].as_str().unwrap();
    let definition = success(instance.instance_cli().args(["workflow", "show", workflow]));
    success(instance.cli().args([
        "project",
        "create",
        "work/ops",
        "--name",
        "Operations",
        "--workflow-id",
        workflow,
        "--workflow-revision",
        &definition["revision"].to_string(),
    ]));
    "ops"
}

#[test]
fn restoring_a_pre_rotation_backup_never_reactivates_either_bearer() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = &instance.owner;
    let (one, old) = register_actor_with(
        instance.instance_cli(),
        url,
        owner,
        "tracer",
        &root.path().join("integration-a"),
    );
    grant_actor_projects_with(url, owner, "tracer", &["default"]);
    stop(server);
    let bundle = root.path().join("before-rotation");
    success(&mut instance.backup(&bundle));
    let (server, source) = instance.reopen();
    let b: Value = update(&source.url, &source.owner, "rotate", &one["version"])
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let replacement = b["bearer"].as_str().unwrap();
    assert_eq!(get(&source.url, "/v1/activity", &old).status(), 403);
    assert_eq!(get(&source.url, "/v1/activity", replacement).status(), 200);
    stop(server);
    let restored = root.path().join("restored");
    success(
        super::deployment::maintenance("restore")
            .arg(&bundle)
            .arg(&restored),
    );
    let (server, instance) = NamedInstance::open(restored, "work", source.owner);
    let url = &instance.url;
    let owner = &instance.owner;
    let restored_version = version(url, owner);
    assert_eq!(restored_version["credential_id"], Value::Null);
    assert_ne!(restored_version["version"], b["version"]);
    let status: Value = get(url, "/v1/restore", owner)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    for key in [&old, replacement] {
        assert_eq!(get(url, "/v1/activity", key).status(), 403);
    }
    assert_eq!(
        update(url, owner, "register", &version(url, owner)["version"]).status(),
        409
    );
    assert!(
        post(
            &format!("{url}/v1/restore"),
            owner,
            json!({"restore_id":status["restore_id"],"original_fenced":true})
        )
        .status()
        .is_success()
    );
    for key in [&old, replacement] {
        assert_eq!(get(url, "/v1/activity", key).status(), 403);
    }
    let (_, fresh) = register_actor_with(
        instance.instance_cli(),
        url,
        owner,
        "tracer",
        &root.path().join("integration-c"),
    );
    assert_eq!(get(url, "/v1/activity", &fresh).status(), 403);
    grant_actor_projects_with(url, owner, "tracer", &["default"]);
    assert_eq!(get(url, "/v1/activity", &fresh).status(), 200);
    stop(server);
}

#[test]
fn restore_invalidates_even_an_inactive_source_observation_and_refuses_env_fallback() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = &instance.owner;
    let (created, _) = register_actor_with(
        instance.instance_cli(),
        url,
        owner,
        "tracer",
        &root.path().join("integration-before-revoke"),
    );
    let revoked: Value = update(url, owner, "revoke", &created["version"])
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let inactive = revoked["version"].clone();
    assert!(revoked["credential_id"].is_null());
    stop(server);
    let bundle = root.path().join("inactive-backup");
    let restored = root.path().join("inactive-restore");
    instance.restore_copy(&bundle, &restored);
    let (server, instance) = NamedInstance::open(restored.clone(), "work", instance.owner);
    let url = &instance.url;
    let owner = &instance.owner;
    let hold: Value = get(url, "/v1/restore", owner).json().unwrap();
    post(
        &format!("{url}/v1/restore"),
        owner,
        json!({"restore_id":hold["restore_id"],"original_fenced":true}),
    )
    .error_for_status()
    .unwrap();
    let renewed = version(url, owner)["version"].clone();
    assert_ne!(inactive, renewed);
    assert_eq!(update(url, owner, "register", &inactive).status(), 409);
    let inactive_state = inactive.as_str().unwrap().split('.').nth(1).unwrap();
    let mut parts: Vec<_> = renewed.as_str().unwrap().split('.').collect();
    parts[1] = inactive_state;
    let stale_branch = json!(parts.join("."));
    assert_eq!(update(url, owner, "register", &stale_branch).status(), 409);
    assert!(version(url, owner)["credential_id"].is_null());
    assert_eq!(update(url, owner, "register", &Value::Null).status(), 409);
    let (registered, _) = register_actor_with(
        instance.instance_cli(),
        url,
        owner,
        "tracer",
        &root.path().join("integration-after-restore"),
    );
    assert!(registered["credential_id"].is_string());
    assert_ne!(registered["version"], renewed);
    stop(server);

    let mut denied = Process(
        command()
            .env("SHUNT_SERVER_SEED", SEED)
            .env("SHUNT_EXTERNAL_KEY", EXTERNAL)
            .args(["serve", "--listen", "127.0.0.1:0", "--deployment"])
            .arg(&restored)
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

#[test]
fn named_integrations_isolate_grants_and_share_only_eligible_routes() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = &instance.owner;
    let (ci_key, ci) = register_actor_with(
        instance.instance_cli(),
        url,
        owner,
        "ci",
        &root.path().join("ci.key"),
    );
    let (review_key, review) = register_actor_with(
        instance.instance_cli(),
        url,
        owner,
        "review",
        &root.path().join("review.key"),
    );
    assert_ne!(ci_key["integration_id"], review_key["integration_id"]);
    assert_eq!(get(url, "/v1/activity", &ci).status(), 403);
    assert_eq!(get(url, "/v1/activity", &review).status(), 403);

    let ops = create_operations_project(&instance);
    let ci_grant = grant_actor_projects_with(url, owner, "ci", &["default", ops]);
    let review_grant = grant_actor_projects_with(url, owner, "review", &["default"]);
    assert_ne!(ci_grant["version"], review_grant["version"]);
    let ops_activity = format!("/v1/projects/{ops}/activity");
    assert_eq!(get(url, &ops_activity, &review).status(), 403);

    instance.set_policy(
        1,
        r#"package shunt.routing
destination := {"kind":"external_actor","actor":"ci"} if input.issue.task == "CI only"
destination := {"kind":"external_actor","actor":"review"} if input.issue.task == "Review only"
destination := {"kind":"any_actor"} if input.issue.task == "Either actor"
"#,
    );
    let create = |project, title| {
        success(
            instance
                .cli()
                .env("SHUNT_PROJECT", format!("work/{project}"))
                .args(["issue", "create", "--title", title]),
        )["issue_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let ci_only = create("default", "CI only");
    let review_only = create("default", "Review only");
    let either = create("default", "Either actor");
    let ops_only = create(ops, "Either actor");

    let snapshot = |path: &str, actor_key: &str| {
        let mut stream = BufReader::new(get(url, path, actor_key).error_for_status().unwrap());
        let packet = frame(&mut stream);
        assert_eq!(packet["type"], "snapshot");
        packet["issues"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["issue_id"].as_str().unwrap().to_owned())
            .collect::<std::collections::BTreeSet<_>>()
    };
    // Zero selects the earliest permitted replay. An actual saved cursor
    // from before the current project grant is not reusable.
    assert_eq!(get(url, "/v1/activity?after=0", &ci).status(), 200);
    assert_eq!(get(url, "/v1/activity?after=1", &ci).status(), 409);

    let default_activity = "/v1/activity?snapshot=true";
    wait_until_named("CI and review actor audiences", || {
        snapshot(default_activity, &ci) == [ci_only.clone(), either.clone()].into()
            && snapshot(default_activity, &review) == [review_only.clone(), either.clone()].into()
            && snapshot(&ops_activity, &ci) == [ops_only.clone()].into()
    });

    let qualified_default = "/v1/projects/default/activity";
    let (_, ci_cursor) = read_sse(get(url, qualified_default, &ci));
    assert_eq!(
        http()
            .get(format!("{url}{qualified_default}"))
            .bearer_auth(&review)
            .header(
                "last-event-id",
                ci_cursor.expect("CI qualified snapshot cursor")
            )
            .send()
            .unwrap()
            .status(),
        422
    );
    let complete = |actor_key: &str, issue: &str| {
        let observed = instance.issue(&["show", issue]);
        post(
            &format!("{url}/v1/integration/projects/default/issues/{issue}/transition/complete"),
            actor_key,
            json!({"base_version":observed["version"],"workflow_revision":observed["workflow_revision"]}),
        )
    };
    assert_eq!(complete(&review, &ci_only).status(), 403);
    complete(&review, &either).error_for_status().unwrap();
    wait_until_named("shared issue leaves both actor queues", || {
        snapshot(default_activity, &ci) == [ci_only.clone()].into()
            && snapshot(default_activity, &review) == [review_only.clone()].into()
    });

    let revoke = |actor, expected: &Value| {
        http()
            .put(format!("{url}/v1/integrations/{actor}/key"))
            .bearer_auth(owner)
            .json(&json!({"operation":"revoke","expected":expected}))
            .send()
            .unwrap()
    };
    assert_eq!(revoke("review", &ci_key["version"]).status(), 409);
    assert_eq!(
        http()
            .put(format!("{url}/v1/integrations/review/grant"))
            .bearer_auth(owner)
            .json(&json!({"expected":ci_grant["version"],"grant":{"scope":"revoked"}}))
            .send()
            .unwrap()
            .status(),
        409
    );

    revoke("ci", &ci_key["version"]).error_for_status().unwrap();
    assert_eq!(get(url, "/v1/activity", &ci).status(), 403);
    assert_eq!(snapshot(default_activity, &review), [review_only].into());
    assert_eq!(
        get(url, "/v1/integrations/review/key", owner)
            .json::<Value>()
            .unwrap(),
        review_key
    );
    assert_eq!(
        get(url, "/v1/integrations/review/grant", owner)
            .json::<Value>()
            .unwrap(),
        review_grant
    );
    assert_eq!(
        get(url, "/v1/integrations/ci/grant", owner)
            .json::<Value>()
            .unwrap()["scope"],
        "revoked"
    );
    stop(server);
    let event: (String, String) = Connection::open(instance.database()).unwrap().query_row(
        "SELECT actor,external_credential_id FROM activity WHERE issue_id=? AND kind='issue_transitioned'",
        [&either],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!(
        event,
        (
            "external:review".into(),
            review_key["credential_id"].as_str().unwrap().to_owned()
        )
    );
}

#[test]
fn workflow_transition_checks_named_actor_even_on_shared_route() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = &instance.owner;
    let (_, ci) = register_actor_with(
        instance.instance_cli(),
        url,
        owner,
        "ci",
        &root.path().join("ci.key"),
    );
    let (_, review) = register_actor_with(
        instance.instance_cli(),
        url,
        owner,
        "review",
        &root.path().join("review.key"),
    );
    grant_actor_projects_with(url, owner, "ci", &["default"]);
    grant_actor_projects_with(url, owner, "review", &["default"]);

    let settings: Value = get(url, "/v1/projects/default/pickup", owner)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let workflow = settings["default_workflow_id"].as_str().unwrap();
    let path = format!("/v1/workflows/{workflow}");
    let mut definition: Value = get(url, &path, owner)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert!(definition["transitions"][0]["actors"].is_null());
    definition["transitions"][0]["actors"] = json!([
        {"kind":"external","name":"staging-ci"},
        {"kind":"external","name":"ci"}
    ]);
    let updated: Value = http()
        .put(format!("{url}{path}"))
        .bearer_auth(owner)
        .json(&definition)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(
        updated["transitions"][0]["actors"],
        json!([{"kind":"external","name":"ci"},{"kind":"external","name":"staging-ci"}])
    );
    stop(server);

    let (server, instance) = instance.reopen();
    let url = &instance.url;
    let owner = &instance.owner;
    assert_eq!(
        get(url, &path, owner)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        updated
    );
    instance.set_policy(
        1,
        r#"package shunt.routing
destination := {"kind":"any_actor"}
"#,
    );
    let created = instance.issue(&["create", "--title", "CI sign-off"]);
    let issue = created["issue_id"].as_str().unwrap();
    let shared_activity = "/v1/activity?snapshot=true";
    wait_until_named("shared route visible to both named actors", || {
        [&ci, &review].into_iter().all(|key| {
            let snapshot = frame(&mut BufReader::new(
                get(url, shared_activity, key).error_for_status().unwrap(),
            ));
            snapshot["issues"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["issue_id"] == issue)
        })
    });

    let observed = instance.issue(&["show", issue]);
    let complete = |key| {
        post(
            &format!("{url}/v1/integration/projects/default/issues/{issue}/transition/complete"),
            key,
            json!({"base_version":observed["version"],"workflow_revision":observed["workflow_revision"]}),
        )
    };
    let denied = complete(&review);
    assert_eq!(denied.status(), 409, "{denied:?}");
    assert!(
        denied
            .text()
            .unwrap()
            .contains("action unavailable for this actor and state")
    );
    assert_eq!(
        instance.issue(&["show", issue])["version"],
        observed["version"]
    );
    complete(&ci).error_for_status().unwrap();
    stop(server);
}
