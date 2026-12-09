//! Exercise the real adapter and Shunt with an instance-only integration grant.
use super::*;

#[test]
fn instance_configuration_without_project_access() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let (_, key) = register_actor_with(
        instance.instance_cli(),
        &instance.url,
        &instance.owner,
        "cfg",
        &root.path().join("cfg.key"),
    );
    let (_mcp, url) = start(&instance, root.path(), &key);
    let tool = |name, args| call(&url, name, args);
    let read = |name, args| {
        let result = tool(name, args);
        assert_eq!(result["isError"], false, "{result}");
        result["structuredContent"].clone()
    };
    let rejected = |name, args, status| {
        let result = tool(name, args);
        assert_eq!(result["isError"], true, "{result}");
        assert!(
            result["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains(&format!("HTTP {status}")),
            "{result}"
        );
    };
    let grant = |caps: &[&str]| {
        let path = format!("{}/v1/integrations/cfg/grant", instance.url);
        let version = http()
            .get(&path)
            .bearer_auth(&instance.owner)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap()["version"]
            .clone();
        http()
            .put(&path)
            .bearer_auth(&instance.owner)
            .json(&json!({"expected":version,"grant":{"scope":"no_projects","capabilities":caps}}))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
    };
    rejected("list_workflows", json!({}), 403);
    grant(&["read-workflows"]);
    let starter = read("list_workflows", json!({}))["items"][0].clone();
    let doc = read("show_workflow", json!({"workflow_id":starter["id"]}));
    assert_eq!(doc["revision"], starter["revision"]);
    let state = Uuid::new_v4();
    let new = json!({"id":Uuid::new_v4(),"name":"Config via MCP","initial_state_id":state,"states":[{"id":state,"name":"Build","position":0,"category":"active"}],"transitions":[]});
    rejected("create_workflow", json!({"definition":new}), 403);
    rejected("show_routing_policy", json!({}), 403);
    grant(&["manage-workflows"]);
    rejected("list_projects", json!({}), 403);
    let current = read("create_workflow", json!({"definition":new}));
    let mut edit = current.clone();
    edit["name"] = json!("Published from MCP");
    let next = read("replace_workflow", json!({"definition":edit}));
    assert_eq!(next["name"], edit["name"]);
    rejected("replace_workflow", json!({"definition":edit}), 409);
    assert_eq!(
        read(
            "show_workflow",
            json!({"workflow_id":next["id"],"revision":current["revision"]})
        ),
        current
    );
    let retired = read(
        "retire_workflow",
        json!({"workflow_id":next["id"],"base_revision":next["revision"]}),
    );
    assert_eq!(retired["retired"], true);
    rejected("show_workflow", json!({"workflow_id":next["id"]}), 404);
    grant(&["manage-routing-policy"]);
    rejected("list_workflows", json!({}), 403);
    let policy = read("show_routing_policy", json!({}));
    let change = json!({"base_revision":policy["revision"],"source":"package shunt.routing\ndestination := {\"kind\":\"external_actor\",\"actor\":\"cfg\"}\n"});
    let saved = read("replace_routing_policy", change.clone());
    assert_eq!(saved["source"], change["source"]);
    rejected("replace_routing_policy", change, 409);
    assert_eq!(read("show_routing_policy", json!({})), saved);
    grant(&[]);
    rejected("show_routing_policy", json!({}), 403);
}
