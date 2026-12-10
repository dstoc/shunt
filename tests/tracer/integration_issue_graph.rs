use super::deployment::{NamedInstance, success};
use super::integration_key::register_actor_with;
use super::*;

#[test]
fn issue_graph_delegation_limits_operands_not_derived_dependents() {
    let root = TempDir::new().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let grant_path = "/v1/integrations/coordinator/grant";
    let (_, key) = register_actor_with(
        instance.instance_cli(),
        &instance.url,
        &instance.owner,
        "coordinator",
        &root.path().join("integration.key"),
    );
    let activate = |projects: &[&str], capabilities: &[&str]| {
        let url = format!("{}{grant_path}", instance.url);
        let version: Value = http()
            .get(&url)
            .bearer_auth(&instance.owner)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        http()
            .put(&url)
            .bearer_auth(&instance.owner)
            .json(&json!({"expected":version["version"],"grant":{
               "scope":"selected","project_ids":projects,"capabilities":capabilities
            }}))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
    };
    let create = |project: &str, title: &str| {
        success(instance.cli().args([
            "--project",
            &format!("work/{project}"),
            "issue",
            "create",
            "--title",
            title,
        ]))
    };
    let starter = success(instance.instance_cli().args(["workflow", "list"]));
    for project in ["ops", "private"] {
        super::quarantine::post(&format!("{}/v1/projects", instance.url), &instance.owner, json!({
            "id":project,"name":project,
            "workflow_id":starter["items"][0]["id"],"workflow_revision":starter["items"][0]["revision"]
        })).error_for_status().unwrap();
    }
    let alias = create("default", "Alias");
    let alias_uuid = alias["issue_id"].as_str().unwrap();
    let old = create("default", "Old target");
    let new = create("default", "New target");
    let ops = create("ops", "Allowed foreign blocker");
    let hidden = create("private", "Invisible dependent");
    let hidden_id = hidden["issue_id"].as_str().unwrap();
    let owner = |args: &[&str]| instance.cli().args(args).output().unwrap();
    let external = |args: &[&str]| {
        instance
            .cli()
            .env("SHUNT_API_KEY", &key)
            .args(args)
            .output()
            .unwrap()
    };
    let accepted = |args: &[&str]| {
        let output = external(args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty());
    };
    let refused = |args: &[&str]| {
        let output = external(args);
        assert!(!output.status.success(), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&output.stderr).contains(hidden_id));
    };
    let inspect = |reference: &str| success(instance.cli().args(["issue", "show", reference]));
    let graph = "edit-issue-relations";

    // Failed access neither edits nor returns details, even on an owner's edge replay.
    assert!(
        owner(&["issue", "block", "work/default/1", "work/private/1"])
            .status
            .success()
    );
    activate(&["default"], &[graph]);
    refused(&["issue", "block", "work/default/1", "work/private/1"]);
    refused(&["issue", "unblock", "work/default/1", "work/private/1"]);
    refused(&["issue", "block", "work/ops/1", "work/default/1"]);
    refused(&[
        "issue",
        "duplicate",
        "move",
        "work/default/1",
        "work/default/2",
        "work/ops/1",
    ]);
    refused(&["issue", "park", "work/default/1", "--base-version", "2"]);
    refused(&[
        "issue",
        "edit",
        "work/default/1",
        "--title",
        "No metadata authority",
    ]);
    refused(&[
        "issue",
        "label",
        "add",
        "work/default/1",
        "no-label-authority",
    ]);
    refused(&[
        "issue",
        "comment",
        "work/default/1",
        "--body",
        "No unrouted comment authority",
    ]);

    // The new unified grant still checks every operand and does not grant moves.
    activate(&["default"], &["edit-issue"]);
    refused(&["issue", "block", "work/ops/1", "work/default/1"]);
    refused(&["issue", "unblock", "work/default/1", "work/private/1"]);
    refused(&[
        "issue",
        "move",
        "work/default/1",
        "--state",
        WorkflowStateId::IMPLEMENT.as_str(),
        "--base-version",
        "2",
    ]);
    activate(&["default", "ops"], &[graph]);
    accepted(&["issue", "block", "work/ops/1", "work/default/1"]);
    accepted(&["issue", "block", "work/ops/1", "work/default/1"]);
    let shown = inspect("work/default/1");
    assert!(
        shown["blockers"]
            .to_string()
            .contains(ops["issue_id"].as_str().unwrap())
    );
    activate(&["default"], &[graph]);
    refused(&["issue", "block", "work/ops/1", "work/default/1"]);
    refused(&["issue", "unblock", "work/ops/1", "work/default/1"]);
    activate(&["default", "ops"], &["edit-issue"]);
    accepted(&["issue", "unblock", "work/ops/1", "work/default/1"]);
    let before = inspect("work/private/1");
    accepted(&[
        "issue",
        "duplicate",
        "add",
        "work/default/1",
        "work/default/2",
    ]);
    let after = inspect("work/private/1");
    assert_eq!(
        after["version"].as_i64().unwrap(),
        before["version"].as_i64().unwrap() + 1
    );
    assert!(
        after["blockers"]
            .to_string()
            .contains(old["issue_id"].as_str().unwrap())
    );
    accepted(&[
        "issue",
        "duplicate",
        "move",
        "work/default/1",
        "work/default/2",
        "work/default/3",
    ]);
    assert!(
        inspect("work/private/1")["blockers"]
            .to_string()
            .contains(new["issue_id"].as_str().unwrap())
    );
    accepted(&[
        "issue",
        "duplicate",
        "remove",
        "work/default/1",
        "work/default/3",
    ]);
    assert!(
        inspect("work/private/1")["blockers"]
            .to_string()
            .contains(alias_uuid)
    );
    refused(&["issue", "show", "work/private/1"]);

    activate(&["default"], &["park-issue"]);
    refused(&["issue", "block", "work/default/1", "work/default/2"]);
    refused(&["issue", "park", "work/private/1", "--base-version", "1"]);
    refused(&["issue", "park", "work/default/1", "--base-version", "1"]);
    let version = inspect("work/default/1")["version"].to_string();
    accepted(&[
        "issue",
        "park",
        "work/default/1",
        "--base-version",
        &version,
    ]);
    let parked = inspect("work/default/1");
    assert_eq!(parked["effective_status"], "parked");
    accepted(&[
        "issue",
        "resume",
        "work/default/1",
        "--base-version",
        &parked["version"].to_string(),
    ]);
    assert_ne!(inspect("work/default/1")["effective_status"], "parked");
    super::restore::stop_server(server);
    super::named_backup::Snapshot::new(root.path(), &instance)
        .unwrap()
        .verify_and_restore(&root.path().join("restored"));
}
