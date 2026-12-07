use super::*;
use crate::declarations::connect_work;
use crate::deployment::NamedInstance;
use crate::restore::stop_server;

fn approve_or_reject(instance: &NamedInstance, child: &str, decision: &str) {
    post(
        &format!("{}/v1/projects/default/issues/{child}/review", instance.url),
        &instance.owner,
        json!({"base_version":1,"decision":decision}),
    )
    .error_for_status()
    .unwrap();
}

fn propose_blocker(url: &str, key: &str, run: &str, parent: &str, execution: &str) -> Value {
    let output = proposal_command(url, key, run, execution)
        .args(["--title", "proposed prerequisite", "--blocks", parent])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr).trim(),
        "Submitted for approval."
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn sibling_claims_record_distinct_handoffs_and_clear_independently() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let url = instance.origin.as_str();
    let first = create_named(&instance, "first parent");
    let second = create_named(&instance, "second parent");
    let (_stream, agent, execution) = admit_named(&instance);
    let key = agent["run_key"].as_str().unwrap();
    let run = agent["run_id"].as_str().unwrap();
    let execution_text = execution.to_string();
    let first_route = claim_issue(url, &agent, execution, &first);
    let second_route = claim_issue(url, &agent, execution, &second);
    let first_claim = first_route.rsplit('/').next().unwrap();
    let second_claim = second_route.rsplit('/').next().unwrap();
    let base = instance.issue(&["show", &first]);
    let handoff = |issue: &str, credential: &str, execution: Uuid, base_version: &Value| {
        post(
            &format!("{url}/v1/agents/{run}/issues/{issue}/handoff"),
            credential,
            json!({"execution_id":execution,"base_version":base_version}),
        )
    };
    assert_eq!(
        handoff(&first, key, execution, &base["version"]).status(),
        409
    );

    let first_child = propose_blocker(url, key, run, &first, &execution_text);
    let second_child = propose_blocker(url, key, run, &second, &execution_text);
    let first_child = first_child["issue_id"].as_str().unwrap();
    let second_child = second_child["issue_id"].as_str().unwrap();
    let first_before = instance.issue(&["show", &first]);
    let second_before = instance.issue(&["show", &second]);
    assert_eq!(
        handoff(&first, key, execution, &base["version"]).status(),
        409
    );
    // The deployment rejects an owner key at the root run route.
    assert_eq!(
        handoff(&first, &instance.owner, execution, &first_before["version"]).status(),
        404
    );
    assert_eq!(
        handoff(&first, key, Uuid::new_v4(), &first_before["version"]).status(),
        403
    );

    let help = command()
        .args(["issue", "handoff", "--help"])
        .output()
        .unwrap();
    assert!(help.status.success());
    let help = String::from_utf8_lossy(&help.stdout);
    assert!(help.contains("shunt issue handoff"));
    assert!(help.contains("<ISSUE>") && help.contains("project/number"));
    assert!(help.contains("--base-version <BASE_VERSION>"));
    let old = command()
        .args(["run", "handoff", "--help"])
        .output()
        .unwrap();
    assert!(!old.status.success());
    let first_version = first_before["version"].to_string();
    for (missing, diagnostic) in [
        ("SHUNT_AGENT_RUN", "configure SHUNT_AGENT_RUN"),
        ("SHUNT_AGENT_EXECUTION", "configure SHUNT_AGENT_EXECUTION"),
        ("SHUNT_API_KEY", "configure SHUNT_API_KEY"),
    ] {
        let output = command()
            .env("SHUNT_AGENT_RUN", run)
            .env("SHUNT_AGENT_EXECUTION", &execution_text)
            .env("SHUNT_API_KEY", key)
            .env_remove(missing)
            .env("SHUNT_SERVER", url)
            .args(["issue", "handoff", &first, "--base-version", &first_version])
            .output()
            .unwrap();
        assert!(!output.status.success() && output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains(diagnostic));
    }
    assert_eq!(instance.issue(&["show", &first]), first_before);
    let number = first_before["number"].to_string();
    assert_eq!(
        post(
            &format!("{url}/v1/agents/{run}/issues/{number}/handoff?project=other"),
            key,
            json!({"execution_id":execution,"base_version":first_before["version"]}),
        )
        .status(),
        404
    );
    assert_eq!(instance.issue(&["show", &first]), first_before);
    let reference = format!("work/default/{number}");
    let first_receipt = handoff_cli(url, key, run, &execution_text, &reference, &first_version);
    assert_eq!(
        first_receipt["blockers"],
        json!([{"issue_id":first_child,"canonical_issue_id":first_child}])
    );
    let blocked = instance.issue(&["show", &first]);
    assert_eq!(blocked["status"], "blocked");
    assert_eq!(blocked["workflow_state"], first_before["workflow_state"]);
    assert_eq!(
        blocked["state_entry_version"],
        first_before["state_entry_version"]
    );
    assert!(blocked["claim"].is_null());
    assert_eq!(instance.issue(&["show", &second]), second_before);
    let second_receipt = handoff(&second, key, execution, &second_before["version"])
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .unwrap();
    assert_eq!(
        second_receipt["blockers"],
        json!([{"issue_id":second_child,"canonical_issue_id":second_child}])
    );
    let history = instance.history(run);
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

    approve_or_reject(&instance, first_child, "reject");
    let cleared = instance.issue(&["show", &first]);
    assert_eq!(
        cleared["state_entry_version"],
        first_before["state_entry_version"]
    );
    wait_until(|| {
        queue(url, &agent, execution)
            .iter()
            .any(|issue| issue["issue"] == first)
    });
    assert!(
        !queue(url, &agent, execution)
            .iter()
            .any(|issue| issue["issue"] == second)
    );
    assert_eq!(instance.issue(&["show", &second])["status"], "blocked");
    assert_eq!(
        handoff(&first, key, execution, &first_before["version"])
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        first_receipt
    );
    assert_eq!(
        handoff_cli(url, key, run, &execution_text, &number, &first_version),
        first_receipt
    );
    assert_eq!(
        handoff(&first, key, execution, &cleared["version"]).status(),
        403
    );
    assert_eq!(
        handoff(&second, key, execution, &second_before["version"])
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        second_receipt
    );
    assert_eq!(instance.issue(&["show", &first]), cleared);

    let next_route = claim_issue(url, &agent, execution, &first);
    assert_ne!(next_route, first_route);
    assert_eq!(
        handoff(&first, key, execution, &cleared["version"]).status(),
        409
    );
    post(
        &format!("{next_route}/action"), key,
        json!({"execution_id":execution,"action":"complete","body":{"base_version":cleared["version"],"workflow_revision":shunt::workflow::WORKFLOW_REVISION}}),
    ).error_for_status().unwrap();
    let done = instance.issue(&["show", &first]);
    assert_ne!(done["state_entry_version"], cleared["state_entry_version"]);
    assert_eq!(
        handoff(&first, key, execution, &done["version"]).status(),
        403
    );
    let events = crate::blockers::issue_activity_at(
        &format!(
            "{}/v1/projects/default/issues/{first}/activity",
            instance.url
        ),
        0,
        &instance.owner,
    );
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
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let url = instance.origin.as_str();
    let first = create_named(&instance, "advance with sibling");
    let second = create_named(&instance, "hand off with sibling");
    let (_stream, agent, execution) = admit_named(&instance);
    let key = agent["run_key"].as_str().unwrap();
    let run = agent["run_id"].as_str().unwrap();
    let execution_text = execution.to_string();

    let first_route = claim_issue(url, &agent, execution, &first);
    let second_route = claim_issue(url, &agent, execution, &second);
    let first_claim = first_route.rsplit('/').next().unwrap();
    let second_claim = second_route.rsplit('/').next().unwrap();
    assert_ne!(first_claim, second_claim);

    let first_before = instance.issue(&["show", &first]);
    let second_before = instance.issue(&["show", &second]);
    for (view, claim) in [(&first_before, first_claim), (&second_before, second_claim)] {
        assert_eq!(view["status"], "claimed");
        assert_eq!(view["claim"]["id"], claim);
        assert_eq!(view["claim"]["run_id"], run);
    }

    let first_version = first_before["version"].to_string();
    let workflow_revision = first_before["workflow_revision"].to_string();
    let output = command()
        .env("SHUNT_API_KEY", key)
        .env("SHUNT_AGENT_RUN", run)
        .env("SHUNT_AGENT_EXECUTION", &execution_text)
        .env("SHUNT_SERVER", url)
        .args([
            "issue",
            "transition",
            &first,
            "complete",
            "--base-version",
            &first_version,
            "--workflow-revision",
            &workflow_revision,
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let advanced = instance.issue(&["show", &first]);
    assert_eq!(advanced["workflow_state"], WorkflowStateId::DONE.as_str());
    assert_ne!(
        advanced["state_entry_version"],
        first_before["state_entry_version"]
    );
    assert!(advanced["claim"].is_null());
    assert_eq!(instance.issue(&["show", &second]), second_before);

    let blocker = propose_blocker(url, key, run, &second, &execution_text);
    let blocker = blocker["issue_id"].as_str().unwrap();
    let second_version = instance.issue(&["show", &second])["version"].to_string();
    handoff_cli(url, key, run, &execution_text, &second, &second_version);

    let blocked = instance.issue(&["show", &second]);
    assert_eq!(blocked["status"], "blocked");
    assert_eq!(blocked["workflow_state"], second_before["workflow_state"]);
    assert_eq!(
        blocked["state_entry_version"],
        second_before["state_entry_version"]
    );
    assert!(blocked["claim"].is_null());
    assert_eq!(instance.issue(&["show", &first]), advanced);

    let history = instance.history(run);
    let claims = history["claims"].as_array().unwrap();
    assert_eq!(claims.len(), 2);
    let claim_record = |claim: &str| {
        claims
            .iter()
            .find(|row| row["id"] == claim)
            .expect("recorded claim")
    };
    let first_record = claim_record(first_claim);
    assert_eq!(first_record["issue_id"], first);
    assert_eq!(first_record["outcome"], "transitioned");
    assert!(first_record["handoff"].is_null());

    let second_record = claim_record(second_claim);
    assert_eq!(second_record["issue_id"], second);
    assert_eq!(second_record["outcome"], "handed_off");
    assert_eq!(
        second_record["handoff"]["blockers"],
        json!([{"issue_id": blocker, "canonical_issue_id": blocker}])
    );
}

#[test]
fn failure_after_handoff_writes_leaves_claim_strikes_and_evidence_intact() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let parent = create_named(&instance, "parent");
    let (stream, agent, execution) = admit_named(&instance);
    let url = instance.origin.as_str();
    let database = instance.database();
    let key = agent["run_key"].as_str().unwrap();
    let run = agent["run_id"].as_str().unwrap();
    let route = claim_issue(url, &agent, execution, &parent);
    let claim = route.rsplit('/').next().unwrap();
    propose_blocker(url, key, run, &parent, &execution.to_string());
    let declaration = instance.default_declaration();
    drop(stream);
    stop_server(server);
    {
        let db = Connection::open(&database).unwrap();
        db.execute("UPDATE issues SET strikes=2 WHERE id=?", [&parent])
            .unwrap();
        fail_activity(&database, "claim_handoff_confirmed");
    }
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
    let (server, instance) = instance.reopen();
    let url = instance.origin.as_str();
    let stream = reconnect(url);
    let before = instance.issue(&["show", &parent]);
    let handoff = |url: &str| {
        post(
            &format!("{url}/v1/agents/{run}/issues/{parent}/handoff"),
            key,
            json!({"execution_id":execution,"base_version":before["version"]}),
        )
    };
    assert_eq!(before["strikes"], 2);
    assert_eq!(handoff(url).status(), 500);
    assert_eq!(instance.issue(&["show", &parent]), before);
    drop(stream);
    stop_server(server);
    {
        let db = Connection::open(&database).unwrap();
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
    let (server, instance) = instance.reopen();
    let url = instance.origin.as_str();
    let stream = reconnect(url);
    let receipt = handoff(url)
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .unwrap();
    drop(stream);
    stop_server(server);
    let (server, instance) = instance.reopen();
    let url = instance.origin.as_str();
    let stream = reconnect(url);
    assert_eq!(
        handoff(url)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        receipt
    );
    let after = instance.issue(&["show", &parent]);
    assert_eq!(after["strikes"], 0);
    assert_eq!(after["state_entry_version"], before["state_entry_version"]);
    assert_eq!(
        after["version"].as_i64().unwrap(),
        before["version"].as_i64().unwrap() + 1
    );
    assert_eq!(after["status"], "blocked");
    let finished = post(
        &format!("{url}/v1/runs/{run}/finish"), key,
        json!({"execution_id":execution,"report":{"process":{"status":"exited","code":7,"checkouts":[]},"usage":null}}),
    ).error_for_status().unwrap().json::<Value>().unwrap();
    assert_eq!(finished["outcome"], "progress");
    drop(stream);
    stop_server(server);
    let restored = root.path().join("restored");
    instance.restore_copy(&root.path().join("bundle"), &restored);
    let (server, restored) = NamedInstance::open(restored, "work", instance.owner);
    let mut expected = after;
    expected["pickup_hold_reason"] = json!("restore_hold");
    assert_eq!(restored.issue(&["show", &parent]), expected);
    stop_server(server);
    let db = Connection::open_with_flags(
        restored.database(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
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

#[test]
fn rejection_replays_one_parent_unblock_after_handoff() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let parent = create_named(&instance, "parent waiting for proposed work");
    let (runner_stream, agent, execution) = admit_named(&instance);
    let origin = &instance.origin;
    let url = &instance.url;
    let key = agent["run_key"].as_str().unwrap();
    let run = agent["run_id"].as_str().unwrap();
    let execution_text = execution.to_string();
    let claim_path = claim_issue(origin, &agent, execution, &parent);
    let claim = claim_path.rsplit('/').next().unwrap();
    let child = propose_blocker(origin, key, run, &parent, &execution_text);
    let child = child["issue_id"].as_str().unwrap();
    let sibling_blocker = create_named(&instance, "unrelated prerequisite");
    let sibling = instance.issue(&[
        "create",
        "--title",
        "still-blocked sibling",
        "--blocked-by",
        &sibling_blocker,
    ]);
    let sibling = sibling["issue_id"].as_str().unwrap();

    let show = |issue: &str| instance.issue(&["show", issue]);
    let claimed = show(&parent);
    let receipt = handoff_cli(
        origin,
        key,
        run,
        &execution_text,
        &parent,
        &claimed["version"].to_string(),
    );
    assert_eq!(
        receipt["blockers"],
        json!([{"issue_id":child,"canonical_issue_id":child}])
    );
    let handoff_record = || {
        instance.history(run)["claims"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == claim)
            .expect("original claim")
            .clone()
    };
    let saved_handoff = handoff_record();
    assert_eq!(saved_handoff["outcome"], "handed_off");
    assert_eq!(saved_handoff["handoff"], receipt);

    // Enroll after the original claim is released so sharing does not change
    // the consent required to arrange the handoff.
    let member_path = root.path().join("rejection-observer.key");
    let proof = ok(invoke(
        origin,
        &instance.owner,
        &["member", "key", "--key-file", member_path.to_str().unwrap()],
    ));
    let member = fs::read_to_string(member_path).unwrap();
    let member = member.trim();
    let member_id = "rejection-observer";
    let enrollment = ok(invoke(
        origin,
        &instance.owner,
        &[
            "--instance",
            "work",
            "member",
            "grant",
            member_id,
            "--fingerprint",
            proof["fingerprint"].as_str().unwrap(),
        ],
    ));
    assert_eq!(enrollment, json!({"id":member_id,"active":true}));

    let blocked = show(&parent);
    assert_eq!(blocked["status"], "blocked");
    assert!(blocked["claim"].is_null());
    assert_eq!(
        blocked["state_entry_version"],
        claimed["state_entry_version"]
    );
    let sibling_before = show(sibling);
    assert_eq!(sibling_before["status"], "blocked");
    assert_eq!(sibling_before["blockers"][0]["issue_id"], sibling_blocker);
    let pending = show(child);
    assert_eq!(pending["status"], "quarantined");

    let parent_route = format!("{url}/v1/projects/default/issues/{parent}/activity");
    let child_route = format!("{url}/v1/projects/default/issues/{child}/activity");
    let sibling_route = format!("{url}/v1/projects/default/issues/{sibling}/activity");
    let parent_filter = "kind=blocker_resolution_changed";
    let mut owner_feed = sse_stream(
        &format!("{parent_route}?snapshot=true&{parent_filter}"),
        &instance.owner,
        WAIT,
    );
    let mut member_feed = sse_stream(
        &format!("{parent_route}?snapshot=true&{parent_filter}"),
        member,
        WAIT,
    );
    let mut child_feed = sse_stream(
        &format!("{child_route}?snapshot=true&kind=proposal_rejected"),
        member,
        WAIT,
    );
    let mut sibling_feed = sse_stream(&format!("{sibling_route}?snapshot=true"), member, WAIT);
    let snapshot_cursor =
        |input: &mut BufReader<reqwest::blocking::Response>, issue: &str, before: &Value| {
            let snapshot = frame(input);
            assert_eq!(snapshot["type"], "snapshot");
            assert_eq!(snapshot["issue"]["issue_id"], issue);
            if before["status"] == "quarantined" {
                assert_eq!(snapshot["issue"]["status"], "quarantined");
            }
            assert_eq!(snapshot["issue"]["version"], before["version"]);
            snapshot["high_water"].as_i64().unwrap()
        };
    let owner_start = snapshot_cursor(&mut owner_feed, &parent, &blocked);
    let member_start = snapshot_cursor(&mut member_feed, &parent, &blocked);
    let child_start = snapshot_cursor(&mut child_feed, child, &pending);
    let sibling_start = snapshot_cursor(&mut sibling_feed, sibling, &sibling_before);

    // Use the enrolled direct member for the durable rejection; the fixture
    // doesn't inject activity or alter relational state behind the server.
    post(
        &format!("{url}/v1/projects/default/issues/{child}/review"),
        member,
        json!({"base_version":pending["version"],"decision":"reject"}),
    )
    .error_for_status()
    .unwrap();
    let rejected = show(child);
    assert_eq!(rejected["status"], "rejected");
    assert_eq!(rejected["proposal"]["reviewer"], member_id);
    let after = show(&parent);
    assert_ne!(after["status"], "blocked");
    assert_eq!(after["version"], blocked["version"].as_i64().unwrap() + 1);
    for unchanged in ["workflow_state", "state_entry_version", "strikes"] {
        assert_eq!(after[unchanged], blocked[unchanged], "{unchanged}");
    }
    assert!(after["claim"].is_null());
    assert_eq!(after["blockers"].as_array().unwrap().len(), 1);
    assert_eq!(after["blockers"][0]["issue_id"], child);
    assert_eq!(after["blockers"][0]["withdrawn"], true);
    assert_eq!(show(sibling), sibling_before);
    assert_eq!(handoff_record(), saved_handoff);

    // Discover the rejection sequence from the filtered child stream, then
    // compare it with the durable rows after releasing the server's DB lock.
    let child_event = loop {
        let packet = frame(&mut child_feed);
        if packet["type"] == "checkpoint" {
            assert_eq!(packet["phase"], "tail");
            continue;
        }
        assert_eq!(packet["type"], "tail");
        assert_eq!(packet["event"]["kind"], "proposal_rejected");
        break packet["event"].clone();
    };
    let sequence = child_event["sequence"].as_i64().unwrap();
    for before in [owner_start, member_start, child_start, sibling_start] {
        assert!(before < sequence);
    }

    let events_through =
        |input: &mut BufReader<reqwest::blocking::Response>, phase: &str, end: i64| {
            let mut events = Vec::new();
            loop {
                let packet = frame(input);
                if packet["type"] == "checkpoint" {
                    assert_eq!(packet["phase"], phase, "{packet}");
                    let through = packet["through"].as_i64().unwrap();
                    if through >= end {
                        return (events, through);
                    }
                } else {
                    assert_eq!(packet["type"], phase, "{packet}");
                    events.push(packet["event"].clone());
                }
            }
        };
    let (owner_events, _) = events_through(&mut owner_feed, "tail", sequence);
    let (member_events, _) = events_through(&mut member_feed, "tail", sequence);
    let (child_duplicates, _) = events_through(&mut child_feed, "tail", sequence);
    let (sibling_events, _) = events_through(&mut sibling_feed, "tail", sequence);
    assert_eq!(owner_events, member_events);
    assert!(sibling_events.is_empty(), "{sibling_events:?}");
    assert_eq!(owner_events.len(), 1, "{owner_events:?}");
    assert!(child_duplicates.is_empty(), "{child_duplicates:?}");
    for (event, issue, kind, version) in [
        (
            &owner_events[0],
            parent.as_str(),
            "blocker_resolution_changed",
            &after["version"],
        ),
        (
            &child_event,
            child,
            "proposal_rejected",
            &rejected["version"],
        ),
    ] {
        assert_eq!(event["issue_id"], issue);
        assert_eq!(event["kind"], kind);
        assert_eq!(event["sequence"], sequence);
        assert_eq!(&event["issue_version"], version);
        assert_eq!(event["actor"], member_id);
    }
    drop((owner_feed, member_feed, child_feed, sibling_feed));

    let mut replay = sse_stream(
        &format!("{parent_route}?after={member_start}&history_through={sequence}&{parent_filter}"),
        member,
        WAIT,
    );
    assert_eq!(frame(&mut replay)["type"], "opened");
    let (replayed, cursor) = events_through(&mut replay, "replay", sequence);
    assert_eq!(replayed, member_events);
    assert_eq!(cursor, sequence);
    drop(replay);

    // Advance the global watermark using a real unrelated write; this forces
    // the checkpoint to advance even when no parent event should be repeated.
    let marker = create_named(&instance, "unrelated checkpoint marker");
    let mut resumed = sse_stream(
        &format!("{parent_route}?after={cursor}&{parent_filter}"),
        member,
        WAIT,
    );
    let opened = frame(&mut resumed);
    assert_eq!(opened["type"], "opened");
    let replay_high_water = opened["high_water"].as_i64().unwrap();
    assert!(replay_high_water > cursor);
    let (duplicates, _) = events_through(&mut resumed, "replay", replay_high_water);
    assert!(duplicates.is_empty(), "{duplicates:?}");
    drop(resumed);
    drop(runner_stream);
    stop_server(server);

    // Cross-check wire sequences against both durable rows, not merely the
    // relative ordering or the server's current read model.
    let db = Connection::open_with_flags(
        instance.database(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let stored_rejection_sequence: i64 = db
        .query_row(
            "SELECT sequence FROM activity WHERE issue_id=? AND kind='proposal_rejected'",
            [child],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored_rejection_sequence, sequence);
    let mut peers = db
        .prepare("SELECT issue_id,kind,issue_version FROM activity_related WHERE sequence=?")
        .unwrap();
    let rows: Vec<(String, String, i64)> = peers
        .query_map([sequence], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        rows,
        [(
            parent.clone(),
            "blocker_resolution_changed".to_owned(),
            after["version"].as_i64().unwrap()
        )]
    );
    let marker_sequence: i64 = db
        .query_row(
            "SELECT sequence FROM activity WHERE issue_id=? AND kind='issue_created'",
            [&marker],
            |row| row.get(0),
        )
        .unwrap();
    assert!(marker_sequence > cursor);
    assert!(replay_high_water >= marker_sequence);
}
