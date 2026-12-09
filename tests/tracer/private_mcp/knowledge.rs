use super::*;
use reqwest::Method;

#[test]
fn mcp_entry_point_preserves_context_and_journal_scopes_and_versions() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let owner = |method, path: &str, body: Option<Value>| {
        let request = http()
            .request(method, format!("{}{path}", instance.url))
            .bearer_auth(&instance.owner);
        let request = match body {
            Some(body) => request.json(&body),
            None => request,
        };
        let response = request.send().unwrap();
        assert!(
            response.status().is_success(),
            "owner fixture request failed: {path} {response:?}"
        );
        response.json::<Value>().unwrap()
    };
    let project = owner(Method::GET, "/v1/projects/default/pickup", None);
    owner(
        Method::POST,
        "/v1/projects",
        Some(json!({
            "id":"sibling","name":"Sibling","workflow_id":project["default_workflow_id"],
            "workflow_revision":shunt::workflow::WORKFLOW_REVISION,
        })),
    );
    let state = WorkflowStateId::IMPLEMENT.as_str();
    let local = Uuid::new_v4();
    let shared = Uuid::new_v4();
    let local_path = format!("/v1/projects/default/context/items/{local}");
    let shared_path = format!("/v1/projects/default/context/items/{shared}");
    let prompt = |scope, body| {
        json!({
            "base_revision":0,"item":{"position":5,"name":"guide","scope":scope,"payload":{"kind":"prompt","body":body}}
        })
    };
    owner(
        Method::PUT,
        &local_path,
        Some(prompt(
            json!({"scope":"project_state","project_id":"default","state_id":state}),
            "retained project instructions",
        )),
    );
    owner(
        Method::DELETE,
        &format!("{local_path}?base_revision=1"),
        None,
    );
    owner(
        Method::PUT,
        &shared_path,
        Some(prompt(json!({"scope":"global"}), "shared instructions")),
    );
    let journal_path = format!("/v1/projects/default/states/{state}/journal");
    for index in 1..=33 {
        owner(
            Method::POST,
            &journal_path,
            Some(json!({
                "request_id":Uuid::new_v4(),"entry":format!("journal note {index}")
            })),
        );
    }
    let (_, key) = register_actor_with(
        instance.instance_cli(),
        &instance.url,
        &instance.owner,
        "knowledge",
        &root.path().join("knowledge.key"),
    );
    let grant_path = "/v1/integrations/knowledge/grant";
    let grant = |desired| {
        let version = owner(Method::GET, grant_path, None)["version"].clone();
        owner(
            Method::PUT,
            grant_path,
            Some(json!({"expected":version,"grant":desired})),
        );
    };
    let project_grant = |caps: &[&str]| {
        json!({
            "scope":"selected","project_ids":["default","sibling"],"capabilities":caps
        })
    };
    let (_mcp, url) = start(&instance, root.path(), &key);
    let result = |name, args| {
        let r = call(&url, name, args);
        assert_eq!(r["isError"], false, "{r}");
        r["structuredContent"].clone()
    };
    let denied = |name, args, status| {
        let r = call(&url, name, args);
        assert_eq!(r["isError"], true, "{r}");
        assert_eq!(
            r["content"][0]["text"],
            format!("Shunt rejected the request (HTTP {status})")
        );
    };
    let project_list = json!({"project":"default"});
    let show_local = json!({"project":"default","item":local});
    let show_shared = json!({"item":shared});
    let journal = json!({"project":"default","state":state});
    grant(json!({"scope":"no_projects","capabilities":["read-shared-context"]}));
    assert_eq!(
        result("list_shared_context", json!({}))["items"][0]["item_id"],
        shared.to_string()
    );
    let shared_result = result("show_shared_context", show_shared.clone());
    assert_eq!(shared_result["payload"]["body"], "shared instructions");
    assert_eq!(shared_result["scope"]["scope"], "global");
    denied(
        "show_shared_context",
        json!({"item":local,"revision":1}),
        404,
    );
    denied("list_project_context", project_list.clone(), 403);
    denied("show_journal", journal.clone(), 403);

    grant(project_grant(&["read-context"]));
    let metadata = result("list_project_context", project_list)["items"].clone();
    assert_eq!(metadata.as_array().unwrap().len(), 1);
    assert_eq!(metadata[0]["item_id"], local.to_string());
    assert_eq!(metadata[0]["scope"]["state_id"], state);
    assert_eq!(metadata[0]["deleted"], true);
    assert!(metadata[0].get("payload").is_none());
    let current = result("show_project_context", show_local.clone());
    assert_eq!(current["revision"], 2);
    assert!(current["payload"].is_null());
    let retained = result(
        "show_project_context",
        json!({"project":"default","item":local,"revision":1}),
    );
    assert_eq!(retained["payload"]["body"], "retained project instructions");
    denied(
        "show_project_context",
        json!({"project":"sibling","item":local,"revision":1}),
        404,
    );
    denied(
        "show_project_context",
        json!({"project":"default","item":shared}),
        404,
    );
    denied("show_shared_context", show_shared, 403);
    denied("show_journal", journal.clone(), 403);

    grant(project_grant(&["read-journals"]));
    denied("show_project_context", show_local, 403);
    let current = result("show_journal", journal.clone());
    assert_eq!(current["version"], 33);
    assert!(
        current["body"]
            .as_str()
            .unwrap()
            .contains("journal note 33")
    );
    let retained = result(
        "show_journal",
        json!({"project":"default","state":state,"version":1}),
    );
    assert_eq!(retained["version"], 1);
    assert_eq!(retained["body"], "journal note 1");
    assert_eq!(retained["appended_entry"], "journal note 1");
    let page = result("list_journal_versions", journal);
    assert_eq!(page["through_version"], 33);
    assert_eq!(page["versions"].as_array().unwrap().len(), 32);
    assert!(page["versions"][0].get("body").is_none());
    let cursor = page["next_cursor"].as_str().unwrap();
    let rest = result(
        "list_journal_versions",
        json!({"project":"default","state":state,"cursor":cursor}),
    );
    assert_eq!(rest["versions"][0]["version"], 33);
    assert_eq!(rest["next_cursor"], Value::Null);
    denied(
        "list_journal_versions",
        json!({"project":"sibling","state":state,"cursor":cursor}),
        422,
    );
}
