use super::*;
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
    let f = Fixture::new();
    fs::rename(&f.repo, f.root.path().join("offline-source")).unwrap();
    let (mut server, url) = f.server("private-fixture-guidance");
    check(&url, "healthz", 200);
    wait_until(|| status(&url, "readyz") == (200, "no-store".into(), String::new()));
    let issue = cli(&url, &["create", "--task", "disposable private task"]);
    let id = issue["issue_id"].as_str().unwrap();
    let held = cli(&url, &["show", id]);
    assert_eq!(held["status"], "ready");
    assert!(held["hold_reason"].as_str().unwrap().contains("repository"));
    assert!(held["claim"].is_null());
    kill_process(Pid::from_child(&server.0), Signal::TERM).unwrap();
    assert!(server.wait_for_exit().success());
    assert!(http().get(format!("{url}/readyz")).send().is_err());
}

#[test]
fn liveness_survives_an_unreadable_required_policy_row() {
    let f = Fixture::new();
    let (mut server, _) = f.server("");
    kill_process(Pid::from_child(&server.0), Signal::TERM).unwrap();
    assert!(server.wait_for_exit().success());
    let db = Connection::open(&f.db).unwrap();
    assert_eq!(
        db.execute("DELETE FROM routing_policy WHERE singleton=1", [])
            .unwrap(),
        1
    );
    drop(db);
    let (_server, url) = f.server("");
    check(&url, "healthz", 200);
    check(&url, "readyz", 503);
}

#[test]
fn unusable_database_fails_before_publishing_the_listener() {
    use std::io::Read;

    let f = Fixture::new();
    let mut server = Process(
        command()
            .env("SHUNT_USER_KEY", USER)
            .env("SHUNT_RUNNER_KEY", RUNNER)
            .env("SHUNT_SERVER_SEED", SEED)
            .args(["serve", "--listen", "127.0.0.1:0", "--database"])
            .arg(f.root.path()) // Directory in place of a database file.
            .arg("--repository")
            .arg(&f.repo)
            .args(["--revision", "main"])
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
