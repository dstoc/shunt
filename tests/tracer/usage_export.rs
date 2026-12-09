use super::blockers::{Agent, named_new_issue};
use super::deployment::NamedInstance;
use super::quarantine::{post, stop};
use super::restore::stop_server;
use super::*;

fn export(instance: &NamedInstance, since: &str, until: &str, cursor: Option<&str>) -> Value {
    let mut command = instance.cli();
    command
        .env("SHUNT_PROJECT", "work/default")
        .args(["usage", "export", "--since", since, "--until", until]);
    if let Some(cursor) = cursor {
        command.args(["--cursor", cursor]);
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn route_agent(instance: &NamedInstance, condition: &str) {
    let route = format!("{}/v1/policy", instance.url);
    let revision = http()
        .get(&route)
        .bearer_auth(&instance.owner)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .unwrap()["revision"]
        .clone();
    let source = format!(
        "package shunt.routing\ndestination := {{\"kind\":\"agent\",\"pairs\":[{{\"model\":\"local-command\",\"effort\":\"fixed\"}}]}} if {{ {condition} }}"
    );
    http()
        .put(route)
        .bearer_auth(&instance.owner)
        .json(&json!({"base_revision":revision,"source":source}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
}

pub(super) fn accepted(
    instance: &NamedInstance,
    task: &str,
    usage: Value,
) -> (String, String, String, Value) {
    let issue = named_new_issue(instance, task);
    route_agent(instance, &format!(r#"input.issue.id == "{issue}""#));
    let agent = Agent::admit(&instance.origin, instance.launch_default_agent());
    let run = agent.id();
    let key = agent.key();
    let execution = agent.execution;
    agent.claim(&instance.origin, &issue);
    assert_eq!(
        http()
            .get(format!(
                "{}/v1/projects/default/runs/usage?since=0&until=1",
                instance.url
            ))
            .bearer_auth(key)
            .send()
            .unwrap()
            .status(),
        403
    );
    let body = json!({"execution_id":execution,"report":{
        "process":{"status":"exited","code":7,"checkouts":[]},
        "usage":usage
    }});
    let route = format!("{}/v1/runs/{run}/finish", instance.origin);
    let reply = post(&route, key, body.clone())
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .unwrap();
    assert_eq!(
        post(&route, key, body)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        reply
    );
    agent.stop(&instance.origin);
    (issue, run.to_owned(), key.to_owned(), reply)
}

#[test]
fn one_export_row_for_multiple_claims_survives_held_restore() {
    let root = TempDir::new().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let actor = activation::named_actor(&instance, root.path());
    let registered = register_fixture_runner_as(&instance.origin, &instance.owner, RUNNER).unwrap();
    let url = &instance.url;
    let first = named_new_issue(&instance, "first claimed issue");
    let second = named_new_issue(&instance, "second claimed issue");
    let third = named_new_issue(&instance, "unclaimed issue");
    route_agent(&instance, &format!(r#"input.issue.id != "{third}""#));
    let assignment = instance.launch_default_agent();
    let offer = assignment.1.clone();
    let run = offer["run_id"].as_str().unwrap();
    let key = offer["run_key"].as_str().unwrap();
    let history_wire = |instance: &NamedInstance| {
        http()
            .get(format!("{}/v1/agents/{run}", instance.url))
            .bearer_auth(&instance.owner)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .unwrap()
    };
    let assigned = json!({
        "run_id": run,
        "project_id": "default",
        "workflow": "66978f1f-b3c7-4f83-8af8-a5a69c2b8b0d",
        "workflow_revision": shunt::workflow::WORKFLOW_REVISION,
        "state": shunt::workflow::WorkflowStateId::IMPLEMENT,
        "activity_cutoff": null,
        "phase": "assigned",
        "launch_context": null,
        "admitted_at": null,
        "repositories": [],
        "runner": registered["id"],
        "runner_name": "fixture runner",
        "profile": "local",
        "harness": "local-command",
        "model": offer["model"],
        "effort": offer["effort"],
        "usage_scope": "agent_run",
        "claims": [],
        "logs": [],
        "settlement": null,
        "recovery": null,
        "stop_pending": false,
        "settlement_sequence": null
    });
    assert_eq!(history_wire(&instance), assigned.to_string());
    let agent = Agent::admit(&instance.origin, assignment);
    let execution = agent.execution;
    let first_claim = agent.claim(&instance.origin, &first);
    let second_claim = agent.claim(&instance.origin, &second);
    assert_ne!(first_claim, second_claim);
    let history = instance.history(run);
    let mut claimed = [(&first, &first_claim), (&second, &second_claim)];
    claimed.sort_unstable_by_key(|(issue, _)| issue.as_str());
    let claims = claimed.map(|(issue, id)| {
        json!({"id":id,"issue_id":issue,"state_entry":1,"outcome":null,"handoff":null})
    });
    assert_eq!(history["claims"], json!(claims));
    assert_eq!(history["phase"], "running");
    assert_eq!(history["project_id"], "default");
    for unauthorized in [RUNNER, actor.as_str(), key] {
        for path in [
            format!("/v1/agents/{run}"),
            format!("/v1/issues/{first}/runs/{run}"),
        ] {
            assert_eq!(
                http()
                    .get(format!("{url}{path}"))
                    .bearer_auth(unauthorized)
                    .send()
                    .unwrap()
                    .status(),
                403
            );
        }
    }

    let issue_history = |instance: &NamedInstance, issue: &str| {
        http()
            .get(format!("{}/v1/issues/{issue}/runs/{run}", instance.url))
            .bearer_auth(&instance.owner)
            .send()
            .unwrap()
    };
    assert_eq!(issue_history(&instance, &third).status(), 404);
    let inspect = |url: &str, issue: &str, key: &str| {
        http()
            .get(format!("{url}/v1/issues/{issue}/runs/{run}/usage"))
            .bearer_auth(key)
            .send()
            .unwrap()
    };
    assert_eq!(inspect(url, &third, &instance.owner).status(), 404);
    assert_eq!(inspect(url, &first, key).status(), 403);
    let inspect_qualified = |project: &str, issue: &str, key: &str| {
        http()
            .get(format!(
                "{url}/v1/projects/{project}/issues/{issue}/runs/{run}/usage"
            ))
            .bearer_auth(key)
            .send()
            .unwrap()
    };
    for project in ["default", "unknown-project"] {
        assert_eq!(inspect_qualified(project, &first, key).status(), 403);
        assert_eq!(
            http()
                .get(format!(
                    "{url}/v1/projects/{project}/issues/{first}/runs/{run}"
                ))
                .bearer_auth(key)
                .send()
                .unwrap()
                .status(),
            403
        );
    }
    assert_eq!(
        inspect_qualified("default", &third, &instance.owner).status(),
        404
    );
    let pending_usage = inspect(url, &second, &instance.owner)
        .json::<Value>()
        .unwrap();
    assert_eq!(pending_usage["usage"], Value::Null);
    assert_eq!(
        inspect_qualified("default", &second, &instance.owner)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        pending_usage
    );
    let window = |instance: &NamedInstance| export(instance, "0", "9223372036854775807", None);
    assert_eq!(window(&instance)["items"], json!([]));

    let report = json!({"execution_id":execution,"report":{
        "process":{"status":"exited","code":7,"checkouts":[]},
        "usage":{"input_tokens":41,"output_tokens":0,"cache_write_tokens":-1,
                 "effort_applied":false,"scope":"provider-thread-total",
                 "reporter_fixture":{"extra":[null,42,{"detail":true}]}}
    }});
    let finish = |instance: &NamedInstance| {
        post(
            &format!("{}/v1/runs/{run}/finish", instance.origin),
            key,
            report.clone(),
        )
    };
    let receipt: Value = finish(&instance)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    drop(finish(&instance).error_for_status().unwrap());
    let before_stop = instance.history(run);
    assert_eq!(before_stop["settlement"], receipt);
    assert_eq!(before_stop["stop_pending"], true);
    assert_eq!(receipt["usage"]["cache_write_tokens"], Value::Null);
    assert_eq!(receipt["usage"]["raw"]["cache_write_tokens"], -1);
    assert_eq!(receipt["usage"]["effort_applied"], false);
    assert_eq!(receipt["usage"]["raw"], report["report"]["usage"]);
    let before_stop_wire = history_wire(&instance);
    assert_eq!(before_stop_wire, before_stop.to_string());
    let expected = window(&instance);
    let item = &expected["items"][0];
    assert_eq!(expected["items"].as_array().unwrap().len(), 1);
    assert_eq!(item["run_id"], run);
    assert_eq!(item["usage_scope"], "agent_run");
    assert!(item.get("issue_id").is_none());
    assert_eq!(item["usage"], receipt["usage"]);
    let scope = |instance: &NamedInstance, issue: &str| {
        let output = instance
            .instance_cli()
            .args(["agent", "history", run])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let history: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(history["project_id"], "default");
        assert_eq!(history, instance.history(run));
        let usage = instance.issue(&["usage", issue, "--run", run]);
        assert_eq!(usage["usage_scope"], "agent_run");
        assert_eq!(usage["phase"], "settled");
        assert_eq!(usage["usage"], receipt["usage"]);
        let detail = json!({"issue_id": issue, "run": history});
        assert_eq!(instance.issue(&["show", issue, "--run", run]), detail);
        let issue_number = instance.issue(&["show", issue])["number"].to_string();
        let numbered = format!("work/default/{issue_number}");
        assert_eq!(instance.issue(&["show", &numbered, "--run", run]), detail);
        assert_eq!(instance.issue(&["usage", &numbered, "--run", run]), usage);
        assert_eq!(
            issue_history(instance, issue)
                .error_for_status()
                .unwrap()
                .text()
                .unwrap(),
            detail.to_string()
        );
        let view = instance.issue(&["show", issue]);
        assert_eq!(view["recent_claims"][0]["run_id"], run);
        assert_eq!(view["recent_claims"][0]["outcome"], "stalled");
    };
    scope(&instance, &first);
    scope(&instance, &second);
    drop(agent);
    stop_server(server);
    let restored = root.path().join("restored");
    let source = super::named_backup::Snapshot::new(root.path(), &instance).unwrap();
    let restored_db = source.verify_and_restore(&restored);
    let persisted_project: String =
        Connection::open_with_flags(restored_db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap()
            .query_row("SELECT agent_project FROM runs WHERE id=?", [run], |row| {
                row.get(0)
            })
            .unwrap();
    assert_eq!(before_stop["project_id"], persisted_project);

    let (_server, instance) = NamedInstance::open(restored, "work", instance.owner);
    let restore_status =
        || deployment::success(instance.instance_cli().args(["restore", "status"]));
    let hold = restore_status();
    assert!(hold["restore_id"].is_string());
    assert_eq!(window(&instance), expected);
    assert_eq!(
        finish(&instance)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        receipt
    );
    assert_eq!(history_wire(&instance), before_stop_wire);
    assert_eq!(issue_history(&instance, &third).status(), 404);
    scope(&instance, &first);
    scope(&instance, &second);
    stop(&instance.origin, run, &Uuid::new_v4().to_string());
    assert_eq!(instance.history(run)["stop_pending"], true);
    stop(&instance.origin, run, &execution.to_string());
    assert_eq!(instance.history(run)["stop_pending"], false);
    assert_eq!(window(&instance), expected);
    assert_eq!(restore_status(), hold);
}

#[test]
fn project_observer_reads_safe_run_history_and_numeric_usage_over_http() {
    let root = TempDir::new().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let actor = activation::named_actor(&instance, root.path());
    let (issue, run, _, receipt) = accepted(
        &instance,
        "observe project run",
        json!({
            "input_tokens": 11, "output_tokens": 0, "cache_write_tokens": -1,
            "scope": "per_attempt", "model": "supplier-private", "raw_private": "provider-secret",
        }),
    );
    let grant_url = format!("{}/v1/integrations/tracer/grant", instance.url);
    let grant = |caps: &[&str]| {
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
                "grant":{"scope":"selected","project_ids":["default"],"capabilities":caps},
            }))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
    };
    let cli = |key: &str, args: &[&str]| {
        instance
            .cli()
            .env("SHUNT_API_KEY", key)
            .env("SHUNT_PROJECT", "work/default")
            .args(args)
            .output()
            .unwrap()
    };
    let read = |key: &str, args: &[&str]| {
        let out = cli(key, args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let denied = |args: &[&str]| {
        let out = cli(&actor, args);
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("HTTP 403"),
            "{out:?}"
        );
    };
    denied(&["agent", "list"]);
    grant(&["read-runs"]);
    let list = read(&actor, &["agent", "list"]);
    assert_eq!(list["items"][0]["run_id"], run);
    let detail = read(&actor, &["agent", "history", &run]);
    assert_eq!(detail["claims"][0]["issue_id"], issue);
    assert_eq!(detail["status"], "finished");
    assert!(detail.get("logs").is_none());
    assert!(detail.get("settlement").is_none());
    assert!(detail.get("runner").is_none());
    denied(&["usage", "show", &run]);

    grant(&["read-usage"]);
    denied(&["agent", "history", &run]);
    let usage = read(&actor, &["usage", "show", &run]);
    assert_eq!(usage["run_id"], run);
    assert_eq!(
        usage["counters"],
        json!({
            "input_tokens":11,"output_tokens":0,"cache_read_tokens":null,"cache_write_tokens":null,
        })
    );
    assert!(!usage.to_string().contains("provider-secret"));
    assert!(!usage.to_string().contains("supplier-private"));
    assert!(usage.get("claims").is_none());
    let export = ["usage", "export", "--since", "0", "--until", "9000000000"];
    assert_eq!(read(&actor, &export)["items"][0], usage);
    assert_eq!(
        read(&instance.owner, &export)["items"][0]["usage"],
        receipt["usage"]
    );
}
