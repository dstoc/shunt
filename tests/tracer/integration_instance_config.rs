use super::deployment::{NamedInstance, success};
use super::integration_key::register_actor_with;
use super::*;
use reqwest::blocking::Response;

fn read(instance: &NamedInstance, key: &str, path: &str) -> Response {
    http()
        .get(format!("{}{path}", instance.url))
        .bearer_auth(key)
        .send()
        .unwrap()
}

fn put(instance: &NamedInstance, key: &str, path: &str, body: &Value) -> Response {
    http()
        .put(format!("{}{path}", instance.url))
        .bearer_auth(key)
        .json(body)
        .send()
        .unwrap()
}

fn json_res(response: Response) -> Value {
    let status = response.status();
    let body = response.text().unwrap();
    assert!(status.is_success(), "{status}: {body}");
    serde_json::from_str(&body).unwrap()
}

#[test]
fn instance_configuration_grants_are_independent_and_survive_backup_as_history_only() {
    let root = TempDir::new().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let other_root = TempDir::new().unwrap();
    let (_other, other) = NamedInstance::start(other_root.path(), "other");
    let (actor, key) = register_actor_with(
        instance.instance_cli(),
        &instance.url,
        &instance.owner,
        "configurator",
        &root.path().join("integration.key"),
    );
    assert!(actor["integration_id"].is_string());
    let grant_path = "/v1/integrations/configurator/grant";
    let version = || {
        json_res(read(&instance, &instance.owner, grant_path))["version"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let grant = |caps: &[&str]| {
        let response = instance
            .instance_cli()
            .args([
                "integration",
                "grant",
                "set",
                "configurator",
                "--no-projects",
                "--base-version",
                &version(),
            ])
            .args(caps.iter().flat_map(|cap| ["--capability", *cap]))
            .output()
            .unwrap();
        assert!(response.status.success(), "{response:?}");
        let body: Value = serde_json::from_slice(&response.stdout).unwrap();
        assert_eq!(body["scope"], "no_projects");
        assert_eq!(body["project_ids"], json!([]));
    };
    let commands = || {
        let mut cli = instance.instance_cli();
        cli.env("SHUNT_API_KEY", &key);
        cli
    };
    let starter_list = success(instance.instance_cli().args(["workflow", "list"]));
    let starter = &starter_list["items"][0];
    let starter_url = format!("/v1/workflows/{}", starter["id"].as_str().unwrap());
    let current_policy = success(instance.instance_cli().args(["routing", "show"]));
    let post_workflow = |instance: &NamedInstance, definition: &Value| {
        http()
            .post(format!("{}/v1/workflows", instance.url))
            .bearer_auth(&key)
            .json(definition)
            .send()
            .unwrap()
    };
    let id = Uuid::new_v4().to_string();
    let state = Uuid::new_v4();
    let definition = json!({
        "id":id, "name":"Delegated configuration", "initial_state_id":state,
        "states":[{"id":state,"name":"Build","category":"active","position":0}],
        "transitions":[]
    });
    let workflow_url = format!("/v1/workflows/{id}");

    // A registered key and even an all-project grant do not authorize instance configuration.
    assert_eq!(read(&instance, &key, "/v1/workflows").status(), 403);
    assert_eq!(read(&instance, &key, "/v1/policy").status(), 403);
    json_res(put(
        &instance,
        &instance.owner,
        grant_path,
        &json!({"expected":version(),"grant":{"scope":"all"}}),
    ));
    assert_eq!(read(&instance, &key, "/v1/workflows").status(), 403);

    grant(&["read-workflows"]);
    assert_eq!(success(commands().args(["workflow", "list"])), starter_list);
    assert_eq!(read(&instance, &key, &starter_url).status(), 200);
    assert_eq!(read(&other, &key, "/v1/workflows").status(), 403);
    assert_eq!(post_workflow(&instance, &definition).status(), 403);
    assert_eq!(read(&instance, &key, "/v1/projects").status(), 403);
    assert_eq!(read(&instance, &key, "/v1/policy").status(), 403);
    assert_eq!(read(&instance, &key, grant_path).status(), 403);

    grant(&["manage-workflows"]);
    let created = json_res(post_workflow(&instance, &definition));
    let mut replacement = created.clone();
    replacement["name"] = json!("Refined workflow");
    let latest = json_res(put(&instance, &key, &workflow_url, &replacement));
    assert_eq!(latest["name"], replacement["name"]);
    assert_eq!(
        put(&instance, &key, &workflow_url, &replacement).status(),
        409
    );
    let list = success(commands().args(["workflow", "list"]));
    assert!(
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["id"] == id)
    );
    assert_eq!(read(&instance, &key, "/v1/policy").status(), 403);
    let retire = |workflow: &str, version: &Value| {
        http()
            .delete(format!(
                "{}{workflow}?base_revision={version}",
                instance.url
            ))
            .bearer_auth(&key)
            .send()
            .unwrap()
    };
    let in_use = retire(&starter_url, &starter["revision"]);
    assert_eq!(in_use.status(), 409);
    let reason = in_use.text().unwrap();
    assert!(
        reason.contains("workflow is still in use") && !reason.contains("default"),
        "{reason}"
    );
    assert_eq!(retire(&workflow_url, &latest["revision"]).status(), 204);
    assert_eq!(read(&instance, &key, &workflow_url).status(), 404);
    assert_eq!(
        json_res(read(
            &instance,
            &key,
            &format!("{workflow_url}?revision={}", latest["revision"])
        )),
        latest
    );

    // Installing a policy does not allow the integration to receive its resulting routes.
    grant(&["manage-routing-policy"]);
    let issue = instance.issue(&["create", "--title", "Owned work"]);
    let issue_id = issue["issue_id"].as_str().unwrap();
    let route_prefix = format!("/v1/integration/projects/default/issues/{issue_id}");
    let candidate = "package shunt.routing\ndestination := {\"kind\":\"external_actor\",\"actor\":\"configurator\"}\n";
    let policy_file = root.path().join("routing.rego");
    fs::write(&policy_file, candidate).unwrap();
    let base = current_policy["revision"].to_string();
    assert_eq!(
        success(commands().args(["routing", "show"])),
        current_policy
    );
    let invalid = put(
        &instance,
        &key,
        "/v1/policy",
        &json!({
            "base_revision": current_policy["revision"], "source":"not a Rego policy"
        }),
    );
    assert_eq!(invalid.status(), 422);
    let saved = success(
        commands()
            .args(["routing", "set", "--base-revision", &base])
            .arg(&policy_file),
    );
    assert_eq!(saved["source"], candidate);
    assert_eq!(
        saved["revision"],
        current_policy["revision"].as_i64().unwrap() + 1
    );
    assert_eq!(
        put(
            &instance,
            &key,
            "/v1/policy",
            &json!({
                "base_revision": current_policy["revision"],"source":candidate,
            })
        )
        .status(),
        409
    );

    wait_until(|| {
        instance.issue(&["show", issue_id])["route"]
            .to_string()
            .contains("configurator")
    });
    assert_eq!(
        read(&instance, &key, &format!("{route_prefix}/workflow")).status(),
        403
    );
    let observed_issue = instance.issue(&["show", issue_id]);
    let denied = super::quarantine::post(
        &format!(
            "{}/v1/projects/default/issues/{issue_id}/comments",
            instance.url
        ),
        &key,
        json!({"body":"Denied","request_id":Uuid::new_v4(),"base_version":observed_issue["version"]}),
    );
    assert_eq!(denied.status(), 403);
    let denied = super::quarantine::post(
        &format!("{}{route_prefix}/transition/complete", instance.url),
        &key,
        json!({"base_version":observed_issue["version"],"workflow_revision":observed_issue["workflow_revision"]}),
    );
    assert_eq!(denied.status(), 403);
    assert_eq!(read(&instance, &key, "/v1/workflows").status(), 403);
    assert_eq!(post_workflow(&instance, &definition).status(), 403);
    assert_eq!(
        read(&instance, &key, "/v1/projects/default/pickup").status(),
        403
    );

    // Even a project capability is inert when the grant names no projects.
    grant(&["manage-routing-policy", "read-projects"]);
    let projects = json_res(read(&instance, &key, "/v1/projects"));
    assert_eq!(projects["items"], json!([]));
    drop(server);
    let restored_path = root.path().join("restored");
    instance.restore_copy(&root.path().join("bundle"), &restored_path);
    let (_restored, restored) = NamedInstance::open(restored_path, "work", instance.owner.clone());
    assert_eq!(read(&restored, &key, "/v1/policy").status(), 403);
    assert_eq!(
        json_res(read(&restored, &restored.owner, "/v1/policy")),
        saved
    );
    assert_eq!(
        json_res(read(
            &restored,
            &restored.owner,
            &format!("{workflow_url}?revision={}", latest["revision"])
        )),
        latest
    );
    assert_eq!(
        json_res(read(&restored, &restored.owner, grant_path))["scope"],
        "revoked"
    );

    let (_reopened, source) = NamedInstance::open(
        root.path().join("deployment"),
        "work",
        instance.owner.clone(),
    );
    let current_grant = json_res(read(&source, &source.owner, grant_path));
    json_res(put(
        &source,
        &source.owner,
        grant_path,
        &json!({"expected":current_grant["version"],"grant":{"scope":"revoked"}}),
    ));
    assert_eq!(read(&source, &key, "/v1/policy").status(), 403);
}
