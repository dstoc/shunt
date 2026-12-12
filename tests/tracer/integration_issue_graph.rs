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

#[test]
fn routed_relations_require_a_current_endpoint_for_each_edge() -> anyhow::Result<()> {
    let root = TempDir::new()?;
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let (_, key) = register_actor_with(
        instance.instance_cli(),
        &instance.url,
        &instance.owner,
        "ci",
        &root.path().join("ci.key"),
    );
    let starter = success(instance.instance_cli().args(["workflow", "list"]));
    super::quarantine::post(
        &format!("{}/v1/projects", instance.url),
        &instance.owner,
        json!({
            "id":"ops","name":"Ops","workflow_id":starter["items"][0]["id"],
            "workflow_revision":starter["items"][0]["revision"]
        }),
    )
    .error_for_status()?;
    let grant = super::integration_key::grant_actor_projects_with(
        &instance.url,
        &instance.owner,
        "ci",
        &["default", "ops"],
    );
    assert_eq!(grant["capabilities"], json!([]));
    let a = instance.issue(&["create", "--title", "Alias"]);
    let b = instance.issue(&["create", "--title", "Old"]);
    let c = instance.issue(&["create", "--title", "New"]);
    let other = success(instance.cli().args([
        "--project",
        "work/ops",
        "issue",
        "create",
        "--title",
        "Private",
    ]));
    assert!(
        instance
            .cli()
            .args(["issue", "block", "work/default/1", "work/ops/1"])
            .status()?
            .success()
    );
    let cli = || {
        let mut cmd = instance.cli();
        cmd.env("SHUNT_API_KEY", &key)
            .env("SHUNT_PROJECT", "work/default");
        cmd
    };
    let check = |args: &[&str], allowed: bool| {
        let result = cli().args(args).output().unwrap();
        assert_eq!(result.status.success(), allowed, "{args:?}: {result:?}");
        assert!(result.stdout.is_empty());
        if !allowed {
            assert!(
                String::from_utf8_lossy(&result.stderr).contains("403"),
                "{result:?}"
            );
        }
    };
    let route = |revision, tasks: Value| {
        instance.set_policy(revision, &format!("package shunt.routing\ndestination := {{\"kind\":\"external_actor\",\"actor\":\"ci\"}} if input.issue.task in {tasks}"));
    };
    let show = |id: &str| {
        let mut result = Value::Null;
        wait_until(|| {
            let out = cli().args(["issue", "show", id]).output().unwrap();
            if !out.status.success() {
                return false;
            }
            result = serde_json::from_slice(&out.stdout).unwrap();
            true
        });
        result
    };
    route(1, json!(["Alias"]));
    let view = show("1");
    assert_eq!(view["issue_id"], a["issue_id"]);
    assert_eq!(view["blocks"], json!([]));
    assert!(
        !view
            .to_string()
            .contains(other["issue_id"].as_str().unwrap())
    );
    check(&["issue", "block", "work/default/1", "work/ops/1"], false);
    check(&["issue", "unblock", "work/default/1", "work/ops/1"], false);
    check(&["issue", "block", "2", "3"], false);
    check(&["issue", "block", "1", "2"], true);
    assert_eq!(show("1")["blocks"], json!([b["issue_id"]]));
    check(&["issue", "show", "2"], false);
    check(&["issue", "comments", "2"], false);
    check(&["artifact", "list", "2"], false);
    check(&["issue", "unblock", "1", "2"], true);
    show("1");
    // A blocked dependent loses its route. Repeating the write needs fresh authority.
    check(&["issue", "block", "2", "1"], true);
    check(&["issue", "block", "2", "1"], false);
    check(&["issue", "show", "1"], false);
    check(&["issue", "unblock", "2", "1"], false);
    route(2, json!(["Old"]));
    show("2");
    check(&["issue", "unblock", "2", "1"], true);
    show("2");
    check(&["issue", "duplicate", "add", "1", "2"], true);
    show("2");
    let retarget = ["issue", "duplicate", "move", "1", "2", "3"];
    check(&retarget, false);
    route(3, json!(["New"]));
    show("3");
    check(&retarget, false);
    assert_eq!(
        instance.issue(&["show", "1"])["duplicate_of"],
        b["issue_id"]
    );
    route(4, json!(["Old", "New"]));
    show("2");
    show("3");
    check(&retarget, true);
    assert_eq!(
        instance.issue(&["show", "1"])["duplicate_of"],
        c["issue_id"]
    );
    show("3");
    check(&["issue", "duplicate", "remove", "1", "3"], true);
    route(5, json!(["Alias"]));
    show("1");
    check(&["issue", "duplicate", "add", "1", "2"], true);
    check(&["issue", "duplicate", "add", "1", "2"], false);
    check(&["issue", "show", "1"], false);
    super::restore::stop_server(server);
    let bundle = super::named_backup::Snapshot::new(root.path(), &instance)?;
    bundle.verify_and_restore(&root.path().join("restored"));
    bundle.reject_with("UPDATE activity_related SET issue_version=issue_version+1 WHERE issue_id=?1
        AND sequence=(SELECT sequence FROM external_issue_graph_audit WHERE old_target IS NOT NULL AND new_target IS NOT NULL)",
        [c["issue_id"].as_str().unwrap()], "invalid integration issue graph audit", &root.path().join("rejected"))?;
    Ok(())
}
