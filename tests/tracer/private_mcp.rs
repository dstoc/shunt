//! Disposable named Shunt instance and real `shunt mcp` entry point. No tunnel or callback.
#[path = "private_mcp/artifacts.rs"]
mod artifacts;
#[path = "private_mcp/config.rs"]
mod config;
#[path = "private_mcp/knowledge.rs"]
mod knowledge;
#[path = "private_mcp/lifecycle.rs"]
mod lifecycle;
#[path = "private_mcp/relations.rs"]
mod relations;
#[path = "private_mcp/runs.rs"]
mod runs;
#[path = "private_mcp/triage.rs"]
mod triage;
use super::activity::queue_definition;
use super::deployment::{NamedInstance, success};
use super::integration_key::register_actor_with;
use super::*;
use reqwest::StatusCode;
use std::os::unix::{ffi::OsStringExt, fs::PermissionsExt};

fn grant(instance: &NamedInstance, capabilities: &[&str]) {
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
fn rpc(url: &str, id: u64, method: &str, params: Value) -> Value {
    http()
        .post(url)
        .header("Accept", "application/json, text/event-stream")
        .json(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap()
}
fn call(url: &str, name: &str, args: Value) -> Value {
    rpc(url, 2, "tools/call", json!({"name":name,"arguments":args}))["result"].clone()
}
fn start(instance: &NamedInstance, root: &Path, key: &str) -> (Process, String) {
    let (process, url, _) = start_with_logs(instance, root, key);
    (process, url)
}
fn start_with_logs(
    instance: &NamedInstance,
    root: &Path,
    key: &str,
) -> (Process, String, mpsc::Receiver<String>) {
    let state = root.join("private");
    fs::create_dir(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let config = root.join("mcp.toml");
    fs::write(&config,format!("listen = '127.0.0.1:0'\ncallback_origin = 'https://receiver.example'\nstate_file = '{}'\n",state.join("events.sqlite").display())).unwrap();
    let mut command = instance.instance_cli();
    command
        .env_remove("SHUNT_PROJECT")
        .env("SHUNT_API_KEY", key)
        .args(["mcp", "--config"])
        .arg(&config);
    let mut process = Process(command.stdout(Stdio::piped()).spawn().unwrap());
    let stdout = process.0.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            // Keep draining the adapter's output even when a test ignores logs.
            let _ = tx.send(line);
        }
    });
    let line = rx.recv_timeout(WAIT).expect("MCP readiness");
    let url = line
        .strip_prefix("Shunt MCP listening on ")
        .unwrap_or_else(|| panic!("MCP did not start: {line}"))
        .to_owned();
    (process, url, rx)
}

#[test]
fn mcp_activity_uses_stdout_without_logging_client_data() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let (_, key) = register_actor_with(
        instance.instance_cli(),
        &instance.url,
        &instance.owner,
        "ci",
        &root.path().join("ci.key"),
    );
    let (_mcp, url, logs) = start_with_logs(&instance, root.path(), &key);
    assert_eq!(call(&url, "list_projects", json!({}))["isError"], true);
    grant(&instance, &["read-projects"]);
    assert_eq!(call(&url, "list_projects", json!({}))["isError"], false);
    let rejected = rpc(
        &url,
        3,
        "tools/call",
        json!({
            "name":"private-tool-marker\nprivate-line", "arguments":{"body":"private-argument"}
        }),
    );
    assert_eq!(rejected["error"]["code"], -32602);
    for (tool, outcome) in [
        ("list_projects", "error"),
        ("list_projects", "ok"),
        ("unknown", "rejected"),
    ] {
        let next = logs.recv_timeout(WAIT).expect("one log line per tool call");
        let prefix = format!("Shunt MCP tool={tool} outcome={outcome} duration_ms=");
        assert!(
            next.strip_prefix(&prefix)
                .and_then(|n| n.parse::<u128>().ok())
                .is_some(),
            "{next}"
        );
    }
    assert!(logs.try_recv().is_err());
}

