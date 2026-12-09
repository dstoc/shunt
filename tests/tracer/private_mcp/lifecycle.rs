use super::*;

#[test]
fn mcp_lifecycle_grants_and_versions_do_not_imply_read_access() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let (_, key) = register_actor_with(
        instance.instance_cli(),
        &instance.url,
        &instance.owner,
        "ci",
        &root.path().join("ci.key"),
    );
    let created = success(instance.cli().args([
        "--project",
        "work/default",
        "issue",
        "create",
        "--title",
        "Known work",
    ]));
    let (_mcp, url) = start(&instance, root.path(), &key);
    let args =
        |version| json!({"project":"default","issue":created["issue_id"],"base_version":version});
    let status = |name, input, expected| {
        let r = call(&url, name, input);
        assert_eq!(r["isError"], true, "{r}");
        assert!(
            r["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains(&format!("HTTP {expected}")),
            "{r}"
        );
    };
    let ack = |name, input| {
        let r = call(&url, name, input);
        assert_eq!(r["structuredContent"], json!({"acknowledged":true}), "{r}");
    };
    let mut decision = args(1);
    decision["decision"] = json!("reject");
    grant(&instance, &["review-proposals"]);
    status("park_issue", args(1), 403);
    // Known established issue, not a pending proposal.
    status("review_issue_proposal", decision.clone(), 409);
    grant(&instance, &["park-issue"]);
    status("review_issue_proposal", decision, 403);
    ack("park_issue", args(1));
    let parked = instance.issue(&["show", "1"]);
    assert_eq!(parked["effective_status"], "parked");
    status("resume_issue", args(1), 409);
    ack("resume_issue", args(parked["version"].as_i64().unwrap()));
    assert_ne!(instance.issue(&["show", "1"])["effective_status"], "parked");
    status("show_issue", json!({"project":"default","issue":"1"}), 403);
}
