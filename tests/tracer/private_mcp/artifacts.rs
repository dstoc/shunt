use super::*;

#[test]
fn mcp_entry_point_reads_artifact_metadata_without_content_or_other_grants() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let (_, key) = register_actor_with(
        instance.instance_cli(),
        &instance.url,
        &instance.owner,
        "ci",
        &root.path().join("ci.key"),
    );
    let id = instance.issue(&["create", "--title", "Read artifact metadata"]);
    let id = id["issue_id"].as_str().unwrap();
    let name = "Proof/notes & results";
    let directory = root.path().join("artifact-input");
    fs::create_dir(&directory).unwrap();
    let file = directory.join("private-member.txt");
    fs::write(&file, b"private artifact content").unwrap();
    let original = success(
        instance
            .cli()
            .args(["artifact", "attach", "work/default/1", name, "--file"])
            .arg(&file)
            .args(["--base-version", "1"]),
    );
    let latest = success(
        instance
            .cli()
            .args(["artifact", "attach", "work/default/1", name, "--folder"])
            .arg(&directory)
            .args(["--base-version", "2"]),
    );
    let (_mcp, url) = start(&instance, root.path(), &key);

    let read = |tool, args| {
        let result = call(&url, tool, args);
        assert_eq!(result["isError"], false, "{result}");
        let text = result.to_string();
        for absent in [
            "manifest",
            "private-member",
            "private artifact content",
            "sha256",
        ] {
            assert!(!text.contains(absent), "{result}");
        }
        result["structuredContent"].clone()
    };
    let args = json!({"project":"default","issue":"1"});
    grant_artifacts(&instance, &["read-issues"]);
    assert_eq!(
        call(&url, "list_issue_artifacts", args.clone())["isError"],
        true
    );
    grant_artifacts(&instance, &["read-artifacts"]);

    let names = read("list_issue_artifacts", args.clone());
    assert_eq!(names["items"][0]["name"], name);
    assert_eq!(names["items"][0]["version_id"], latest["version_id"]);
    let current = read(
        "show_issue_artifact",
        json!({"project":"default","issue":id,"name":name}),
    );
    assert_eq!(current["version_id"], latest["version_id"]);
    assert_eq!(current["kind"], "folder");
    let exact = read(
        "show_issue_artifact",
        json!({"project":"default","issue":"1","name":name,"version":1}),
    );
    assert_eq!(exact["version_id"], original["version_id"]);
    assert_eq!(exact["kind"], "file");
    let history = read(
        "list_issue_artifact_versions",
        json!({"project":"default","issue":"1","name":name}),
    );
    assert_eq!(history["current"], current);
    assert_eq!(history["history"], json!([exact]));
    assert_eq!(
        call(
            &url,
            "show_issue_artifact",
            json!({"project":"default","issue":"1","name":name,"version":9})
        )["isError"],
        true
    );
    assert_eq!(call(&url, "show_issue", args.clone())["isError"], true);
    assert_eq!(
        call(
            &url,
            "list_issue_artifacts",
            json!({"project":"outside","issue":id})
        )["isError"],
        true
    );
    grant_artifacts(&instance, &[]);
    assert_eq!(call(&url, "list_issue_artifacts", args)["isError"], true);
}

fn grant_artifacts(instance: &NamedInstance, capabilities: &[&str]) {
    let path = format!("{}/v1/integrations/ci/grant", instance.url);
    let observed: Value = http()
        .get(&path)
        .bearer_auth(&instance.owner)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    http().put(&path).bearer_auth(&instance.owner)
            .json(&json!({"expected":observed["version"],"grant":{"scope":"selected","project_ids":["default"],"capabilities":capabilities}}))
            .send().unwrap().error_for_status().unwrap();
}

#[test]
fn mcp_attaches_inline_evidence_only_under_current_route_and_grant() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let mut definition = queue_definition();
    definition["transitions"][0]["actors"][0]["name"] = json!("ci");
    instance.install_default_workflow(definition);
    let (_, key) = register_actor_with(
        instance.instance_cli(),
        &instance.url,
        &instance.owner,
        "ci",
        &root.path().join("ci.key"),
    );
    let _issue = instance.issue(&["create", "--title", "Inline evidence"]);
    let (_mcp, url) = start(&instance, root.path(), &key);
    grant_artifacts(&instance, &["attach-artifacts"]);
    instance.set_policy(
        1,
        "package shunt.routing\ndestination := {\"kind\":\"external_actor\",\"actor\":\"ci\"}",
    );
    let mut version = 0;
    wait_until(|| {
        let action = call(
            &url,
            "list_routed_issue_actions",
            json!({"project":"default","issue":"1"}),
        );
        if let Some(v) = action["structuredContent"]["version"].as_i64() {
            version = v;
            true
        } else {
            false
        }
    });
    let args = json!({"project":"default","issue":"1","base_version":version,"name":"Review","request_id":Uuid::new_v4(),"artifact":{"kind":"pull_request","url":"https://example.test/pull/42"}});
    let tool = "attach_issue_artifact";
    let first = call(&url, tool, args.clone());
    assert_eq!(first["isError"], false, "{first}");
    assert_eq!(first["structuredContent"]["issue_version"], version + 1);
    assert_eq!(first["structuredContent"]["version"], 1);
    assert_eq!(call(&url, tool, args.clone()), first);
    assert_eq!(
        call(
            &url,
            "show_issue_artifact",
            json!({"project":"default","issue":"1","name":"Review"})
        )["isError"],
        true
    );
    grant_artifacts(&instance, &[]);
    assert_eq!(call(&url, tool, args)["isError"], true);
}
