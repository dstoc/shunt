use super::blockers::run_executor;
use super::declarations::{claim_fixture, connect_work};
use super::deployment::NamedInstance;
use super::*;

fn issue_id(instance: &NamedInstance, title: &str) -> String {
    instance.issue(&["create", "--title", title])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn competing_executors_keep_one_owner_through_reconnect_finish_and_stop() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let url = instance.origin.clone();
    let issue = issue_id(&instance, "one execution");
    let (stream, assignment) = instance.launch_default_agent();
    assert_default_assignment(&assignment);
    let run = assignment["run_id"].as_str().unwrap();
    let key = assignment["run_key"].as_str().unwrap();
    let calls = root.path().join("calls");
    let release = root.path().join("release");
    let script = r#"
        cat >/dev/null
        candidate=$("$SHUNT_AGENT_CLI" issue queue | jq -ce '.[0]')
        "$SHUNT_AGENT_CLI" issue claim --candidate "$candidate" >/dev/null
        issue=$(printf '%s' "$candidate" | jq -er .issue)
        version=$(printf '%s' "$candidate" | jq -er .version)
        echo "$3" >> "$1"
        for i in $(seq 1 600); do
            if test -f "$2"; then
                "$SHUNT_AGENT_CLI" issue transition "$issue" complete --base-version "$version" --workflow-revision 2 >/dev/null
                echo owner-result
                exit 0
            fi
            test -f "$1" || exit 98
            sleep 0.05
        done
        exit 99
    "#;
    let spawn = |label: &str| {
        run_executor(
            &url,
            &assignment,
            script,
            &[&calls, &release, Path::new(label)],
        )
    };
    let mut first = spawn("first");
    let mut second = spawn("second");
    let first_id = first.execution_id();
    let second_id = second.execution_id();
    assert_ne!(first_id, second_id);
    wait_until(|| fs::read_to_string(&calls).is_ok_and(|s| !s.is_empty()));
    let marker = fs::read_to_string(&calls).unwrap();
    let (mut owner, owner_id, mut other, other_id) = match marker.as_str() {
        "first\n" => (first, first_id, second, second_id),
        "second\n" => (second, second_id, first, first_id),
        _ => panic!("expected exactly one admitted command"),
    };
    assert!(!other.wait_for_exit().success());
    let running = instance.history(run);
    assert_eq!(running["claims"][0]["issue_id"], issue);
    assert!(running["settlement"].is_null());
    drop(stream);
    drop(server);

    let (_server, instance) = instance.reopen_on_same_origin();
    assert_eq!(url, instance.origin);
    let mut withdrawn = declarations::declaration(1, "local", &[]);
    withdrawn["enabled_agents"] = json!([]);
    let response = connect_work(&url, RUNNER, &withdrawn, WAIT)
        .error_for_status()
        .unwrap();
    let generation = declarations::generation(&response);
    let mut stream = BufReader::new(response);
    let api = http();
    let post = |op: &str, bearer: &str, body: Value| {
        api.post(format!("{url}/v1/runs/{run}/{op}"))
            .bearer_auth(bearer)
            .json(&body)
            .send()
            .unwrap()
    };
    let start = |id: &str| post("start", key, json!({"execution_id":id})).status();
    let observe = |id: &str, observation: &str| {
        post(
            "ownership",
            RUNNER,
            json!({"execution_id":id,"observation":observation}),
        )
        .error_for_status()
        .unwrap()
        .json::<String>()
        .unwrap()
    };

    assert_eq!(start(&owner_id), 204);
    assert_eq!(start(&other_id), 403);
    let chunk = json!({"sequence":1,"stream":"stdout","text":"competing report","truncated":false});
    assert_eq!(
        post("logs", key, json!({"execution_id":other_id,"report":chunk})).status(),
        403
    );
    assert_eq!(observe(&other_id, "stopped"), "stop");
    assert_eq!(observe(&owner_id, "live"), "continue");
    assert_eq!(instance.history(run), running);
    let mut restored = declarations::declaration(2, "local", &[("local-command", "fixed")]);
    restored["enabled_agents"] = json!([instance.default_scope()]);
    assert_eq!(
        declarations::replace(&url, RUNNER, generation, &restored),
        204
    );

    fs::write(&release, "").unwrap();
    assert!(owner.wait_for_exit().success());
    let settled = instance.history(run);
    assert_eq!(settled["run_id"], run);
    assert_eq!(settled["logs"][0]["text"], "owner-result\n");
    assert_eq!(settled["settlement"]["process"]["code"], 0);
    assert_eq!(settled["stop_pending"], true);
    let report =
        json!({"process":settled["settlement"]["process"], "usage":null, "log_status":"complete"});
    let finish = |id: &str| post("finish", key, json!({"execution_id":id, "report":report}));
    let receipt = finish(&owner_id)
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .unwrap();
    assert_eq!(receipt, settled["settlement"]);
    assert_eq!(finish(&other_id).status(), 403);
    let mut altered = report.clone();
    altered["log_status"] = json!("truncated");
    assert_eq!(
        post(
            "finish",
            key,
            json!({"execution_id":owner_id, "report":altered})
        )
        .status(),
        403
    );
    assert_eq!(observe(&other_id, "stopped"), "stop");
    assert_eq!(instance.history(run), settled);
    let next = issue_id(&instance, "next slot");
    assert!(instance.issue(&["show", &next])["claim"].is_null());

    // We waited for the actual child and its foreground command to exit.
    assert_eq!(observe(&owner_id, "stopped"), "stop");
    let next_frame = frame(&mut stream);
    let next_run: Value = declarations::register(&url, Uuid::new_v4(), &next_frame)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_ne!(next_run["run_id"], run);
    assert_eq!(
        instance.history(next_run["run_id"].as_str().unwrap())["claims"],
        json!([])
    );
    let stopped = instance.history(run);
    assert_eq!(stopped["stop_pending"], false);
    assert_eq!(observe(&owner_id, "live"), "stop");
    assert_eq!(start(&owner_id), 403);
    assert_eq!(
        finish(&owner_id)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        receipt
    );
    assert_eq!(instance.history(run), stopped);
    assert_eq!(fs::read_to_string(calls).unwrap(), marker);
}