#[test]
fn mcp_entry_point_uses_current_integration_reads_and_routed_comments() {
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
    let issue = success(instance.cli().args([
        "--project",
        "work/default",
        "issue",
        "create",
        "--title",
        "MCP rehearsal",
    ]));
    let (_mcp, url) = start(&instance, root.path(), &key);
    let init = rpc(
        &url,
        1,
        "initialize",
        json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"local-test","version":"1"}}),
    );
    assert!(init["result"]["capabilities"]["events"].is_object());
    let catalog = rpc(&url, 2, "tools/list", Value::Null);
    assert!(
        catalog["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "list_routed_issues")
    );
    let version_tool = catalog["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "server_info")
        .unwrap();
    assert_eq!(version_tool["annotations"]["readOnlyHint"], true);
    let diagnostic = call(&url, "server_info", json!({}));
    assert_eq!(diagnostic["isError"], false, "{diagnostic}");
    assert_eq!(
        diagnostic["structuredContent"],
        json!({
            "adapter_version":init["result"]["serverInfo"]["version"],
            "server_version":env!("CARGO_PKG_VERSION")
        })
    );
    let info_path = format!("{}/v1/integration/server-info", instance.url);
    for (credential, expected) in [
        (None, StatusCode::FORBIDDEN),
        (Some("sk-she-invalid"), StatusCode::FORBIDDEN),
        (Some(instance.owner.as_str()), StatusCode::FORBIDDEN),
    ] {
        let request = http().get(&info_path);
        let request = if let Some(credential) = credential {
            request.bearer_auth(credential)
        } else {
            request
        };
        assert_eq!(request.send().unwrap().status(), expected);
    }
    let catalog = rpc(&url, 2, "events/list", json!({}));
    let events = catalog["result"]["events"].as_array().unwrap();
    assert!(events.iter().any(|event| event["name"] == "shunt.test"));
    let routed = events.iter().find(|e| e["name"] == "issue.routed").unwrap();
    assert_eq!(routed["inputSchema"]["required"], json!(["project"]));
    let changed = events
        .iter()
        .find(|e| e["name"] == "issue.changed")
        .unwrap();
    assert_eq!(
        changed["inputSchema"]["required"],
        json!(["project", "issue"])
    );
    let select = json!({"project":"default","issue":"1"});
    assert_eq!(call(&url, "show_issue", select.clone())["isError"], true);
    assert_eq!(call(&url, "list_projects", json!({}))["isError"], true);
    grant(&instance, &["read-projects", "read-issues"]);
    // This grant includes read-issues but not read-activity. The adapter
    // must not start a verification callback for this unauthorized issue feed.
    let subscription = rpc(
        &url,
        2,
        "events/subscribe",
        json!({
            "name":"issue.changed","arguments":{"project":"default","issue":issue["issue_id"]},
            "delivery":{
                "mode":"webhook","url":"https://receiver.example/changed",
                "secret":"whsec_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
            }
        }),
    );
    assert_eq!(subscription["error"]["code"], -32602, "{subscription}");
    let projects = call(&url, "list_projects", json!({}));
    assert_eq!(projects["isError"], false, "{projects}");
    assert_eq!(projects["structuredContent"]["items"][0]["id"], "default");
    let project = call(&url, "show_project", json!({"project":"default"}));
    assert_eq!(
        project["structuredContent"]["project_id"], "default",
        "{project}"
    );
    let list = call(&url, "list_issues", json!({"project":"default","limit":1}));
    assert_eq!(list["isError"], false, "{list}");
    assert_eq!(
        list["structuredContent"]["items"][0]["issue_id"],
        issue["issue_id"]
    );
    let issue = call(&url, "show_issue", select.clone());
    assert_eq!(issue["isError"], false, "{issue}");
    assert_eq!(issue["structuredContent"]["title"], "MCP rehearsal");
    let item = &list["structuredContent"]["items"][0];
    for field in [
        "workflow_id",
        "workflow_name",
        "workflow_state",
        "workflow_state_name",
        "workflow_state_kind",
        "effective_status",
    ] {
        assert!(item[field].is_string(), "{field}: {item}");
        assert_eq!(item[field], issue["structuredContent"][field], "{field}");
    }
    assert_eq!(item["workflow_name"], "Queue fixture");
    assert_eq!(
        call(&url, "show_issue", json!({"project":"outside","issue":"1"}))["isError"],
        true
    );

    instance.set_policy(
        1,
        "package shunt.routing\ndestination := {\"kind\":\"external_actor\",\"actor\":\"ci\"}",
    );
    let mut version = 0;
    wait_until(|| {
        let r = http()
            .get(format!(
                "{}/v1/integration/projects/default/issues/1/workflow",
                instance.url
            ))
            .bearer_auth(&key)
            .send()
            .unwrap();
        if !r.status().is_success() {
            return false;
        }
        version = r.json::<Value>().unwrap()["version"].as_i64().unwrap();
        true
    });
    let mut args = json!({"project":"default","issue":"1","base_version":version,"request_id":Uuid::new_v4(),"body":"rehearsal comment"});
    let first = call(&url, "append_issue_comment", args.clone());
    assert_eq!(first["isError"], false, "{first}");
    assert_eq!(first["structuredContent"]["issue_version"], version + 1);
    assert_eq!(call(&url, "append_issue_comment", args.clone()), first);
    args["request_id"] = json!(Uuid::new_v4());
    let stale = call(&url, "append_issue_comment", args);
    assert_eq!(stale["isError"], true);
    assert!(
        stale["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("HTTP 409")
    );
    let comments = call(&url, "list_issue_comments", select.clone());
    let comment = &comments["structuredContent"]["items"][0];
    assert_eq!(comment["body"], "rehearsal comment", "{comments}");
    assert!(comment.get("sequence").is_none());
    let history = call(
        &url,
        "list_comment_revisions",
        json!({"project":"default","issue":"1","comment_version":comment["issue_version"]}),
    );
    assert_eq!(
        history["structuredContent"]["items"][0]["body"], "rehearsal comment",
        "{history}"
    );
    grant(&instance, &[]);
    wait_until(|| call(&url, "list_routed_issue_actions", select.clone())["isError"] == false);
    for tool in ["show_issue", "list_issue_comments"] {
        assert_eq!(call(&url, tool, select.clone())["isError"], false);
    }
    assert_eq!(
        call(
            &url,
            "list_comment_revisions",
            json!({"project":"default","issue":"1","comment_version":comment["issue_version"]})
        )["isError"],
        true
    );
    assert_eq!(
        call(&url, "list_issues", json!({"project":"default"}))["isError"],
        true
    );
    let queue = call(&url, "list_routed_issues", json!({"project":"default"}));
    let queued = &queue["structuredContent"]["issues"][0];
    assert!(queued["issue_id"].is_string(), "{queue}");
    assert_eq!(queued["title"], "MCP rehearsal", "{queue}");
    assert!(queue["structuredContent"].get("through").is_none());
    assert_eq!(
        call(&url, "list_routed_issues", json!({"project":"outside"}))["isError"],
        true
    );
    let actions = call(&url, "list_routed_issue_actions", select.clone());
    assert_eq!(
        actions["structuredContent"]["available_actions"],
        json!(["activate"]),
        "{actions}"
    );
    let mut take = json!({
        "project": "default", "issue": "1", "action": "activate", "base_version": version,
        "workflow_revision": actions["structuredContent"]["workflow_revision"]
    });
    let stale = call(&url, "take_routed_issue_action", take.clone());
    assert!(
        stale["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("HTTP 409"),
        "{stale}"
    );
    take["base_version"] = actions["structuredContent"]["version"].clone();
    let action = call(&url, "take_routed_issue_action", take.clone());
    assert_eq!(action["isError"], false, "{action}");
    assert_eq!(
        action["structuredContent"]["version"],
        take["base_version"].as_i64().unwrap() + 1
    );
    assert_eq!(
        call(&url, "take_routed_issue_action", take)["isError"],
        true
    );
    assert_eq!(
        call(
            &url,
            "list_routed_issue_actions",
            json!({"project":"outside","issue":"1"})
        )["isError"],
        true
    );
    instance.set_policy(
        2,
        "package shunt.routing\ndestination := {\"kind\":\"external_actor\",\"actor\":\"other\"}",
    );
    assert_eq!(
        call(&url, "list_issue_comments", select.clone())["isError"],
        true
    );
    assert_eq!(call(&url, "show_issue", select)["isError"], true);
}

#[test]
fn mcp_malformed_key_never_echoes_non_utf8_credential_bytes() {
    let key = std::ffi::OsString::from_vec(b"sk-she-private-marker-\xff".to_vec());
    let output = command()
        .env_remove("SHUNT_PROJECT")
        .env("SHUNT_API_KEY", key)
        .args(["--instance", "work", "mcp", "--config", "not-read.toml"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("typed bearer"), "{stderr}");
    assert!(!stderr.contains("private-marker"));
}
