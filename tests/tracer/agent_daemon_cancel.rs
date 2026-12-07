use super::deployment::NamedInstance;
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
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let marker = root.path().join("claimed");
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
        instance
            .runner(&instance.origin)
            .process_group(0)
            .args(["--", "/bin/sh", "-ec", script, "fixture"])
            .arg(&marker)
            .spawn()
            .unwrap(),
    ));

    let issue = instance.issue(&["create", "--title", "cancel a running agent"]);
    let issue = issue["issue_id"].as_str().unwrap();
    wait_until(|| marker.exists());
    let observed = fs::read_to_string(&marker).unwrap();
    let mut fields = observed.split_whitespace();
    let run = fields.next().unwrap();
    let pids: Vec<_> = fields.map(|pid| PathBuf::from("/proc").join(pid)).collect();
    assert_eq!(pids.len(), 2);
    assert!(pids.iter().all(|pid| pid.exists()));
    let before = instance.history(run);
    assert_eq!(before["stop_pending"], true);
    assert_eq!(before["claims"][0]["issue_id"], issue);

    // Prevent another eligible attempt from interfering with the stop probe.
    instance.set_policy(2, "");
    let output = instance
        .instance_cli()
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
        let history = instance.history(run);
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
    assert_eq!(instance.issue(&["show", issue])["strikes"], 0);
    assert_eq!(
        post(
            &format!("{}/v1/agents/{run}/cancel", instance.url),
            &instance.owner,
            Value::Null
        )
        .status(),
        204
    );
    assert_eq!(instance.history(run), finished);
}