#[test]
fn restart_after_discarded_completion_and_finish_replies() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let url = &instance.origin;
    let issue = issue_id(&instance, "discard replies");
    let (stream, a) = instance.launch_default_agent();
    let run = a["run_id"].as_str().unwrap();
    let key = a["run_key"].as_str().unwrap();
    let owner = Uuid::new_v4();
    let other = Uuid::new_v4();
    let api = http();
    let post = |url: &str, path: &str, body: Value| {
        api.post(format!("{url}/v1/runs/{run}/{path}"))
            .bearer_auth(key)
            .timeout(WAIT)
            .json(&body)
            .send()
            .unwrap()
    };
    assert_eq!(
        post(url, "start", json!({"execution_id":owner})).status(),
        204
    );
    let claim = claim_fixture(url, run, key, owner);
    let version = instance.issue(&["show", &issue])["version"]
        .as_i64()
        .unwrap();
    let complete = |url: &str, id, v| {
        api.post(format!("{url}/v1/agents/{run}/claims/{claim}/action"))
            .bearer_auth(key)
            .json(&json!({"execution_id":id,"action":"complete","body":{"base_version":v,"workflow_revision":shunt::workflow::WORKFLOW_REVISION}}))
            .send()
            .unwrap()
    };
    let finish = |id, code| {
        json!({"execution_id":id,"report":{"process":{
        "status":"exited","code":code,"checkouts":[]},"usage":{"reporter_data":{"marker":"private-receipt-marker"}}}})
    };
    let log = |url: &str, execution_id, text| {
        post(
            url,
            "logs",
            json!({"execution_id":execution_id,"report":{
                "sequence":1,"stream":"stdout","text":text,"truncated":false
            }}),
        )
    };
    drop(
        log(url, owner, "once after replay\n")
            .error_for_status()
            .unwrap(),
    );
    // Drop the committed response before consuming its body.
    drop(complete(url, owner, version).error_for_status().unwrap());
    drop(stream);
    drop(server);
    let (server, instance) = instance.reopen();
    let url = &instance.origin;
    let after = instance.issue(&["show", &issue]);
    assert_eq!(after["workflow_state"], WorkflowStateId::DONE.as_str());
    assert_eq!(log(url, other, "once after replay\n").status(), 403);
    assert_eq!(log(url, owner, "once after replay\n").status(), 204);
    assert_eq!(log(url, owner, "different payload\n").status(), 409);
    let history = instance.history(run);
    assert_eq!(history["logs"].as_array().unwrap().len(), 1);
    assert_eq!(history["logs"][0]["text"], "once after replay\n");
    // Exact accepted completion remains replayable after a lost response and restart.
    let replay: Value = complete(url, owner, version)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(replay["state"], WorkflowStateId::DONE.as_str());
    assert_eq!(complete(url, owner, version + 1).status(), 409);
    let denied = complete(url, other, version);
    assert_eq!(denied.status(), 403);
    assert!(!denied.text().unwrap().contains(&issue));
    assert_eq!(instance.issue(&["show", &issue]), after);
    drop(
        post(url, "finish", finish(owner, 0))
            .error_for_status()
            .unwrap(),
    );
    drop(server);
    let (_server, instance) = instance.reopen();
    let url = &instance.origin;
    let settled = instance.history(run);
    let receipt = post(url, "finish", finish(owner, 0))
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .unwrap();
    assert_eq!(receipt, settled["settlement"]);
    assert_eq!(receipt["outcome"], "progress");
    assert_eq!(
        receipt["usage"]["raw"]["reporter_data"]["marker"],
        "private-receipt-marker"
    );
    for body in [finish(other, 0), finish(owner, 1)] {
        let denied = post(url, "finish", body);
        assert_eq!(denied.status(), 403);
        let body = denied.text().unwrap();
        assert!(!body.contains("private-receipt-marker") && !body.contains(run));
    }
    assert_eq!(settled["stop_pending"], true);
    assert_eq!(instance.history(run), settled);
}

