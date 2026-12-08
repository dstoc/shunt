use super::deployment::{NamedInstance, success};
use super::integration_key::register_actor_with;
use super::*;

fn get(instance: &NamedInstance, key: &str, path: &str) -> reqwest::blocking::Response {
    http()
        .get(format!("{}{path}", instance.url))
        .bearer_auth(key)
        .send()
        .unwrap()
}

fn update(instance: &NamedInstance, desired: Value) {
    let path = "/v1/integrations/reader/grant";
    let existing: Value = get(instance, &instance.owner, path)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    http()
        .put(format!("{}{path}", instance.url))
        .bearer_auth(&instance.owner)
        .json(&json!({"expected":existing["version"],"grant":desired}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
}

fn view(instance: &NamedInstance, key: &str, path: &str) -> Value {
    get(instance, key, path)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap()
}

fn project(instance: &NamedInstance, id: &str) {
    let current = view(instance, &instance.owner, "/v1/projects/default/pickup");
    let workflow = view(
        instance,
        &instance.owner,
        &format!(
            "/v1/workflows/{}",
            current["default_workflow_id"].as_str().unwrap()
        ),
    );
    super::quarantine::post(&format!("{}/v1/projects",instance.url),&instance.owner,
        json!({"id":id,"name":id,"workflow_id":workflow["id"],"workflow_revision":workflow["revision"]}))
        .error_for_status().unwrap();
}

fn selected(projects: &[&str], capabilities: &[&str]) -> Value {
    json!({"scope":"selected","project_ids":projects,"capabilities":capabilities})
}

#[test]
fn scoped_shared_reads_are_independent_and_use_current_grants() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    project(&instance, "ops");
    project(&instance, "peer");
    let set_up = |slug: &str, title| {
        success(instance.cli().args([
            "--project",
            &format!("work/{slug}"),
            "issue",
            "create",
            "--title",
            title,
        ]))
    };

    let ops = set_up("ops", "Visible title");
    let hidden = set_up("peer", "Secret sibling title");
    let hidden_uuid = hidden["issue_id"].as_str().unwrap();
    let scope = "/v1/projects/ops/issues/1";
    let (credentials, integration) = register_actor_with(
        instance.instance_cli(),
        &instance.url,
        &instance.owner,
        "reader",
        &root.path().join("reader.key"),
    );
    let grant = &["read-projects", "read-issues", "read-artifacts"][..];
    let cli = |key: &str| {
        let mut cli = instance.cli();
        cli.env("SHUNT_API_KEY", key)
            .env("SHUNT_PROJECT", "work/ops");
        cli
    };

    // Attach and edit ordinary data before granting authority. No routing policy
    // is installed, so no read can be authorized by an actor route.
    let labels = success(cli(&instance.owner).args([
        "issue",
        "label",
        "add",
        "1",
        "test-label",
        "--base-version",
        "1",
    ]));
    let first = success(cli(&instance.owner).args([
        "issue",
        "comment",
        "1",
        "--body",
        "First body",
        "--base-version",
        &labels["version"].as_i64().unwrap().to_string(),
    ]));
    let original = first["issue_version"].as_i64().unwrap().to_string();
    let edit = success(cli(&instance.owner).args([
        "issue",
        "comment-edit",
        "1",
        &original,
        "--body",
        "Edited body",
        "--base-revision",
        "1",
    ]));
    let original_file = root.path().join("first.txt");
    let folder = root.path().join("fixture-dir");
    std::fs::write(&original_file, b"original bytes").unwrap();
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("member.txt"), b"folder member bytes").unwrap();
    let artifact1 = success(cli(&instance.owner).args([
        "artifact",
        "attach",
        "1",
        "proof",
        "--file",
        original_file.to_str().unwrap(),
        "--base-version",
        &edit["issue_version"].as_i64().unwrap().to_string(),
    ]));
    let artifact2 = success(cli(&instance.owner).args([
        "artifact",
        "attach",
        "1",
        "proof",
        "--folder",
        folder.to_str().unwrap(),
        "--base-version",
        &artifact1["issue_version"].as_i64().unwrap().to_string(),
    ]));
    let version_id = artifact2["version_id"].as_str().unwrap();
    let member = format!("{scope}/folders/{version_id}/member?path=member.txt");

    let peer_alias = success(instance.cli().args([
        "--project",
        "work/peer",
        "issue",
        "create",
        "--title",
        "Alias for the sibling",
        "--duplicate-of",
        "1",
    ]));
    let link = instance
        .cli()
        .args(["issue", "block", "work/peer/2", "work/ops/1"])
        .output()
        .unwrap();
    assert!(link.status.success(), "{link:?}");

    update(&instance, selected(&["ops"], &["read-projects"]));
    let projects = success(cli(&integration).args(["project", "list"]));
    assert_eq!(projects["items"].as_array().unwrap().len(), 1);
    assert_eq!(projects["items"][0]["id"], "ops");
    assert_eq!(
        success(cli(&integration).args(["project", "show"]))["project_id"],
        "ops"
    );
    assert_eq!(
        get(&instance, &integration, "/v1/projects/peer/pickup").status(),
        403
    );
    assert_eq!(get(&instance, &integration, scope).status(), 403);
    assert_eq!(get(&instance, &integration, &member).status(), 403);

    update(&instance, selected(&["ops"], &["read-issues"]));
    assert_eq!(get(&instance, &integration, "/v1/projects").status(), 403);
    assert_eq!(get(&instance, &integration, &member).status(), 403);
    let listing = success(cli(&integration).args(["issue", "list", "--json"]));
    assert_eq!(listing["items"].as_array().unwrap().len(), 1);
    let issue = success(cli(&integration).args(["issue", "show", "1"]));
    assert_eq!(issue["issue_id"], ops["issue_id"]);
    assert_eq!(issue["labels"], json!(["test-label"]));
    assert!(issue.get("run").is_none() && issue.get("transition_evidence").is_none());
    assert!(!issue.to_string().contains(hidden_uuid));
    assert_eq!(issue["blocked_by"], json!([]));
    assert_eq!(issue["blocked_by_truncated"], false);
    update(&instance, selected(&["ops", "peer"], &["read-issues"]));
    let shown = success(cli(&integration).args(["issue", "show", "1"]));
    assert_eq!(
        shown["blocked_by"],
        json!([{
            "issue_id":peer_alias["issue_id"],"canonical_issue_id":hidden["issue_id"],
        }])
    );
    let peer = success(cli(&integration).args(["issue", "show", "work/peer/2"]));
    assert_eq!(peer["blocks"], json!([ops["issue_id"]]));
    update(&instance, selected(&["ops"], &["read-issues"]));
    for wrong in [
        format!("/v1/projects/ops/issues/{hidden_uuid}"),
        "/v1/projects/peer/issues/1".into(),
    ] {
        assert!(
            get(&instance, &integration, &wrong)
                .status()
                .is_client_error()
        );
    }
    assert_eq!(
        success(cli(&integration).args(["issue", "label", "list", "1"]))["labels"],
        json!(["test-label"])
    );
    let notes = success(cli(&integration).args(["issue", "comments", "1"]));
    assert_eq!(notes["items"][0]["body"], "Edited body");
    assert_eq!(notes["items"][0]["revision"], 2);
    assert!(notes["items"][0].get("sequence").is_none());
    let history = success(cli(&integration).args(["issue", "comment-history", "1", &original]));
    assert_eq!(history["items"][0]["body"], "First body");
    let denied = cli(&integration)
        .args([
            "issue",
            "label",
            "add",
            "1",
            "blocked",
            "--base-version",
            "1",
        ])
        .output()
        .unwrap();
    assert!(!denied.status.success());

    update(&instance, selected(&["ops"], &["read-artifacts"]));
    assert_eq!(get(&instance, &integration, scope).status(), 403);
    let versions = success(cli(&integration).args(["artifact", "show", "1", "proof", "--json"]));
    assert_eq!(versions["current"]["version"], 2);
    assert_eq!(versions["history"][0]["version"], 1);
    let fetched = root.path().join("downloaded");
    let outcome = cli(&integration)
        .args([
            "artifact",
            "get",
            "1",
            "proof",
            "--version",
            "1",
            "--out",
            fetched.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(outcome.status.success(), "{outcome:?}");
    assert_eq!(std::fs::read(fetched).unwrap(), b"original bytes");
    assert_eq!(
        get(&instance, &integration, &member)
            .bytes()
            .unwrap()
            .as_ref(),
        b"folder member bytes"
    );
    assert_eq!(
        get(
            &instance,
            &integration,
            &format!("/v1/projects/peer/issues/1/folders/{version_id}/member?path=member.txt")
        )
        .status(),
        403
    );

    let paused = success(cli(&instance.owner).args(["project", "pause", "--base-revision", "1"]));
    assert!(paused["paused"].as_bool().unwrap());
    let archived =
        success(cli(&instance.owner).args(["project", "archive", "--base-revision", "1"]));
    assert!(archived["archived"].as_bool().unwrap());
    assert_eq!(get(&instance, &integration, &member).status(), 200);

    let rotated: Value = http()
        .put(format!("{}/v1/integrations/reader/key", instance.url))
        .bearer_auth(&instance.owner)
        .json(&json!({"operation":"rotate","expected":credentials["version"]}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let rotated_key = rotated["bearer"].as_str().unwrap();
    assert_eq!(get(&instance, &integration, &member).status(), 403);
    assert_eq!(get(&instance, rotated_key, &member).status(), 200);
    update(&instance, selected(&["ops"], grant));
    project(&instance, "later");
    assert_eq!(
        get(&instance, rotated_key, "/v1/projects/later/pickup").status(),
        403
    );
    update(&instance, json!({"scope":"all","capabilities":grant}));
    assert_eq!(
        get(&instance, rotated_key, "/v1/projects/later/pickup").status(),
        200
    );
    project(&instance, "future");
    assert_eq!(
        get(&instance, rotated_key, "/v1/projects/future/pickup").status(),
        200
    );
    assert_eq!(get(&instance, rotated_key, scope).status(), 200);
    update(&instance, selected(&["peer"], grant));
    assert_eq!(get(&instance, rotated_key, &member).status(), 403);
    assert_eq!(get(&instance, rotated_key, scope).status(), 403);
    update(&instance, json!({"scope":"revoked"}));
    assert_eq!(get(&instance, rotated_key, "/v1/projects").status(), 403);
}

#[test]
fn a_project_read_grant_does_not_cross_instance_boundaries() {
    use super::deployment::maintenance;
    use super::restore::stop_server;
    let root = tempfile::tempdir().unwrap();
    let (server, work) = NamedInstance::start(root.path(), "work");
    let (_, integration) = register_actor_with(
        work.instance_cli(),
        &work.url,
        &work.owner,
        "reader",
        &root.path().join("reader.key"),
    );
    update(
        &work,
        json!({"scope":"all","capabilities":["read-projects","read-issues","read-artifacts"]}),
    );
    stop_server(server);
    let created = maintenance("create")
        .arg("--deployment")
        .arg(root.path().join("deployment"))
        .args(["lab", "--owner", "alice"])
        .output()
        .unwrap();
    assert!(created.status.success(), "{created:?}");
    let (_server, work) = work.reopen();
    assert_eq!(get(&work, &integration, "/v1/projects").status(), 200);
    let lab = format!("{}/instances/lab/v1/projects", work.origin);
    assert_eq!(
        http()
            .get(&lab)
            .bearer_auth(&work.owner)
            .send()
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        http()
            .get(&lab)
            .bearer_auth(&integration)
            .send()
            .unwrap()
            .status(),
        403
    );
}
