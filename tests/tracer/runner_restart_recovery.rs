use std::os::unix::process::ExitStatusExt as _;

use super::declarations::declaration;
use super::deployment::NamedInstance;
use super::proxy::{Proxy, RestartAt};
use super::*;

#[test]
fn restart_after_committed_registration_before_reply() {
    restart_at(RestartAt::Registration);
}

#[test]
fn restart_after_committed_claim_before_reply() {
    restart_at(RestartAt::Claim);
}

fn restart_at(checkpoint: RestartAt) {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();

    // Use a separate per-run supervisor that survives the daemon, but give
    // this model pair only one slot so the old and new runs cannot overlap.
    let mut profile = declaration(1, "fixture", &[("local-command", "fixed")]);
    profile["total_slots"] = json!(2);
    profile["enabled_agents"] = json!([instance.default_scope()]);
    let profile_path = root.path().join("declaration.json");
    fs::write(&profile_path, serde_json::to_vec(&profile).unwrap()).unwrap();
    let invoked = root.path().join("invoked");
    let acknowledged = root.path().join("acknowledged");
    let (proxy, control) = Proxy::pause_for_restart(instance.origin.clone(), checkpoint);
    let runner = |endpoint: &str| {
        Process(
            runner_command(endpoint)
                .arg("--declaration")
                .arg(&profile_path)
                .args([
                    "--", "/bin/sh", "-ec",
                    r#"
                        cat >/dev/null
                        printf '%s\n' "$SHUNT_AGENT_RUN" >> "$1"
                        candidate=$("$SHUNT_AGENT_CLI" issue queue | jq -ce '.[0]')
                        "$SHUNT_AGENT_CLI" issue claim --candidate "$candidate" >/dev/null
                        printf '%s\n' "$SHUNT_AGENT_RUN" >> "$2"
                        issue=$(printf '%s' "$candidate" | jq -er .issue)
                        version=$(printf '%s' "$candidate" | jq -er .version)
                        "$SHUNT_AGENT_CLI" issue transition "$issue" complete --base-version "$version" --workflow-revision 2 >/dev/null
                    "#,
                    "fixture",
                ])
                .args([&invoked, &acknowledged])
                .spawn()
                .unwrap(),
        )
    };
    let active = || -> Vec<Value> {
        http()
            .get(format!("{}/v1/agents", instance.url))
            .bearer_auth(&instance.owner)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };

    let mut daemon = runner(&proxy.url);
    proxy
        .connected
        .recv_timeout(WAIT)
        .expect("initial runner connection");
    let issue = instance.issue(&["create", "--title", "recover this issue"]);
    let issue = issue["issue_id"].as_str().unwrap();
    let committed = control
        .committed
        .recv_timeout(WAIT)
        .expect("committed write before reply");
    let old = committed.run.as_str();
    let recorded = instance.history(old);
    let had_claim = matches!(checkpoint, RestartAt::Claim);
    assert_eq!(
        recorded["claims"].as_array().unwrap().len(),
        usize::from(had_claim)
    );
    assert_eq!(recorded["admitted_at"].is_number(), had_claim);
    if had_claim {
        assert_eq!(recorded["claims"][0]["issue_id"], issue);
        assert_eq!(instance.issue(&["show", issue])["claim"]["run_id"], old);
        assert_eq!(fs::read_to_string(&invoked).unwrap().trim(), old);
    } else {
        assert!(!invoked.exists());
    }
    assert!(!acknowledged.exists());

    // Kill and reap the runner while the committed response is still held.
    daemon.0.kill().expect("kill runner while response is held");
    let exit = daemon.wait_for_exit();
    assert_eq!(exit.signal(), Some(rustix::process::Signal::KILL.as_raw()));
    let pending_stop = had_claim.then(|| {
        control
            .stop
            .recv_timeout(WAIT)
            .expect("surviving supervisor's stop report")
    });
    // In the claim case the supervisor has now reaped the original client.
    committed.release();
    // Observe a connection made by the replacement, not a reconnect notice
    // from the original daemon buffered before SIGKILL.
    let replacement_proxy = Proxy::passthrough(instance.origin.clone());
    let replacement = runner(&replacement_proxy.url);
    replacement_proxy
        .connected
        .recv_timeout(WAIT)
        .expect("replacement runner connection");
    let charged = active();
    assert_eq!(charged.len(), 1);
    assert_eq!(charged[0]["run_id"], old);
    assert!(!acknowledged.exists());
    let reconcile_event = if let Some(stop) = pending_stop {
        assert_eq!(stop.run, old);
        assert_eq!(charged[0]["status"], "stop_pending");
        assert_eq!(instance.history(old)["stop_pending"], true);

        let wrong = Uuid::nil();
        // The server may tell an unknown owner to stop, but must not
        // interpret that observation as proof for the original execution.
        http()
            .post(format!("{}/v1/runs/{old}/ownership", instance.origin))
            .bearer_auth(RUNNER)
            .json(&json!({"execution_id":wrong,"observation":"stopped"}))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
        assert_eq!(active(), charged);
        assert_eq!(instance.history(old)["stop_pending"], true);
        stop.release();
        "local_stop_verified"
    } else {
        assert_eq!(charged[0]["status"], "assigned");
        assert!(instance.issue(&["show", issue])["claim"].is_null());
        // No executor ever received this reservation. The owner can cancel
        // it immediately instead of waiting for the five-minute expiry.
        http()
            .post(format!("{}/v1/agents/{old}/cancel", instance.url))
            .bearer_auth(&instance.owner)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
        "agent_cancelled"
    };

    wait_until_named("replacement claim acknowledged", || {
        fs::read_to_string(&acknowledged).is_ok_and(|s| s.ends_with('\n'))
    });
    let new = fs::read_to_string(&acknowledged).unwrap();
    let new = new.trim();
    assert_ne!(new, old);
    wait_until_named("replacement settled and stopped", || {
        let run = instance.history(new);
        run["settlement"].is_object() && run["stop_pending"] == false
    });
    let old_history = instance.history(old);
    assert_eq!(old_history["stop_pending"], false);
    assert_eq!(
        old_history["recovery"],
        if had_claim {
            "interrupted"
        } else {
            "cancelled"
        }
    );
    assert_eq!(
        old_history["claims"].as_array().unwrap().len(),
        usize::from(had_claim)
    );
    if had_claim {
        assert_eq!(old_history["claims"][0]["outcome"], "stalled");
    }
    let new_history = instance.history(new);
    assert_eq!(new_history["claims"].as_array().unwrap().len(), 1);
    assert_eq!(new_history["claims"][0]["issue_id"], issue);
    assert_eq!(new_history["claims"][0]["outcome"], "transitioned");
    let finished = instance.issue(&["show", issue]);
    assert!(finished["claim"].is_null());
    assert_eq!(finished["workflow_state"], WorkflowStateId::DONE.as_str());
    assert!(active().is_empty());

    drop(replacement);
    drop(server);
    let db = Connection::open(instance.database()).unwrap();
    let events = |run: &str, event: &str| {
        db.prepare("SELECT sequence FROM activity WHERE run_id=? AND kind=? ORDER BY sequence")
            .unwrap()
            .query_map([run, event], |row| row.get::<_, i64>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    assert_eq!(events(old, "agent_registered").len(), 1);
    assert_eq!(events(old, "agent_started").len(), usize::from(had_claim));
    assert_eq!(events(old, "issue_claimed").len(), usize::from(had_claim));
    assert_eq!(events(new, "agent_started").len(), 1);
    assert_eq!(events(new, "issue_claimed").len(), 1);
    let [released] = events(old, reconcile_event)[..] else {
        panic!("expected exactly one original reconciliation");
    };
    let [assigned] = events(new, "agent_registered")[..] else {
        panic!("expected exactly one replacement registration");
    };
    assert!(
        released < assigned,
        "replacement used the slot before reconciliation"
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM runs", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        2
    );
    let invocations = fs::read_to_string(&invoked).unwrap();
    assert_eq!(
        invocations.lines().collect::<Vec<_>>(),
        if had_claim { vec![old, new] } else { vec![new] }
    );
}
