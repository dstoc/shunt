use super::blockers::new_issue;
use super::declarations::{agent_history, claim_fixture, launch_fixture};
use super::quarantine::{post, stop};
use super::restore::restore_copy;
use super::*;
use rusqlite::params;

pub(super) fn export(url: &str, since: &str, until: &str, cursor: Option<&str>) -> Value {
    let mut command = command();
    command
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", url)
        .env("SHUNT_PROJECT", "default")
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

pub(super) fn route_agent(url: &str, condition: &str) {
    let route = format!("{url}/v1/policy");
    let revision = http()
        .get(&route)
        .bearer_auth(USER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .unwrap()["revision"]
        .clone();
    let source = format!(
        "package shunt.routing\ndestination := {{\"kind\":\"agent\"}} if {{ {condition} }}"
    );
    http()
        .put(route)
        .bearer_auth(USER)
        .json(&json!({"base_revision":revision,"source":source}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
}

fn accepted(url: &str, task: &str, usage: Value) -> (String, String, String, Value) {
    let issue = blockers::new_default_issue(url, task);
    route_agent(url, &format!(r#"input.issue.id == "{issue}""#));
    let (_stream, offer) = launch_fixture(url);
    let run = offer["run_id"].as_str().unwrap().to_owned();
    let key = offer["run_key"].as_str().unwrap().to_owned();
    let execution = Uuid::new_v4();
    post(
        &format!("{url}/v1/runs/{run}/start"),
        &key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    claim_fixture(url, &run, &key, execution);
    assert_eq!(
        http()
            .get(format!("{url}/v1/runs/usage?since=0&until=1"))
            .bearer_auth(&key)
            .send()
            .unwrap()
            .status(),
        403
    );
    let body = json!({"execution_id":execution,"report":{
        "process":{"status":"exited","code":7,"checkouts":[]},
        "usage":usage
    }});
    let route = format!("{url}/v1/runs/{run}/finish");
    let reply = post(&route, &key, body.clone())
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .unwrap();
    assert_eq!(
        post(&route, &key, body)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        reply
    );
    stop(url, &run, &execution.to_string());
    (issue, run, key, reply)
}

fn timestamp(db: &Connection, run: &str, when: i64) {
    assert_eq!(
        db.execute(
            "UPDATE activity SET timestamp=? WHERE run_id=?
         AND kind IN ('run_finished','agent_cancelled')",
            params![when, run],
        )
        .unwrap(),
        1,
        "exactly one terminal event even after replay"
    );
    assert_eq!(
        db.execute(
            "UPDATE runs SET settlement_timestamp=? WHERE id=? AND settlement_sequence IS NOT NULL",
            params![when, run],
        )
        .unwrap(),
        1,
    );
}

#[test]
fn owner_exports_settlement_windows_and_resumes_through_timestamp_ties() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    let empty = json!({"items":[], "next_cursor":null});
    assert_eq!(export(&url, "100", "110", None), empty);
    let configured: Value = http()
        .get(format!("{url}/v1/projects/default/pickup"))
        .bearer_auth(USER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    post(
        &format!("{url}/v1/projects"),
        USER,
        json!({"id":"ops","name":"Ops Team","workflow_id":configured["default_workflow_id"],
            "workflow_revision":shunt::workflow::WORKFLOW_REVISION}),
    )
    .error_for_status()
    .unwrap();
    let seed = blockers::new_default_issue(&url, "settled seed issue");
    drop(server);
    let db = Connection::open(&f.db).unwrap();
    db.execute(
        "WITH RECURSIVE numbers(n) AS (
             SELECT 1 UNION ALL SELECT n+1 FROM numbers WHERE n<100000
         )
         INSERT INTO activity(timestamp,kind,actor,issue_id,workflow_state)
         SELECT CASE WHEN n<=50000 THEN 90 ELSE 100 END,
             'artifact_published','user',?,'implement' FROM numbers",
        [&seed],
    )
    .unwrap();
    db.execute(
        "INSERT INTO runs(id,issue_id,runner,seed_id,launch,assignment_deadline,recovery)
         VALUES('legacy-settlement',?,(SELECT id FROM runners),(SELECT seed_id FROM runners),'{}',0,'launch_timeout')",
        [&seed],
    )
    .unwrap();
    db.execute(
        "INSERT INTO activity(timestamp,kind,actor,issue_id,run_id)
         VALUES(100,'run_finished','server',?,'legacy-settlement')",
        [&seed],
    )
    .unwrap();
    db.execute(
        "UPDATE runs SET settlement_timestamp=100,settlement_sequence=last_insert_rowid()
         WHERE id='legacy-settlement'",
        [],
    )
    .unwrap();
    drop(db);

    let (server, url) = f.server("");
    assert_eq!(export(&url, "100", "110", None), empty);
    let (first, first_run, first_key, first_receipt) = accepted(
        &url,
        "failed command with usage",
        json!({"input_tokens":11,"output_tokens":0,"cache_write_tokens":-1,"scope":"per_attempt"}),
    );
    let cancelled = blockers::new_default_issue(&url, "complete before start");
    route_agent(&url, &format!(r#"input.issue.id == "{cancelled}""#));
    let (stream, offer) = launch_fixture(&url);
    let cancelled_run = offer["run_id"].as_str().unwrap();
    post(
        &format!("{url}/v1/agents/{cancelled_run}/cancel"),
        USER,
        Value::Null,
    )
    .error_for_status()
    .unwrap();
    drop(stream);
    let ties: Vec<_> = (0..31)
        .map(|n| {
            let (issue, run, _, _) = accepted(&url, &format!("timestamp tie {n}"), Value::Null);
            (issue, run)
        })
        .collect();
    let (_, outside, _, _) = accepted(&url, "at exclusive end", Value::Null);
    drop(server);
    let db = Connection::open(&f.db).unwrap();
    for (run, when) in [(&*first_run, 105), (cancelled_run, 100), (&*outside, 110)] {
        timestamp(&db, run, when);
    }
    for (_, run) in &ties {
        timestamp(&db, run, 100);
    }
    drop(db);

    let (server, url) = f.server("");
    let endpoint = format!("{url}/v1/runs/usage");
    let sibling = format!("{url}/v1/projects/ops/runs/usage");
    let window = [("since", "100"), ("until", "110")];
    for path in [&endpoint, &sibling] {
        for key in [None, Some(RUNNER), Some(EXTERNAL), Some(&first_key)] {
            let request = http().get(path).query(&window);
            let response = match key {
                Some(key) => request.bearer_auth(key),
                None => request,
            }
            .send()
            .unwrap();
            assert_eq!(response.status(), 403);
        }
    }
    let first_page = export(&url, "100", "110", None);
    let items = first_page["items"].as_array().unwrap();
    assert_eq!(items.len(), 32);
    assert_eq!(
        items[0],
        json!({"usage_scope":"agent_run","run_id":cancelled_run,
        "settled_at":100,"outcome":null,"recovery":"cancelled","usage":null})
    );
    for (row, (_, run)) in items[1..].iter().zip(&ties) {
        assert_eq!(row["usage_scope"], "agent_run");
        assert_eq!(row["run_id"], *run);
        assert_eq!(row["settled_at"], 100);
        assert!(row["usage"].is_null());
    }
    let cursor = first_page["next_cursor"].as_str().unwrap();
    assert_eq!(
        http()
            .get(&sibling)
            .bearer_auth(USER)
            .query(&window)
            .query(&[("cursor", cursor)])
            .send()
            .unwrap()
            .status(),
        422
    );
    let page: Value = http()
        .get(&endpoint)
        .bearer_auth(USER)
        .query(&[("since", "100"), ("until", "110")])
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(page, first_page);
    assert_eq!(export(&url, "106", "110", None), empty);
    let continued = export(&url, "100", "110", Some(cursor));
    assert_eq!(
        continued,
        json!({"items":[
        {"usage_scope":"agent_run","run_id":first_run,"settled_at":105,
         "outcome":"stalled","recovery":null,"usage":first_receipt["usage"]}
    ],"next_cursor":null})
    );
    let per_run = cli(&url, &["usage", &first, "--run", &first_run]);
    assert_eq!(per_run["usage"], continued["items"][0]["usage"]);
    for query in [
        vec![("since", "100"), ("until", "111"), ("cursor", cursor)],
        vec![("since", "110"), ("until", "110")],
        vec![("since", "100"), ("until", "110"), ("cursor", "malformed")],
    ] {
        assert_eq!(
            http()
                .get(&endpoint)
                .bearer_auth(USER)
                .query(&query)
                .send()
                .unwrap()
                .status(),
            422
        );
    }

    let (_, late_run, _, _) = accepted(&url, "settles after the snapshot", Value::Null);
    drop(server);
    let db = Connection::open(&f.db).unwrap();
    timestamp(&db, &late_run, 100);
    drop(db);
    let (_server, url) = f.server("");
    assert_eq!(export(&url, "100", "110", Some(cursor)), continued);
    let fresh = export(&url, "100", "110", None);
    assert_eq!(fresh["items"], first_page["items"]);
    let tail = export(&url, "100", "110", fresh["next_cursor"].as_str());
    assert_eq!(
        tail,
        json!({"items":[
        {"usage_scope":"agent_run","run_id":late_run,"settled_at":100,
         "outcome":"stalled","recovery":null,"usage":null},
        continued["items"][0],
    ],"next_cursor":null})
    );
}

#[test]
fn one_export_row_for_multiple_claims_survives_held_restore() {
    let mut f = Fixture::new();
    let (server, url) = f.server("");
    let first = new_issue(&url, "first claimed issue");
    let second = new_issue(&url, "second claimed issue");
    let third = new_issue(&url, "unclaimed issue");
    route_agent(&url, &format!(r#"input.issue.id != "{third}""#));
    let (stream, offer) = launch_fixture(&url);
    let run = offer["run_id"].as_str().unwrap();
    let key = offer["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    let path = format!("{url}/v1/runs/{run}");
    let history_wire = |url: &str| {
        http()
            .get(format!("{url}/v1/agents/{run}"))
            .bearer_auth(USER)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .unwrap()
    };
    let registered = register_fixture_runner(&url, RUNNER).unwrap();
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
    assert_eq!(history_wire(&url), assigned.to_string());
    post(
        &format!("{path}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    let first_claim = claim_fixture(&url, run, key, execution);
    wait_until(|| cli(&url, &["show", &second])["hold_reason"].is_null());
    let second_claim = claim_fixture(&url, run, key, execution);
    assert_ne!(first_claim, second_claim);
    let history = agent_history(&url, run);
    let mut claimed = [(&first, &first_claim), (&second, &second_claim)];
    claimed.sort_unstable_by_key(|(issue, _)| issue.as_str());
    let claims = claimed.map(|(issue, id)| {
        json!({"id":id,"issue_id":issue,"state_entry":1,"outcome":null,"handoff":null})
    });
    assert_eq!(history["claims"], json!(claims));
    assert_eq!(history["phase"], "running");
    assert_eq!(history["project_id"], "default");
    for unauthorized in [RUNNER, EXTERNAL, key] {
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

    let issue_history = |url: &str, issue: &str| {
        http()
            .get(format!("{url}/v1/issues/{issue}/runs/{run}"))
            .bearer_auth(USER)
            .send()
            .unwrap()
    };
    assert_eq!(issue_history(&url, &third).status(), 404);
    let inspect = |url: &str, issue: &str, key| {
        http()
            .get(format!("{url}/v1/issues/{issue}/runs/{run}/usage"))
            .bearer_auth(key)
            .send()
            .unwrap()
    };
    assert_eq!(inspect(&url, &third, USER).status(), 404);
    assert_eq!(inspect(&url, &first, key).status(), 403);
    let inspect_qualified = |project: &str, issue: &str, key| {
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
    assert_eq!(inspect_qualified("default", &third, USER).status(), 404);
    let pending_usage = inspect(&url, &second, USER).json::<Value>().unwrap();
    assert_eq!(pending_usage["usage"], Value::Null);
    assert_eq!(
        inspect_qualified("default", &second, USER)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        pending_usage
    );
    let window = |url| export(url, "0", "9223372036854775807", None);
    assert_eq!(window(&url)["items"], json!([]));

    let report = json!({"execution_id":execution,"report":{
        "process":{"status":"exited","code":7,"checkouts":[]},
        "usage":{"input_tokens":41,"output_tokens":0,"cache_write_tokens":-1,
                 "effort_applied":false,"scope":"provider-thread-total",
                 "reporter_fixture":{"extra":[null,42,{"detail":true}]}}
    }});
    let finish = |url: &str| post(&format!("{url}/v1/runs/{run}/finish"), key, report.clone());
    let receipt: Value = finish(&url).error_for_status().unwrap().json().unwrap();
    drop(finish(&url).error_for_status().unwrap());
    let before_stop = agent_history(&url, run);
    assert_eq!(before_stop["settlement"], receipt);
    assert_eq!(before_stop["stop_pending"], true);
    assert_eq!(receipt["usage"]["cache_write_tokens"], Value::Null);
    assert_eq!(receipt["usage"]["raw"]["cache_write_tokens"], -1);
    assert_eq!(receipt["usage"]["effort_applied"], false);
    assert_eq!(receipt["usage"]["raw"], report["report"]["usage"]);
    let before_stop_wire = history_wire(&url);
    assert_eq!(before_stop_wire, before_stop.to_string());
    let expected = window(&url);
    let item = &expected["items"][0];
    assert_eq!(expected["items"].as_array().unwrap().len(), 1);
    assert_eq!(item["run_id"], run);
    assert_eq!(item["usage_scope"], "agent_run");
    assert!(item.get("issue_id").is_none());
    assert_eq!(item["usage"], receipt["usage"]);
    let scope = |url: &str, issue: &str| {
        let output = command()
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", url)
            .args(["agent", "history", run])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let history: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(history["project_id"], "default");
        assert_eq!(history, agent_history(url, run));
        let usage = cli(url, &["usage", issue, "--run", run]);
        assert_eq!(usage["usage_scope"], "agent_run");
        assert_eq!(usage["phase"], "settled");
        assert_eq!(usage["usage"], receipt["usage"]);
        let detail = json!({"issue_id": issue, "run": history});
        assert_eq!(cli(url, &["show", issue, "--run", run]), detail);
        let issue_number = cli(url, &["show", issue])["number"].to_string();
        let numbered = format!("default/{issue_number}");
        assert_eq!(cli(url, &["show", &numbered, "--run", run]), detail);
        assert_eq!(cli(url, &["usage", &numbered, "--run", run]), usage);
        assert_eq!(
            issue_history(url, issue)
                .error_for_status()
                .unwrap()
                .text()
                .unwrap(),
            detail.to_string()
        );
        let view = cli(url, &["show", issue]);
        assert_eq!(view["recent_claims"][0]["run_id"], run);
        assert_eq!(view["recent_claims"][0]["outcome"], "stalled");
    };
    scope(&url, &first);
    scope(&url, &second);
    drop(stream);

    f.db = restore_copy(&f, server).join("shunt.sqlite");
    let persisted_project: String =
        Connection::open_with_flags(&f.db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap()
            .query_row("SELECT agent_project FROM runs WHERE id=?", [run], |row| {
                row.get(0)
            })
            .unwrap();
    assert_eq!(before_stop["project_id"], persisted_project);
    let (_server, url) = f.server("");
    assert_eq!(window(&url), expected);
    assert_eq!(
        finish(&url)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        receipt
    );
    assert_eq!(history_wire(&url), before_stop_wire);
    assert_eq!(issue_history(&url, &third).status(), 404);
    scope(&url, &first);
    scope(&url, &second);
    stop(&url, run, &Uuid::new_v4().to_string());
    assert_eq!(agent_history(&url, run)["stop_pending"], true);
    stop(&url, run, &execution.to_string());
    assert_eq!(agent_history(&url, run)["stop_pending"], false);
    assert_eq!(window(&url), expected);
}