#[test]
fn interrupted_run_cannot_replay_a_finish_it_never_recorded() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let url = &instance.origin;
    let issue = issue_id(&instance, "interrupted");
    let (stream, a) = instance.launch_default_agent();
    let run = a["run_id"].as_str().unwrap();
    let key = a["run_key"].as_str().unwrap();
    let owner = Uuid::new_v4();
    let api = http();
    let post = |url: &str, path: &str, bearer: &str, body: Value| {
        api.post(format!("{url}/v1/runs/{run}/{path}"))
            .bearer_auth(bearer)
            .timeout(WAIT)
            .json(&body)
            .send()
            .unwrap()
    };
    assert_eq!(
        post(url, "start", key, json!({"execution_id":owner})).status(),
        204
    );
    claim_fixture(url, run, key, owner);
    let observe = |url: &str, id, observation: &str| {
        post(
            url,
            "ownership",
            RUNNER,
            json!({"execution_id":id,"observation":observation}),
        )
        .error_for_status()
        .unwrap()
        .json::<String>()
        .unwrap()
    };
    assert_eq!(observe(url, owner, "exited"), "stop");
    drop(stream);
    drop(server);
    let (_server, instance) = instance.reopen();
    let url = &instance.origin;
    let before = instance.history(run);
    let strikes = instance.issue(&["show", &issue])["strikes"].clone();
    assert_eq!(before["recovery"], "interrupted");
    assert!(before["settlement"].is_null());
    assert_eq!(before["logs"], json!([]));
    assert_eq!(before["stop_pending"], true);
    for id in [owner, Uuid::new_v4()] {
        let body = json!({"execution_id":id,"report":{"process":{"status":"exited","code":0,"checkouts":[]},"usage":null}});
        assert_eq!(post(url, "finish", key, body).status(), 403);
    }
    assert_eq!(observe(url, Uuid::new_v4(), "stopped"), "stop");
    assert_eq!(instance.history(run), before);
    assert_eq!(observe(url, owner, "stopped"), "stop");
    let after = instance.history(run);
    assert_eq!(after["stop_pending"], false);
    assert!(after["settlement"].is_null());
    assert_eq!(instance.issue(&["show", &issue])["strikes"], strikes);
}
