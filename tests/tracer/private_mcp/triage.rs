use super::*;

#[test]
fn mcp_entry_point_keeps_triage_grants_separate_and_versions_authoritative() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let (_, key) = register_actor_with(
        instance.instance_cli(),
        &instance.url,
        &instance.owner,
        "ci",
        &root.path().join("ci.key"),
    );
    let (_mcp, url) = start(&instance, root.path(), &key);
    let create = json!({"project":"default","request_id":Uuid::new_v4(),"title":"Triage","description":"Original"});
    let result = |name, args| {
        let r = call(&url, name, args);
        assert_eq!(r["isError"], false, "{r}");
        r["structuredContent"].clone()
    };
    let rejected = |name, args, status| {
        let r = call(&url, name, args);
        assert_eq!(r["isError"], true, "{r}");
        assert!(
            r["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains(&format!("HTTP {status}")),
            "{r}"
        );
    };
    grant(&instance, &["create-issue"]);
    let created = result("create_issue", create.clone());
    let id = &created["issue_id"];
    assert!(Uuid::parse_str(id.as_str().unwrap()).is_ok());
    assert_eq!(result("create_issue", create.clone()), created);
    let mut different = create.clone();
    different["description"] = json!("Another intent");
    rejected("create_issue", different, 409);
    let title = json!({"project":"default","issue":id,"base_version":1,"title":"Triage"});
    let mut label = json!({"project":"default","issue":"1","base_version":2,"label":"Manual","operation":"add"});
    rejected("edit_issue_title", title.clone(), 403);
    grant(&instance, &["edit-issue"]);
    rejected("create_issue", create, 403);
    rejected("change_issue_label", label.clone(), 403);
    assert_eq!(
        result(
            "edit_issue_title",
            json!({"project":"default","issue":id,"title":"Triage"})
        ),
        json!({"updated":true})
    );
    rejected("edit_issue_title", title, 409);
    grant(&instance, &["edit-labels"]);
    assert_eq!(
        result(
            "change_issue_label",
            json!({"project":"default","issue":"1","label":"Manual","operation":"add"})
        ),
        json!({"changed":true,"version":3})
    );
    rejected("change_issue_label", label.clone(), 409);
    label["base_version"] = json!(3);
    assert_eq!(
        result("change_issue_label", label.clone()),
        json!({"changed":false,"version":3})
    );
    label["operation"] = json!("remove");
    assert_eq!(
        result("change_issue_label", label),
        json!({"changed":true,"version":4})
    );
    rejected("show_issue", json!({"project":"default","issue":id}), 403);
    let issue = instance.issue(&["show", "1"]);
    assert_eq!(issue["version"], 4);
    assert_eq!(issue["description"], "Original");
    assert_eq!(instance.issue(&["label", "list", "1"])["labels"], json!([]));
}
