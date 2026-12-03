use super::blockers::{complete, issue_activity, new_issue};
use super::quarantine::{post, stop};
use super::*;

pub(super) fn change(
    url: &str,
    issue: &str,
    run: &str,
    action: &str,
    key: &str,
    base: i64,
) -> reqwest::blocking::Response {
    post(
        &format!("{url}/v1/issues/{issue}/runs/{run}/{action}"),
        key,
        json!({"base_version": base}),
    )
}

pub(super) fn owner_cli(url: &str, issue: &str, run: &str, action: &str, base: i64) {
    let output = command()
        .env("SHUNT_USER_KEY", USER)
        .args([
            "--server",
            url,
            "issue",
            action,
            issue,
            "--run",
            run,
            "--base-version",
        ])
        .arg(base.to_string())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty());
}

fn start(url: &str, offer: &Value, execution: &str) -> reqwest::blocking::Response {
    let id = offer["run_id"].as_str().unwrap();
    post(
        &format!("{url}/v1/runs/{id}/start"),
        offer["run_key"].as_str().unwrap(),
        json!({"execution_id": execution}),
    )
}

pub(super) fn quiet(url: &str) {
    let declaration = declarations::declaration(1, "local", &[("local-command", "fixed")]);
    let response =
        declarations::connect_with_deadline(url, RUNNER, &declaration, Duration::from_millis(450))
            .error_for_status()
            .unwrap();
    let failure = BufReader::new(response)
        .lines()
        .find_map(|line| match line {
            Ok(line) => {
                assert!(!line.starts_with("data:"), "unexpected assignment");
                None
            }
            Err(error) => Some(error),
        })
        .expect("assignment stream closed before deadline");
    assert!(
        failure
            .get_ref()
            .and_then(|error| error.downcast_ref::<reqwest::Error>())
            .is_some_and(reqwest::Error::is_timeout)
    );
}

