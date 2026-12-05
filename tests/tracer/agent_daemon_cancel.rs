use super::declarations::{agent_history, install_agent_policy};
use super::quarantine::post;
use super::*;
use rustix::process::{Pid, Signal, kill_process_group};
use std::os::unix::process::CommandExt;

// The child stays unreaped and pins the private group until Drop. On a
// failed assertion, stop the entire fixture before reaping its leader.
struct Daemon(Process);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = kill_process_group(Pid::from_child(&self.0.0), Signal::KILL);
    }
}

#[test]
fn canceled_live_agent_is_reaped_by_the_daemon_before_capacity_returns() {
    let fixture = Fixture::new();
    let (_server, url) = fixture.server("");
    install_agent_policy(&url);
    let marker = fixture.root.path().join("claimed");
    let script = r#"
        cat >/dev/null
        candidate=$("$SHUNT_AGENT_CLI" issue queue | jq -ce '.[0]')
        "$SHUNT_AGENT_CLI" issue claim --candidate "$candidate" >/dev/null
        sleep 60 &
        printf '%s %s %s
' "$SHUNT_AGENT_RUN" "$$" "$!" > "$1.tmp"
        mv "$1.tmp" "$1"
        wait
    "#;
    let _runner = Daemon(Process(
        runner_command(&url)
            .process_group(0)
            .args(["--", "/bin/sh", "-ec", script, "fixture"])
            .arg(&marker)
            .spawn()
            .unwrap(),
    ));

    let issue = blockers::new_issue(&url, "cancel a running agent");
    wait_until(|| marker.exists());
    let observed = fs::read_to_string(&marker).unwrap();
    let mut fields = observed.split_whitespace();
    let run = fields.next().unwrap();
    let pids: Vec<_> = fields.map(|pid| PathBuf::from("/proc").join(pid)).collect();
    assert_eq!(pids.len(), 2);
    assert!(pids.iter().all(|pid| pid.exists()));
    let before = agent_history(&url, run);
    assert_eq!(before["stop_pending"], true);
    assert_eq!(before["claims"][0]["issue_id"], issue);

    // Prevent another eligible attempt from interfering with the stop probe.
    let response = http()
        .put(format!("{url}/v1/policy"))
        .bearer_auth(USER)
        .json(&json!({"base_revision":2,"source":""}))
        .send()
        .unwrap();
    response.error_for_status().unwrap();
    let output = command()
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", &url)
        .args(["agent", "cancel", run])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // The daemon's next ordinary heartbeat can take up to 20 seconds.
    let deadline = Instant::now() + Duration::from_secs(30);
    let finished = loop {
        let history = agent_history(&url, run);
        assert_eq!(history["recovery"], "cancelled");
        if history["stop_pending"] == false {
            break history;
        }
        assert!(
            Instant::now() < deadline,
            "daemon did not verify local stop"
        );
        thread::sleep(Duration::from_millis(50));
    };
    assert!(pids.iter().all(|pid| !pid.exists()));
    assert_eq!(finished["claims"][0]["outcome"], "revoked");
    assert_eq!(cli(&url, &["show", &issue])["strikes"], 0);
    assert_eq!(
        post(&format!("{url}/v1/agents/{run}/cancel"), USER, Value::Null).status(),
        204
    );
    assert_eq!(agent_history(&url, run), finished);
}
