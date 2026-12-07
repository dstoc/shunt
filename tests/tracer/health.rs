use super::{
    deployment::{initialize_one, serve},
    *,
};
use rustix::process::{Pid, Signal, kill_process};

fn status(url: &str, path: &str) -> (u16, String, String) {
    let response = http().get(format!("{url}/{path}")).send().unwrap();
    let code = response.status().as_u16();
    let cache = response
        .headers()
        .get("cache-control")
        .map(|v| v.to_str().unwrap().to_owned())
        .unwrap_or_default();
    (code, cache, response.text().unwrap())
}

fn check(url: &str, path: &str, expected: u16) {
    assert_eq!(
        status(url, path),
        (expected, "no-store".into(), String::new()),
        "GET /{path}"
    );
}

#[test]
fn probes_report_api_availability_with_no_runner_or_resolvable_source() {
    let root = tempfile::tempdir().unwrap();
    let deployment = root.path().join("deployment");
    let owner = initialize_one(&deployment, "work");
    let (mut server, url) = serve(&deployment);
    check(&url, "healthz", 200);
    wait_until(|| status(&url, "readyz") == (200, "no-store".into(), String::new()));
    let issue = |args: &[&str]| -> Value {
        let output = command()
            .env("SHUNT_SERVER", &url)
            .env("SHUNT_API_KEY", owner.trim())
            .env("SHUNT_PROJECT", "work/default")
            .arg("issue")
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let created = issue(&["create", "--title", "disposable private task"]);
    let id = created["issue_id"].as_str().unwrap();
    let held = issue(&["show", id]);
    assert_eq!(held["status"], "ready");
    assert_eq!(held["hold_reason"], "missing_policy");
    assert!(held["claim"].is_null());
    kill_process(Pid::from_child(&server.0), Signal::TERM).unwrap();
    assert!(server.wait_for_exit().success());
    assert!(http().get(format!("{url}/readyz")).send().is_err());
}

#[test]
fn liveness_survives_an_unreadable_required_policy_row() {
    let root = tempfile::tempdir().unwrap();
    let deployment = root.path().join("deployment");
    initialize_one(&deployment, "work");
    let (mut server, _) = serve(&deployment);
    kill_process(Pid::from_child(&server.0), Signal::TERM).unwrap();
    assert!(server.wait_for_exit().success());
    let db_path = fs::read_dir(deployment.join("instances"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let db = Connection::open(db_path).unwrap();
    assert_eq!(
        db.execute("DELETE FROM routing_policy WHERE singleton=1", [])
            .unwrap(),
        1
    );
    drop(db);
    let (_server, url) = serve(&deployment);
    check(&url, "healthz", 200);
    check(&url, "readyz", 503);
}

#[test]
fn unusable_deployment_fails_before_publishing_the_listener() {
    use std::io::Read;

    let root = tempfile::tempdir().unwrap();
    let mut server = Process(
        command()
            .env("SHUNT_SERVER_SEED", SEED)
            .args(["serve", "--listen", "127.0.0.1:0", "--deployment"])
            .arg(root.path()) // No initialized deployment registry.
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    assert!(!server.wait_for_exit().success());
    let mut stdout = String::new();
    server
        .0
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    assert!(stdout.is_empty());
}
