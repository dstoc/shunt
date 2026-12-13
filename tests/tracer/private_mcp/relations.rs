use super::*;

#[test]
fn mcp_entry_point_requires_both_blocker_grants_and_keeps_duplicate_scope() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let (_, key) = register_actor_with(
        instance.instance_cli(),
        &instance.url,
        &instance.owner,
        "ci",
        &root.path().join("ci.key"),
    );
    let starter = success(instance.instance_cli().args(["workflow", "list"]));
    crate::quarantine::post(
        &format!("{}/v1/projects", instance.url),
        &instance.owner,
        json!({
            "id":"ops","name":"Operations","workflow_id":starter["items"][0]["id"],
            "workflow_revision":starter["items"][0]["revision"]
        }),
    )
    .error_for_status()
    .unwrap();
    let create = |project: &str, title: &str| {
        success(instance.cli().args([
            "--project",
            &format!("work/{project}"),
            "issue",
            "create",
            title,
        ]))
    };
    let a = create("default", "Dependent");
    let _ = create("default", "Duplicate target");
    let _ = create("default", "Moved target");
    let prerequisite = create("ops", "Prerequisite");
    let (_mcp, url) = start(&instance, root.path(), &key);
    let grant_path = format!("{}/v1/integrations/ci/grant", instance.url);
    let grant_to = |projects, capabilities| {
        let before: Value = http()
            .get(&grant_path)
            .bearer_auth(&instance.owner)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        http().put(&grant_path).bearer_auth(&instance.owner).json(&json!({"expected":before["version"],"grant":{"scope":"selected","project_ids":projects,"capabilities":capabilities}})).send().unwrap().error_for_status().unwrap();
    };
    let blocker = |operation| json!({"dependent_project":"default","dependent":a["issue_id"],"prerequisite_project":"ops","prerequisite":"1","operation":operation});
    let duplicate = |edit| json!({"project":"default","alias":"1","edit":edit});
    let ok = |name, args| {
        let r = call(&url, name, args);
        assert_eq!(r["structuredContent"], json!({"acknowledged":true}), "{r}");
    };
    let refused = |name, args| {
        let r = call(&url, name, args);
        assert_eq!(r["isError"], true, "{r}");
        assert!(
            !r.to_string()
                .contains(prerequisite["issue_id"].as_str().unwrap()),
            "{r}"
        );
    };
    let graph = json!(["edit-issue-relations"]);
    grant_to(json!(["default", "ops"]), json!(["read-issues"]));
    refused("change_issue_blocker", blocker("add"));
    grant_to(json!(["default"]), graph.clone());
    refused("change_issue_blocker", blocker("add"));
    refused(
        "change_issue_duplicate",
        duplicate(json!({"action":"add","target":prerequisite["issue_id"]})),
    );
    let parent =
        |target| json!({"project":"default","child":"2","edit":{"action":"add","target":target}});
    refused(
        "change_issue_parent",
        parent(prerequisite["issue_id"].clone()),
    );
    ok("change_issue_parent", parent(json!("1")));
    grant_to(json!(["default", "ops"]), graph.clone());
    ok("change_issue_blocker", blocker("add"));
    let version = instance.issue(&["show", "1"])["version"].clone();
    ok("change_issue_blocker", blocker("add"));
    let shown = instance.issue(&["show", "1"]);
    assert_eq!(shown["version"], version);
    assert!(
        shown["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["issue_id"] == prerequisite["issue_id"])
    );
    let child = || {
        call(&url, "show_issue", json!({"project":"default","issue":"2"}))["structuredContent"]
            .clone()
    };
    grant_to(json!(["default"]), json!(["read-issues"]));
    let hidden = child();
    assert_eq!(hidden["parent"], a["issue_id"]);
    assert_eq!(hidden["blockers"], json!([]));
    assert!(
        !hidden
            .to_string()
            .contains(prerequisite["issue_id"].as_str().unwrap())
    );
    grant_to(
        json!(["default", "ops"]),
        json!(["read-issues", "edit-issue-relations"]),
    );
    assert_eq!(child()["blockers"][0]["kind"], "inherited");
    ok(
        "change_issue_parent",
        json!({"project":"default","child":"2","edit":{"action":"remove","target":"1"}}),
    );
    ok("change_issue_blocker", blocker("remove"));
    assert_eq!(instance.issue(&["show", "1"])["blockers"], json!([]));
    ok(
        "change_issue_duplicate",
        duplicate(json!({"action":"add","target":"2"})),
    );
    refused(
        "change_issue_duplicate",
        duplicate(json!({"action":"add","target":"3"})),
    );
    ok(
        "change_issue_duplicate",
        duplicate(json!({"action":"move","from":"2","to":"3"})),
    );
    ok(
        "change_issue_duplicate",
        duplicate(json!({"action":"remove","target":"2"})),
    );
    assert!(!instance.issue(&["show", "1"])["duplicate_of"].is_null());
    ok(
        "change_issue_duplicate",
        duplicate(json!({"action":"remove","target":"3"})),
    );
    assert!(instance.issue(&["show", "1"])["duplicate_of"].is_null());

    grant_to(json!(["default", "ops"]), json!([]));
    instance.set_policy(
        1,
        r#"package shunt.routing
destination := {"kind":"external_actor","actor":"ci"} if input.issue.task == "Dependent""#,
    );
    let routed =
        || call(&url, "show_issue", json!({"project":"default","issue":"1"}))["isError"] == false;
    wait_until(routed);
    refused("change_issue_blocker", blocker("add"));
    ok(
        "change_issue_blocker",
        json!({"dependent_project":"default","dependent":"2","prerequisite_project":"default","prerequisite":"1","operation":"add"}),
    );
    wait_until(routed);
    let add = duplicate(json!({"action":"add","target":"3"}));
    ok("change_issue_duplicate", add.clone());
    refused("change_issue_duplicate", add);
}
