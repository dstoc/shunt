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
    grant_artifacts(&instance, &[]);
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
        false
    );
    let read = json!({"project":"default","issue":"1","name":"Review","version":1});
    assert_eq!(
        call(&url, "read_issue_artifact", read.clone())["isError"],
        false
    );
    let file = json!({"project":"default","issue":"1","base_version":version+1,
        "name":"sample","request_id":Uuid::new_v4(),"artifact":{"kind":"file","content_base64":"AP8="}});
    let receipt = call(&url, tool, file);
    assert_eq!(
        receipt["structuredContent"]["issue_version"],
        version + 2,
        "{receipt}"
    );
    let bytes = call(
        &url,
        "read_issue_artifact",
        json!({"project":"default","issue":"1","name":"sample","version":1}),
    );
    assert_eq!(bytes["content"][1]["resource"]["blob"], "AP8=", "{bytes}");
    instance.set_policy(
        2,
        "package shunt.routing\ndestination := {\"kind\":\"external_actor\",\"actor\":\"other\"}",
    );
    assert_eq!(call(&url, "read_issue_artifact", read)["isError"], true);
    assert_eq!(call(&url, tool, args)["isError"], true);
}

#[test]
fn mcp_entry_point_reads_exact_artifact_content_with_project_grant() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use ring::digest::{SHA256, digest};

    const TOOL: &str = "read_issue_artifact";
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let (_, key) = register_actor_with(
        instance.instance_cli(),
        &instance.url,
        &instance.owner,
        "ci",
        &root.path().join("ci.key"),
    );
    let target = "work/default/1";
    let id = instance.issue(&["create", "--title", "Versioned artifacts"]);
    let other = instance.issue(&["create", "--title", "Unrelated issue"]);
    let attach_inline = |name, flag, content: &str, version| {
        use std::io::Write as _;
        let mut cli = instance.cli();
        cli.args(["artifact", "attach", target, name, flag]);
        if flag != "--text" {
            return success(cli.args([content, "--base-version", version]));
        }
        let mut child = cli
            .args(["--base-version", version])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(content.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let attach_path = |name, flag, path: &Path, version| {
        success(
            instance
                .cli()
                .args(["artifact", "attach", target, name, flag])
                .arg(path)
                .args(["--base-version", version]),
        )
    };

    let text_v1 = attach_inline("report", "--text", "line one\nline two", "1");
    attach_inline("report", "--text", "replacement", "2");
    attach_inline("link", "--link", "http://example.invalid/reference", "3");
    attach_inline(
        "pr",
        "--pull-request",
        "https://example.invalid/pull/42",
        "4",
    );
    let large_text = "λ".repeat(4600);
    attach_inline("long.txt", "--text", &large_text, "5");
    let data: Vec<u8> = (0..64 * 1024).map(|i| ((i * 31) % 256) as u8).collect();
    let input = root.path().join("input.bin");
    fs::write(&input, &data).unwrap();
    attach_path("Proof/unsafe", "--file", &input, "6");
    let folder = root.path().join("folder-input");
    fs::create_dir_all(folder.join("files")).unwrap();
    fs::write(folder.join("files/data.bin"), &data[..257]).unwrap();
    fs::write(folder.join("empty"), []).unwrap();
    attach_path("bundle", "--folder", &folder, "7");

    let (_adapter, url) = start(&instance, root.path(), &key);
    let read =
        |name, version| json!({"project":"default","issue":"1","name":name,"version":version});
    let assert_error = |args| {
        let result = call(&url, TOOL, args);
        assert_eq!(result["isError"], true, "{result}");
        assert!(result.get("structuredContent").is_none(), "{result}");
        assert_eq!(result["content"].as_array().unwrap().len(), 1);
    };
    grant_artifacts(&instance, &["read-issues"]);
    assert_error(read("report", 1));
    grant_artifacts(&instance, &["read-artifacts"]);

    let old = call(&url, TOOL, read("report", 1));
    assert_eq!(old["isError"], false, "{old}");
    assert_eq!(
        old["structuredContent"]["version_id"],
        text_v1["version_id"]
    );
    assert_eq!(old["structuredContent"]["text"], "line one\nline two");
    assert_eq!(old["content"].as_array().unwrap().len(), 1);
    assert_eq!(
        call(&url, TOOL, read("report", 2))["structuredContent"]["text"],
        "replacement"
    );
    for (name, kind, expected) in [
        ("link", "link", "http://example.invalid/reference"),
        ("pr", "pull_request", "https://example.invalid/pull/42"),
    ] {
        let result = call(&url, TOOL, read(name, 1));
        assert_eq!(result["isError"], false, "{result}");
        assert_eq!(result["structuredContent"]["kind"], kind, "{result}");
        assert_eq!(result["structuredContent"]["url"], expected, "{result}");
    }

    let check_blob = |args: Value, expected: &[u8]| {
        let result = call(&url, TOOL, args);
        assert_eq!(result["isError"], false, "{}", result["structuredContent"]);
        assert_eq!(result["content"].as_array().unwrap().len(), 2);
        let metadata = &result["structuredContent"];
        let text = result["content"][0]["text"].as_str().unwrap();
        assert_eq!(serde_json::from_str::<Value>(text).unwrap(), *metadata);
        let content = &result["content"][1];
        assert_eq!(content["type"], "resource");
        let resource = &content["resource"];
        assert_eq!(resource["uri"], metadata["uri"]);
        assert_eq!(resource["mimeType"], metadata["content_type"]);
        assert!(
            resource["uri"]
                .as_str()
                .unwrap()
                .starts_with("shunt://artifact/")
        );
        let blob = resource["blob"].as_str().unwrap();
        assert!(
            STANDARD.decode(blob).unwrap() == expected,
            "incorrect embedded bytes"
        );
        if !blob.is_empty() {
            assert!(!metadata.to_string().contains(blob));
            assert!(!text.contains(blob));
        }
        assert_eq!(metadata["size"], expected.len());
        assert_eq!(metadata["sha256"], hex::encode(digest(&SHA256, expected)));
        metadata.clone()
    };
    assert_eq!(
        check_blob(read("long.txt", 1), large_text.as_bytes())["filename"],
        "long.txt"
    );
    let file = check_blob(read("Proof/unsafe", 1), &data);
    assert!(!file["filename"].as_str().unwrap().contains('/'));

    let manifest = call(&url, TOOL, read("bundle", 1));
    assert_eq!(manifest["isError"], false, "{manifest}");
    assert_eq!(manifest["content"].as_array().unwrap().len(), 1);
    assert_eq!(manifest["structuredContent"]["entries"][0]["path"], "empty");
    let entry = &manifest["structuredContent"]["entries"][1];
    assert_eq!(entry["path"], "files/data.bin");
    let mut member = read("bundle", 1);
    member["member_path"] = json!("files/data.bin");
    let metadata = check_blob(member.clone(), &data[..257]);
    assert_eq!(metadata["sha256"], entry["sha256"]);
    assert_eq!(metadata["filename"], "data.bin");
    let mut empty = member.clone();
    empty["member_path"] = json!("empty");
    check_blob(empty, b"");

    let uuid = id["issue_id"].as_str().unwrap();
    let unrelated = other["issue_id"].as_str().unwrap();
    for invalid in [
        json!({"project":"other","issue":uuid,"name":"report","version":1}),
        json!({"project":"default","issue":unrelated,"name":"report","version":1}),
        json!({"project":"default","issue":uuid,"name":"report"}),
        read("report", 3),
        json!({"project":"default","issue":uuid,"name":"bundle","version":1,"member_path":"../files/data.bin"}),
        json!({"project":"default","issue":uuid,"name":"bundle","version":1,"member_path":"missing.bin"}),
        json!({"project":"default","issue":uuid,"name":"report","version":1,"member_path":"empty"}),
    ] {
        assert_error(invalid);
    }
    grant_artifacts(&instance, &[]);
    assert_error(member);
    assert_error(read("Proof/unsafe", 1));
}
