use super::*;
use crate::{activation, usage_export};

#[test]
fn mcp_entry_point_keeps_run_history_and_usage_grants_independent() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let key = activation::named_actor(&instance, root.path());
    let (issue, run, _, _) = usage_export::accepted(
        &instance,
        "Observe a settled run through MCP",
        json!({
            "scope":"per_attempt","input_tokens":11,"output_tokens":0,
            "raw_private":"private upstream report"
        }),
    );
    let project: Value = http()
        .get(format!("{}/v1/projects/default/pickup", instance.url))
        .bearer_auth(&instance.owner)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    http()
        .post(format!("{}/v1/projects", instance.url))
        .bearer_auth(&instance.owner)
        .json(&json!({
            "id":"sibling","name":"Sibling","workflow_id":project["default_workflow_id"],
            "workflow_revision":project["default_workflow_revision"]
        }))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    let (_mcp, url) = start(&instance, root.path(), &key);
    let grant_url = format!("{}/v1/integrations/tracer/grant", instance.url);
    let grant = |projects: &[&str], capabilities: &[&str]| {
        let current: Value = http()
            .get(&grant_url)
            .bearer_auth(&instance.owner)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        http()
            .put(&grant_url)
            .bearer_auth(&instance.owner)
            .json(&json!({
                "expected":current["version"],
                "grant":{"scope":"selected","project_ids":projects,"capabilities":capabilities}
            }))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
    };
    let result = |tool, args| {
        let result = call(&url, tool, args);
        assert_eq!(result["isError"], false, "{result}");
        result["structuredContent"].clone()
    };
    let rejected = |tool, args, code| {
        let result = call(&url, tool, args);
        assert_eq!(result["isError"], true, "{result}");
        assert_eq!(
            result["content"][0]["text"],
            format!("Shunt rejected the request (HTTP {code})")
        );
    };
    let catalog = rpc(&url, 1, "tools/list", json!({}));
    for name in ["list_runs", "show_run", "list_run_usage", "show_run_usage"] {
        let tool = catalog["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap();
        assert_eq!(tool["annotations"]["readOnlyHint"], true);
        assert_eq!(tool["inputSchema"]["additionalProperties"], false);
    }
    let list_args = json!({"project":"default"});
    let run_args = json!({"project":"default","run":run});
    let sibling_args = json!({"project":"sibling","run":run});
    let usage_args = json!({"project":"default","since":0,"until":9000000000_i64});
    rejected("list_runs", list_args.clone(), 403);
    rejected("list_run_usage", usage_args.clone(), 403);

    grant(&["default"], &["read-runs"]);
    let run_page = result("list_runs", list_args.clone());
    assert_eq!(run_page["items"].as_array().unwrap().len(), 1);
    assert_eq!(run_page["items"][0]["run_id"], run);
    assert_eq!(run_page["next_cursor"], Value::Null);
    assert_eq!(run_page["items"][0]["status"], "finished");
    let detail = result("show_run", run_args.clone());
    assert_eq!(detail["claims"][0]["issue_id"], issue);
    assert_eq!(detail["claims_truncated"], false);
    assert!(detail.get("counters").is_none());
    rejected("show_run", sibling_args.clone(), 403);
    rejected("show_run_usage", run_args.clone(), 403);
    rejected("list_run_usage", usage_args.clone(), 403);
    rejected(
        "list_runs",
        json!({"project":"default","cursor":"not-issued-by-shunt"}),
        400,
    );

    grant(&["default", "sibling"], &["read-usage"]);
    rejected("list_runs", list_args, 403);
    rejected("show_run", run_args.clone(), 403);
    let usage = result("show_run_usage", run_args);
    assert_eq!(usage["run_id"], run);
    assert_eq!(
        usage["counters"],
        json!({
            "input_tokens":11,"output_tokens":0,"cache_read_tokens":null,"cache_write_tokens":null
        })
    );
    assert!(usage.get("status").is_none());
    assert!(!usage.to_string().contains("private upstream report"));
    rejected("show_run_usage", sibling_args, 404);
    let settled = usage["settled_at"].as_i64().unwrap();
    let usage_page = result(
        "list_run_usage",
        json!({"project":"default","since":settled,"until":settled+1}),
    );
    assert_eq!(usage_page, json!({"items":[usage],"next_cursor":null}));
    for args in [
        json!({"project":"default","since":settled-1,"until":settled}),
        json!({"project":"sibling","since":settled,"until":settled+1}),
    ] {
        assert_eq!(
            result("list_run_usage", args),
            json!({"items":[],"next_cursor":null})
        );
    }
    rejected(
        "list_run_usage",
        json!({
            "project":"default","since":settled,"until":settled+1,"cursor":"not-issued-by-shunt"
        }),
        400,
    );
}