#[test]
fn park_replay_restart_and_blocked_resume_preserve_exact_settlement() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    let issue = new_issue(&url, "park this assignment");
    let other = new_issue(&url, "closed different issue");
    complete(&url, &other);
    let (_stream, offer) = assignment(&url);
    let run = offer["run_id"].as_str().unwrap();
    let before = cli(&url, &["show", &issue]);
    let base = before["version"].as_i64().unwrap();
    for key in [EXTERNAL, RUNNER, offer["run_key"].as_str().unwrap()] {
        assert_eq!(change(&url, &issue, run, "cancel", key, base).status(), 403);
    }
    assert_eq!(
        change(&url, &other, run, "cancel", USER, base).status(),
        404
    );
    assert_eq!(
        change(&url, &issue, run, "cancel", USER, base - 1).status(),
        409
    );
    assert_eq!(cli(&url, &["show", &issue]), before);
    owner_cli(&url, &issue, run, "cancel", base);
    let parked = cli(&url, &["show", &issue]);
    assert_eq!(parked["status"], "parked");
    assert_eq!(parked["workflow_state"], before["workflow_state"]);
    assert_eq!(parked["state_entry_version"], before["state_entry_version"]);
    assert_eq!(parked["strikes"], before["strikes"]);
    assert_eq!(parked["version"], base + 1);
    assert_eq!(parked["run"]["id"], run);
    assert_eq!(parked["run"]["phase"], "settled");
    assert_eq!(parked["run"]["recovery"], "cancelled_before_start");
    assert_eq!(parked["run"]["launch"], before["run"]["launch"]);
    assert_eq!(parked["run"]["stop_pending"], false);
    assert!(parked["run"]["result"].is_null());
    let settled = cli(&url, &["show", &issue, "--run", run]);
    let anchor = issue_activity(&url, &issue, 0).pop().unwrap();
    assert_eq!(anchor["kind"], "run_cancelled_before_start");
    assert_eq!(anchor["actor"], "user");
    assert_eq!(anchor["issue_id"], issue);
    assert_eq!(anchor["run_id"], run);
    assert_eq!(anchor["issue_version"], base + 1);
    let exported = json!({
        "issue_id":issue, "run_id":run, "settled_at":anchor["timestamp"],
        "outcome":null, "recovery":"cancelled_before_start", "usage":null
    });
    assert_eq!(
        super::usage_export::export(&url, "0", "9999999999", None)["items"],
        json!([exported])
    );

    assert_eq!(
        start(&url, &offer, &Uuid::new_v4().to_string()).status(),
        403
    );
    quiet(&url);
    drop(server);

    let (_server, url) = f.server("");
    assert_eq!(cli(&url, &["show", &issue]), parked);
    assert_eq!(
        change(&url, &issue, run, "cancel", USER, base).status(),
        204
    );
    assert_eq!(
        change(&url, &issue, run, "cancel", RUNNER, base).status(),
        403
    );
    assert_eq!(
        change(&url, &issue, run, "cancel", USER, base + 1).status(),
        409
    );
    quiet(&url);
    let prerequisite = cli(
        &url,
        &["create", "--task", "dependency", "--blocks", &issue],
    )["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let resume_base = cli(&url, &["show", &issue])["version"].as_i64().unwrap();
    assert_eq!(
        change(&url, &other, run, "resume", USER, resume_base).status(),
        404
    );
    assert_eq!(
        change(&url, &issue, run, "resume", USER, resume_base - 1).status(),
        409
    );
    for key in [EXTERNAL, RUNNER, offer["run_key"].as_str().unwrap()] {
        assert_eq!(
            change(&url, &issue, run, "resume", key, resume_base).status(),
            403
        );
    }
    owner_cli(&url, &issue, run, "resume", resume_base);
    assert_eq!(
        change(&url, &issue, run, "resume", USER, resume_base).status(),
        204
    );
    let waiting = cli(&url, &["show", &issue]);
    assert_eq!(waiting["status"], "blocked");
    assert_eq!(waiting["version"], resume_base + 1);
    assert_eq!(
        waiting["state_entry_version"],
        parked["state_entry_version"]
    );
    assert_eq!(waiting["run"]["id"], run);
    let (mut stream, prereq) = assignment(&url);
    let prereq_run = prereq["run_id"].as_str().unwrap();
    assert_eq!(cli(&url, &["show", &prerequisite])["run"]["id"], prereq_run);

    let owner = Uuid::new_v4().to_string();
    assert_eq!(start(&url, &prereq, &owner).status(), 204);
    complete(&url, &prerequisite);
    let route = format!("{url}/v1/runs/{prereq_run}/finish");
    post(
        &route,
        prereq["run_key"].as_str().unwrap(),
        json!({"execution_id": owner, "report": {"process":
            {"status":"exited", "code":0, "revision":f.revision}}}),
    )
    .error_for_status()
    .unwrap();
    stop(&url, prereq_run, &Uuid::new_v4().to_string());
    assert_eq!(
        cli(&url, &["show", &prerequisite])["run"]["stop_pending"],
        true
    );
    assert_eq!(cli(&url, &["show", &issue])["run"]["id"], run);
    stop(&url, prereq_run, &owner);
    let successor = frame(&mut stream);
    assert_ne!(successor["run_id"], run);
    assert_eq!(
        cli(&url, &["show", &issue])["run"]["id"],
        successor["run_id"]
    );
    assert_eq!(cli(&url, &["show", &issue, "--run", run]), settled);
    assert_eq!(
        change(&url, &issue, run, "resume", USER, resume_base).status(),
        204
    );
    assert_eq!(
        change(&url, &issue, run, "resume", USER, resume_base + 1).status(),
        409
    );
    assert_eq!(
        change(&url, &issue, run, "cancel", USER, base).status(),
        204
    );
    assert_eq!(
        cli(&url, &["show", &issue])["run"]["id"],
        successor["run_id"]
    );
    let export = super::usage_export::export(&url, "0", "9999999999", None);
    let attempts = export["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|attempt| attempt["run_id"] == run)
        .collect::<Vec<_>>();
    assert_eq!(attempts, vec![&exported]);
    let events = issue_activity(&url, &issue, 0);
    for kind in ["run_cancelled_before_start", "issue_resumed"] {
        assert_eq!(
            events.iter().filter(|event| event["kind"] == kind).count(),
            1
        );
    }
}

#[test]
fn admission_and_cancellation_have_one_winner() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let issue = new_issue(&url, "race the same assignment");
    let (_stream, offer) = assignment(&url);
    let run = offer["run_id"].as_str().unwrap();
    let current = cli(&url, &["show", &issue]);
    let base = current["version"].as_i64().unwrap();
    let owner = Uuid::new_v4().to_string();
    let barrier = std::sync::Barrier::new(2);
    let (started, canceled) = thread::scope(|scope| {
        let start = scope.spawn(|| {
            barrier.wait();
            start(&url, &offer, &owner)
        });
        let cancel = scope.spawn(|| {
            barrier.wait();
            change(&url, &issue, run, "cancel", USER, base)
        });
        (start.join().unwrap(), cancel.join().unwrap())
    });
    let after = cli(&url, &["show", &issue]);
    assert_eq!(after["version"], base + 1);
    assert_eq!(after["run"]["id"], run);
    assert_eq!(after["strikes"], current["strikes"]);
    assert_eq!(after["state_entry_version"], current["state_entry_version"]);
    match (started.status().as_u16(), canceled.status().as_u16()) {
        (204, 409) => {
            assert!(canceled.text().unwrap().contains("already been admitted"));
            assert_eq!(after["run"]["stop_pending"], true);
            assert_eq!(after["run"]["phase"], "running");
        }
        (403, 204) => {
            assert_eq!(after["status"], "parked");
            assert_eq!(after["run"]["stop_pending"], false);
        }
        result => panic!("race produced {result:?}"),
    }
}

