use super::*;
use crate::declarations::{agent_history, connect_work};

fn approve_or_reject(url: &str, child: &str, decision: &str) {
    post(
        &format!("{url}/v1/issues/{child}/review"),
        USER,
        json!({"base_version":1,"decision":decision}),
    )
    .error_for_status()
    .unwrap();
}

fn propose_blocker(url: &str, key: &str, run: &str, claim: &str, execution: &str) -> Value {
    run_cli(
        url,
        key,
        &[
            "propose",
            run,
            "--claim-id",
            claim,
            "--execution-id",
            execution,
            "--task",
            "proposed prerequisite",
            "--blocks-parent",
        ],
    )
}

#[test]
fn sibling_claims_record_distinct_handoffs_and_clear_independently() {
    let fixture = Fixture::new();
    let (_server, url) = fixture.server("");
    let first = new_issue(&url, "first parent");
    let second = new_issue(&url, "second parent");
    let (_stream, agent, execution) = admit_agent(&url);
    let key = agent["run_key"].as_str().unwrap();
    let run = agent["run_id"].as_str().unwrap();
    let execution_text = execution.to_string();
    let first_route = claim_issue(&url, &agent, execution, &first);
    let second_route = claim_issue(&url, &agent, execution, &second);
    let first_claim = first_route.rsplit('/').next().unwrap();
    let second_claim = second_route.rsplit('/').next().unwrap();
    let base = cli(&url, &["show", &first]);
    let handoff = |route: &str, credential: &str, execution: Uuid, base_version: &Value| {
        post(
            &format!("{route}/handoff"),
            credential,
            json!({"execution_id":execution,"base_version":base_version}),
        )
    };
    assert_eq!(
        handoff(&first_route, key, execution, &base["version"]).status(),
        409
    );

    let first_child = propose_blocker(&url, key, run, first_claim, &execution_text);
    let second_child = propose_blocker(&url, key, run, second_claim, &execution_text);
    let first_child = first_child["issue_id"].as_str().unwrap();
    let second_child = second_child["issue_id"].as_str().unwrap();
    let first_before = cli(&url, &["show", &first]);
    let second_before = cli(&url, &["show", &second]);
    assert_eq!(
        handoff(&first_route, key, execution, &base["version"]).status(),
        409
    );
    assert_eq!(
        handoff(&first_route, USER, execution, &first_before["version"]).status(),
        403
    );
    assert_eq!(
        handoff(&first_route, key, Uuid::new_v4(), &first_before["version"]).status(),
        403
    );

    let first_version = first_before["version"].to_string();
    let first_receipt = run_cli(
        &url,
        key,
        &[
            "handoff",
            run,
            "--claim-id",
            first_claim,
            "--execution-id",
            &execution_text,
            "--base-version",
            &first_version,
        ],
    );
    assert_eq!(
        first_receipt["blockers"],
        json!([{"issue_id":first_child,"canonical_issue_id":first_child}])
    );
    let blocked = cli(&url, &["show", &first]);
    assert_eq!(blocked["status"], "blocked");
    assert_eq!(blocked["workflow_state"], first_before["workflow_state"]);
    assert_eq!(
        blocked["state_entry_version"],
        first_before["state_entry_version"]
    );
    assert!(blocked["claim"].is_null());
    assert_eq!(cli(&url, &["show", &second]), second_before);
    let second_receipt = handoff(&second_route, key, execution, &second_before["version"])
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .unwrap();
    assert_eq!(
        second_receipt["blockers"],
        json!([{"issue_id":second_child,"canonical_issue_id":second_child}])
    );
    let history = agent_history(&url, run);
    for (claim, receipt) in [
        (first_claim, &first_receipt),
        (second_claim, &second_receipt),
    ] {
        let record = history["claims"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == claim)
            .unwrap();
        assert_eq!(record["outcome"], "handed_off");
        assert_eq!(&record["handoff"], receipt);
    }

    approve_or_reject(&url, first_child, "reject");
    let cleared = cli(&url, &["show", &first]);
    assert_eq!(
        cleared["state_entry_version"],
        first_before["state_entry_version"]
    );
    wait_until(|| {
        queue(&url, &agent, execution)
            .iter()
            .any(|issue| issue["issue"] == first)
    });
    assert!(
        !queue(&url, &agent, execution)
            .iter()
            .any(|issue| issue["issue"] == second)
    );
    assert_eq!(cli(&url, &["show", &second])["status"], "blocked");
    assert_eq!(
        handoff(&first_route, key, execution, &first_before["version"])
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        first_receipt
    );
    assert_eq!(
        handoff(&first_route, key, execution, &cleared["version"]).status(),
        409
    );
    assert_eq!(
        handoff(&second_route, key, execution, &second_before["version"])
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        second_receipt
    );
    assert_eq!(cli(&url, &["show", &first]), cleared);

    let next_route = claim_issue(&url, &agent, execution, &first);
    assert_ne!(next_route, first_route);
    assert_eq!(
        handoff(&next_route, key, execution, &cleared["version"]).status(),
        409
    );
    post(
        &format!("{next_route}/action"), key,
        json!({"execution_id":execution,"action":"complete","body":{"base_version":cleared["version"],"workflow_revision":shunt::workflow::WORKFLOW_REVISION}}),
    ).error_for_status().unwrap();
    let done = cli(&url, &["show", &first]);
    assert_ne!(done["state_entry_version"], cleared["state_entry_version"]);
    assert_eq!(
        handoff(&next_route, key, execution, &done["version"]).status(),
        403
    );
    let events = issue_activity(&url, &first, 0);
    assert_eq!(
        events
            .iter()
            .filter(|e| e["kind"] == "claim_handoff_confirmed")
            .count(),
        1
    );
}

