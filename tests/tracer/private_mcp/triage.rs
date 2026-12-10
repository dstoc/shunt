use super::*;

#[test]
fn mcp_entry_point_supports_unified_edit_grant_and_version_checks() {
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
    assert_eq!(
        result(
            "change_issue_label",
            json!({"project":"default","issue":"1","label":"Unified","operation":"add"})
        ),
        json!({"changed":true,"version":2})
    );
    assert_eq!(
        result(
            "edit_issue_title",
            json!({"project":"default","issue":id,"title":"Triage"})
        ),
        json!({"updated":true})
    );
    rejected("edit_issue_title", title, 409);
    assert_eq!(
        result(
            "edit_issue",
            json!({"project":"default","issue":id,"description":"New description","base_version":3})
        ),
        json!({"updated":true})
    );
    let shown = instance.issue(&["show", "1"]);
    assert_eq!(shown["title"], "Triage");
    assert_eq!(shown["description"], "New description");
    assert_eq!(
        result(
            "edit_issue",
            json!({"project":"default","issue":"1","title":"Edited","description":""})
        ),
        json!({"updated":true})
    );
    rejected(
        "edit_issue",
        json!({"project":"default","issue":"1","description":"stale","base_version":4}),
        409,
    );
    grant(&instance, &["edit-labels"]);
    rejected(
        "edit_issue",
        json!({"project":"default","issue":id,"description":"Denied"}),
        403,
    );
    assert_eq!(
        result(
            "change_issue_label",
            json!({"project":"default","issue":"1","label":"Manual","operation":"add"})
        ),
        json!({"changed":true,"version":6})
    );
    rejected("change_issue_label", label.clone(), 409);
    label["base_version"] = json!(6);
    assert_eq!(
        result("change_issue_label", label.clone()),
        json!({"changed":false,"version":6})
    );
    label["operation"] = json!("remove");
    assert_eq!(
        result("change_issue_label", label),
        json!({"changed":true,"version":7})
    );
    rejected("show_issue", json!({"project":"default","issue":id}), 403);
    let issue = instance.issue(&["show", "1"]);
    assert_eq!(issue["version"], 7);
    assert_eq!(issue["title"], "Edited");
    assert!(issue["description"].is_null());
    assert_eq!(
        instance.issue(&["label", "list", "1"])["labels"],
        json!(["Unified"])
    );
}

#[test]
fn integration_create_selects_an_active_workflow_by_cli_and_mcp() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let owner = &instance.owner;
    let workflow = Uuid::new_v4();
    let initial = Uuid::new_v4();
    let retired = Uuid::new_v4();
    let define = |id, name| {
        let state = if id == workflow {
            initial
        } else {
            Uuid::new_v4()
        };
        http()
            .post(format!("{}/v1/workflows", instance.url))
            .bearer_auth(owner)
            .json(&json!({
                "id":id,"name":name,"initial_state_id":state,
                "states":[{"id":state,"name":"Intake","category":"backlog","position":0}],
                "transitions":[]
            }))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap()
    };
    let selected = define(workflow, "Alternate");
    let retired_revision = define(retired, "Retired")["revision"].to_string();
    http()
        .delete(format!("{}/v1/workflows/{retired}", instance.url))
        .bearer_auth(owner)
        .query(&[("base_revision", retired_revision)])
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    let (_, key) = register_actor_with(
        instance.instance_cli(),
        &instance.url,
        owner,
        "ci",
        &root.path().join("ci.key"),
    );
    let (_mcp, url) = start(&instance, root.path(), &key);
    let request_id = Uuid::new_v4().to_string();
    let create = json!({"project":"default","title":"Selected","workflow_id":workflow,"request_id":request_id});
    let rejected = |args: Value, status| {
        let r = call(&url, "create_issue", args);
        assert_eq!(r["isError"], true, "{r}");
        assert!(
            r["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains(&format!("HTTP {status}")),
            "{r}"
        );
    };
    grant(&instance, &["read-issues"]);
    rejected(create.clone(), 403);
    grant(&instance, &["create-issue"]);
    let mut other_project = create.clone();
    other_project["project"] = json!("other");
    rejected(other_project, 403);
    for absent in [Uuid::new_v4(), retired] {
        let mut args = create.clone();
        args["workflow_id"] = json!(absent);
        rejected(args, 404);
    }
    let cli_created = success(instance.cli().env("SHUNT_API_KEY", &key).args([
        "--project",
        "work/default",
        "issue",
        "create",
        "--title",
        "Selected",
        "--workflow-id",
        &workflow.to_string(),
        "--request-id",
        &request_id,
    ]));
    let res = call(&url, "create_issue", create.clone());
    assert_eq!(res["isError"], false, "{res}");
    assert_eq!(res["structuredContent"], cli_created);
    let first = instance.issue(&["show", "1"]);
    assert_eq!(first["issue_id"], cli_created["issue_id"]);
    assert_eq!(first["workflow_state"], json!(initial));
    assert_eq!(first["workflow_revision"], selected["revision"]);

    let mut changed = create;
    changed.as_object_mut().unwrap().remove("workflow_id");
    rejected(changed.clone(), 409);
    changed["request_id"] = json!(Uuid::new_v4());
    let default = call(&url, "create_issue", changed);
    assert_eq!(default["isError"], false, "{default}");
    let second = instance.issue(&["show", "2"]);
    assert_eq!(second["issue_id"], default["structuredContent"]["issue_id"]);
    assert_ne!(second["workflow_state"], json!(initial));
    assert_eq!(
        second["workflow_revision"],
        shunt::workflow::WORKFLOW_REVISION
    );
    assert_eq!(
        instance.issue(&["list", "--json"])["items"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}