#[test]
fn admitted_attempt_keeps_ownership_on_rejected_cancel() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let issue = new_issue(&url, "already running");
    let (_stream, offer) = assignment(&url);
    let run = offer["run_id"].as_str().unwrap();
    let owner = Uuid::new_v4().to_string();
    assert_eq!(start(&url, &offer, &owner).status(), 204);
    let before = cli(&url, &["show", &issue]);
    let version = before["version"].as_i64().unwrap();
    let rejection = change(&url, &issue, run, "cancel", USER, version);
    assert_eq!(rejection.status(), 409);
    assert!(rejection.text().unwrap().contains("already been admitted"));
    assert_eq!(start(&url, &offer, &owner).status(), 204);
    assert_eq!(cli(&url, &["show", &issue]), before);
}

#[test]
fn restored_parked_attempt_requires_activation_before_fresh_resume() {
    let mut f = Fixture::new();
    let (server, url) = f.server("");
    let issue = new_issue(&url, "cancel before backing up");
    let (_stream, offer) = assignment(&url);
    let run = offer["run_id"].as_str().unwrap();
    let base = cli(&url, &["show", &issue])["version"].as_i64().unwrap();
    owner_cli(&url, &issue, run, "cancel", base);
    let settled = cli(&url, &["show", &issue, "--run", run]);
    let restored = super::restore::restore_copy(&f, server);
    f.db = restored.join("shunt.sqlite");
    let (_server, url) = f.server("");
    let held = cli(&url, &["show", &issue]);
    assert_eq!(held["status"], "parked");
    assert_eq!(held["version"], base + 1);
    assert_eq!(
        change(&url, &issue, run, "cancel", USER, base).status(),
        204
    );
    let resume = change(&url, &issue, run, "resume", USER, base + 1);
    assert_eq!(resume.status(), 409);
    assert!(
        resume
            .text()
            .unwrap()
            .contains("dispatch held after restore")
    );
    let restore: Value = http()
        .get(format!("{url}/v1/restore"))
        .bearer_auth(USER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let id = restore["restore_id"].as_str().unwrap();
    post(
        &format!("{url}/v1/restore"),
        USER,
        json!({"restore_id":id,"original_fenced":true}),
    )
    .error_for_status()
    .unwrap();
    assert_eq!(cli(&url, &["show", &issue]), held);
    assert_eq!(cli(&url, &["show", &issue, "--run", run]), settled);
    owner_cli(&url, &issue, run, "resume", base + 1);
    let (_stream, next) = assignment(&url);
    assert_ne!(next["run_id"], run);
    assert_eq!(cli(&url, &["show", &issue])["run"]["id"], next["run_id"]);
}

#[test]
fn failed_cancellation_activity_rolls_back_the_receipt_and_fence() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    let issue = new_issue(&url, "cancel after a failed write");
    let (_stream, offer) = assignment(&url);
    let run = offer["run_id"].as_str().unwrap();
    let before = cli(&url, &["show", &issue]);
    let base = before["version"].as_i64().unwrap();
    drop(server);
    let db = Connection::open(&f.db).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_owner_cancel BEFORE INSERT ON activity
         WHEN NEW.kind='run_cancelled_before_start'
         BEGIN SELECT RAISE(ABORT,'fixture cancellation failure'); END;",
    )
    .unwrap();
    drop(db);
    let (server, url) = f.server("");
    assert_eq!(
        change(&url, &issue, run, "cancel", USER, base).status(),
        500
    );
    assert_eq!(cli(&url, &["show", &issue]), before);
    assert_eq!(
        change(&url, &issue, run, "resume", USER, base).status(),
        409
    );
    drop(server);
    let db = Connection::open(&f.db).unwrap();
    db.execute_batch("DROP TRIGGER fail_owner_cancel").unwrap();
    drop(db);
    let (_server, url) = f.server("");
    owner_cli(&url, &issue, run, "cancel", base);
    assert_eq!(cli(&url, &["show", &issue])["status"], "parked");
}