#[test]
fn admitted_agent_advances_one_live_claim_and_hands_off_the_other() {
    let fixture = Fixture::new();
    let (_server, url) = fixture.server("");
    let first = new_issue(&url, "advance with sibling");
    let second = new_issue(&url, "hand off with sibling");
    let (_stream, agent, execution) = admit_agent(&url);
    let key = agent["run_key"].as_str().unwrap();
    let run = agent["run_id"].as_str().unwrap();
    let execution_text = execution.to_string();

    let first_route = claim_issue(&url, &agent, execution, &first);
    let second_route = claim_issue(&url, &agent, execution, &second);
    let first_claim = first_route.rsplit('/').next().unwrap();
    let second_claim = second_route.rsplit('/').next().unwrap();
    assert_ne!(first_claim, second_claim);

    let first_before = cli(&url, &["show", &first]);
    let second_before = cli(&url, &["show", &second]);
    for (view, claim) in [(&first_before, first_claim), (&second_before, second_claim)] {
        assert_eq!(view["status"], "claimed");
        assert_eq!(view["workflow_state"], WorkflowStateId::IMPLEMENT.as_str());
        assert_eq!(view["claim"]["id"], claim);
        assert_eq!(view["claim"]["run_id"], run);
    }
    let live_claims = agent_history(&url, run)["claims"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(live_claims.len(), 2);
    assert!(live_claims.iter().all(|row| row["outcome"].is_null()));

    let first_version = first_before["version"].to_string();
    let workflow_revision = first_before["workflow_revision"].to_string();
    let transition = run_cli(
        &url,
        key,
        &[
            "take",
            run,
            "--claim-id",
            first_claim,
            "complete",
            "--execution-id",
            &execution_text,
            "--base-version",
            &first_version,
            "--workflow-revision",
            &workflow_revision,
        ],
    );
    assert_eq!(transition["state"], WorkflowStateId::DONE.as_str());
    assert_eq!(
        transition["version"].as_i64().unwrap(),
        first_before["version"].as_i64().unwrap() + 1
    );

    let advanced = cli(&url, &["show", &first]);
    assert_eq!(advanced["workflow_state"], WorkflowStateId::DONE.as_str());
    assert_eq!(advanced["workflow_state_category"], "terminal");
    assert_eq!(advanced["version"], transition["version"]);
    assert_eq!(advanced["state_entry_version"], transition["version"]);
    assert_ne!(
        advanced["state_entry_version"],
        first_before["state_entry_version"]
    );
    assert!(advanced["claim"].is_null());
    assert_eq!(advanced["strikes"], 0);
    assert_eq!(cli(&url, &["show", &second]), second_before);

    let after_transition = agent_history(&url, run);
    let find_claim = |history: &Value, claim: &str| {
        history["claims"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == claim)
            .expect("recorded claim")
            .clone()
    };
    assert_eq!(
        find_claim(&after_transition, first_claim)["outcome"],
        "transitioned"
    );
    assert!(find_claim(&after_transition, first_claim)["handoff"].is_null());
    assert!(find_claim(&after_transition, second_claim)["outcome"].is_null());

    let blocker = propose_blocker(&url, key, run, second_claim, &execution_text);
    let blocker = blocker["issue_id"].as_str().unwrap();
    let second_with_blocker = cli(&url, &["show", &second]);
    assert_eq!(second_with_blocker["status"], "claimed");
    assert_eq!(second_with_blocker["claim"]["id"], second_claim);
    let second_version = second_with_blocker["version"].to_string();
    let handoff = run_cli(
        &url,
        key,
        &[
            "handoff",
            run,
            "--claim-id",
            second_claim,
            "--execution-id",
            &execution_text,
            "--base-version",
            &second_version,
        ],
    );
    assert_eq!(handoff["base_version"], second_with_blocker["version"]);
    assert_eq!(
        handoff["blockers"],
        json!([{"issue_id": blocker, "canonical_issue_id": blocker}])
    );

    let blocked = cli(&url, &["show", &second]);
    assert_eq!(blocked["status"], "blocked");
    assert_eq!(blocked["workflow_state"], second_before["workflow_state"]);
    assert_eq!(
        blocked["state_entry_version"],
        second_before["state_entry_version"]
    );
    assert_eq!(
        blocked["version"].as_i64().unwrap(),
        second_with_blocker["version"].as_i64().unwrap() + 1
    );
    assert!(blocked["claim"].is_null());
    assert_eq!(blocked["strikes"], 0);
    assert_eq!(blocked["blockers"][0]["issue_id"], blocker);
    assert_eq!(cli(&url, &["show", &first]), advanced);

    let history = agent_history(&url, run);
    assert_eq!(history["claims"].as_array().unwrap().len(), 2);
    let first_record = find_claim(&history, first_claim);
    assert_eq!(first_record["issue_id"], first);
    assert_eq!(
        first_record["state_entry"],
        first_before["state_entry_version"]
    );
    assert_eq!(first_record["outcome"], "transitioned");
    assert!(first_record["handoff"].is_null());

    let second_record = find_claim(&history, second_claim);
    assert_eq!(second_record["issue_id"], second);
    assert_eq!(
        second_record["state_entry"],
        second_before["state_entry_version"]
    );
    assert_eq!(second_record["outcome"], "handed_off");
    assert_eq!(second_record["handoff"], handoff);

    assert_eq!(
        advanced["recent_claims"],
        json!([{
            "id": first_claim,
            "run_id": run,
            "state_entry": first_before["state_entry_version"],
            "outcome": "transitioned"
        }])
    );
    assert_eq!(
        blocked["recent_claims"],
        json!([{
            "id": second_claim,
            "run_id": run,
            "state_entry": second_before["state_entry_version"],
            "outcome": "handed_off"
        }])
    );

    let first_events = issue_activity(&url, &first, 0);
    assert_eq!(
        first_events
            .iter()
            .filter(|event| event["kind"] == "issue_transitioned"
                && event["claim_id"] == first_claim
                && event["run_id"] == run
                && event["action"] == "complete"
                && event["workflow_state"] == WorkflowStateId::DONE.as_str())
            .count(),
        1
    );
    assert!(
        first_events
            .iter()
            .all(|event| event["kind"] != "claim_handoff_confirmed")
    );

    let second_events = issue_activity(&url, &second, 0);
    assert_eq!(
        second_events
            .iter()
            .filter(|event| event["kind"] == "claim_handoff_confirmed"
                && event["claim_id"] == second_claim
                && event["run_id"] == run)
            .count(),
        1
    );
    assert!(
        second_events
            .iter()
            .all(|event| event["kind"] != "issue_transitioned")
    );
}

#[test]
fn failure_after_handoff_writes_leaves_claim_strikes_and_evidence_intact() {
    let fixture = Fixture::new();
    let (server, url) = fixture.server("");
    let parent = new_issue(&url, "parent");
    let (stream, agent, execution) = admit_agent(&url);
    let key = agent["run_key"].as_str().unwrap();
    let run = agent["run_id"].as_str().unwrap();
    let route = claim_issue(&url, &agent, execution, &parent);
    let claim_path = route.strip_prefix(&url).unwrap();
    let claim = route.rsplit('/').next().unwrap();
    propose_blocker(&url, key, run, claim, &execution.to_string());
    drop(stream);
    drop(server);
    {
        let db = Connection::open(&fixture.db).unwrap();
        db.execute("UPDATE issues SET strikes=2 WHERE id=?", [&parent])
            .unwrap();
        fail_activity(&fixture.db, "claim_handoff_confirmed");
    }
    let declaration =
        serde_json::to_value(shunt::runner_declaration::Declaration::local_command()).unwrap();
    let reconnect = |url: &str| {
        let stream = connect_work(url, RUNNER, &declaration, WAIT)
            .error_for_status()
            .unwrap();
        post(
            &format!("{url}/v1/runs/{run}/ownership"),
            RUNNER,
            json!({"execution_id":execution,"observation":"live"}),
        )
        .error_for_status()
        .unwrap();
        stream
    };
    let (server, url) = fixture.server("");
    let stream = reconnect(&url);
    let before = cli(&url, &["show", &parent]);
    let handoff = |url: &str| {
        post(
            &format!("{url}{claim_path}/handoff"),
            key,
            json!({"execution_id":execution,"base_version":before["version"]}),
        )
    };
    assert_eq!(before["strikes"], 2);
    assert_eq!(handoff(&url).status(), 500);
    assert_eq!(cli(&url, &["show", &parent]), before);
    drop(stream);
    drop(server);
    {
        let db = Connection::open(&fixture.db).unwrap();
        for query in [
            "SELECT count(*) FROM claim_handoffs",
            "SELECT count(*) FROM activity WHERE kind='claim_handoff_confirmed'",
        ] {
            assert_eq!(
                db.query_row(query, [], |row| row.get::<_, i64>(0)).unwrap(),
                0
            );
        }
        db.execute_batch("DROP TRIGGER injected_failure").unwrap();
    }
    let (server, url) = fixture.server("");
    let stream = reconnect(&url);
    let receipt = handoff(&url)
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .unwrap();
    drop(stream);
    drop(server);
    let (server, url) = fixture.server("");
    let stream = reconnect(&url);
    assert_eq!(
        handoff(&url)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        receipt
    );
    let after = cli(&url, &["show", &parent]);
    assert_eq!(after["strikes"], 0);
    assert_eq!(after["state_entry_version"], before["state_entry_version"]);
    assert_eq!(
        after["version"].as_i64().unwrap(),
        before["version"].as_i64().unwrap() + 1
    );
    assert_eq!(after["status"], "blocked");
    let finished = post(
        &format!("{url}/v1/runs/{run}/finish"), key,
        json!({"execution_id":execution,"report":{"process":{"status":"exited","code":7,"revision":"fixture"},"usage":null}}),
    ).error_for_status().unwrap().json::<Value>().unwrap();
    assert_eq!(finished["outcome"], "progress");
    drop(stream);
    let restored = crate::restore::restore_copy(&fixture, server);
    let db = Connection::open(restored.join("shunt.sqlite")).unwrap();
    let stored: (String, String, String, i64, String) = db
        .query_row(
            "SELECT a.issue_id,a.run_id,a.claim_id,h.base_version,h.blockers FROM activity a
         JOIN claim_handoffs h ON h.claim_id=a.claim_id WHERE a.kind='claim_handoff_confirmed'",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();
    let (stored_issue, stored_run, stored_claim, base_version, blockers) = stored;
    assert_eq!(
        (stored_issue, stored_run, stored_claim),
        (parent, run.into(), claim.into())
    );
    assert_eq!(json!(base_version), receipt["base_version"]);
    assert_eq!(
        serde_json::from_str::<Value>(&blockers).unwrap(),
        receipt["blockers"]
    );
}
