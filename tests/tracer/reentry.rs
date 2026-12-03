use super::blockers::issue_activity;
use super::pending_cancel::{change, owner_cli, quiet};
use super::usage_export::export;
use super::*;
use reqwest::blocking::Response;

const DEFINITION: &str = r#"{
    "revision":13,"initial":"build",
    "states":{"build":"work","check":"external_wait","done":"terminal"},
    "actions":[
        {"id":"submit","from":"build","to":"check","actors":["run"]},
        {"id":"send","from":"build","to":"check","actors":["external:tracer"]},
        {"id":"accept","from":"check","to":"done","actors":["external:tracer"]},
        {"id":"rework","from":"check","to":"build","actors":["external:tracer"],
         "evidence":{"kind":"file","name":"proof"}},
        {"id":"reopen","from":"done","to":"build","actors":["external:tracer"],
         "evidence":{"kind":"file","name":"proof"}}
    ]
}"#;

fn server(f: &Fixture) -> (Process, String) {
    let definition = f.root.path().join("reentry.json");
    fs::write(&definition, DEFINITION).unwrap();
    f.server_with_workflow("", "127.0.0.1:0", Some(&definition))
}

fn create(url: &str, args: &[&str]) -> String {
    cli(
        url,
        &[&["create", "--task", "re-entry fixture"], args].concat(),
    )["issue_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn show(url: &str, id: &str) -> Value {
    cli(url, &["show", id])
}

fn version(url: &str, id: &str) -> i64 {
    show(url, id)["version"].as_i64().unwrap()
}

fn post(url: &str, key: &str, body: Value) -> Response {
    http()
        .post(url)
        .bearer_auth(key)
        .json(&body)
        .send()
        .unwrap()
}

fn issue_action(url: &str, issue: &str, action: &str, body: Value) -> Response {
    post(
        &format!("{url}/v1/issues/{issue}/workflow/{action}"),
        EXTERNAL,
        body,
    )
}

fn take(url: &str, issue: &str, action: &str, base: i64, proof: &str) -> Value {
    let output = command()
        .env("SHUNT_EXTERNAL_KEY", EXTERNAL)
        .args([
            "--server",
            url,
            "workflow",
            "take",
            issue,
            action,
            "--base-version",
            &base.to_string(),
            "--workflow-revision",
            "13",
            "--evidence-version",
            proof,
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn publish(url: &str, issue: &str) -> String {
    let sha = hex::encode(ring::digest::digest(&ring::digest::SHA256, b"evidence"));
    let response: Value = http()
        .post(format!("{url}/v1/issues/{issue}/artifacts"))
        .bearer_auth(USER)
        .query(&[
            ("name", "proof".to_owned()),
            ("base_version", version(url, issue).to_string()),
            ("request_id", Uuid::new_v4().to_string()),
            ("sha256", sha),
        ])
        .body("evidence")
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    response["version_id"].as_str().unwrap().to_owned()
}

struct Attempt {
    id: String,
    key: String,
    execution: Uuid,
}
impl Attempt {
    fn new(assignment: &Value) -> Self {
        Self {
            id: assignment["run_id"].as_str().unwrap().to_owned(),
            key: assignment["run_key"].as_str().unwrap().to_owned(),
            execution: Uuid::new_v4(),
        }
    }
    fn path(&self, url: &str, endpoint: &str) -> String {
        format!("{url}/v1/runs/{}/{endpoint}", self.id)
    }
    fn start(&self, url: &str) -> Response {
        post(
            &self.path(url, "start"),
            &self.key,
            json!({"execution_id":self.execution}),
        )
    }
    fn submit(&self, url: &str, base: i64) -> Response {
        post(
            &self.path(url, "workflow/submit"),
            &self.key,
            json!({"execution_id":self.execution,"report":{"workflow_revision":13,"base_version":base}}),
        )
    }
    fn finish(&self, url: &str) -> Value {
        post(&self.path(url,"finish"),&self.key,
            json!({"execution_id":self.execution,"report":{"process":{"status":"exited","code":0,"revision":"fixture"}}}))
            .error_for_status().unwrap().json().unwrap()
    }
    fn stop(&self, url: &str, execution: Uuid) {
        post(
            &self.path(url, "ownership"),
            RUNNER,
            json!({"execution_id":execution,"observation":"stopped"}),
        )
        .error_for_status()
        .unwrap();
    }
}

fn shutdown(mut process: Process) {
    rustix::process::kill_process(
        rustix::process::Pid::from_child(&process.0),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(process.wait_for_exit().success());
}

#[test]
fn old_resume_replay_keeps_new_entry_parked() {
    let f = Fixture::new();
    let (process, url) = server(&f);
    let issue = create(&url, &["--workflow-revision", "13"]);
    let proof = publish(&url, &issue);
    let (stream, offer) = assignment(&url);
    let old_run = offer["run_id"].as_str().unwrap();
    let old_entry = show(&url, &issue)["state_entry_version"].clone();
    owner_cli(&url, &issue, old_run, "cancel", version(&url, &issue));
    let anchor = issue_activity(&url, &issue, 0).pop().unwrap();
    assert_eq!(anchor["kind"], "run_cancelled_before_start");
    assert_eq!(anchor["run_id"], old_run);
    let old_usage = export(&url, "0", "9999999999", None)["items"][0].clone();
    assert_eq!(old_usage["run_id"], old_run);
    assert_eq!(old_usage["settled_at"], anchor["timestamp"]);
    let old_resume_base = version(&url, &issue);
    drop(stream);
    shutdown(process);

    // Record the old resume with the runner offline so it cannot claim again
    // until Work is entered through the configured rework action.
    let (process, url) = server(&f);
    owner_cli(&url, &issue, old_run, "resume", old_resume_base);
    let resumed = show(&url, &issue);
    assert_eq!(resumed["version"], old_resume_base + 1);
    assert_eq!(resumed["state_entry_version"], old_entry);
    let resume_events = issue_activity(&url, &issue, anchor["sequence"].as_i64().unwrap());
    assert_eq!(resume_events.len(), 1);
    assert_eq!(resume_events[0]["kind"], "issue_resumed");
    assert_eq!(resume_events[0]["run_id"], old_run);
    assert_eq!(resume_events[0]["issue_version"], resumed["version"]);
    issue_action(
        &url,
        &issue,
        "send",
        json!({"workflow_revision":13,"base_version":version(&url, &issue)}),
    )
    .error_for_status()
    .unwrap();
    let queue_url = format!("{url}/v1/activity?snapshot=true&state=check");
    let in_check = frame(&mut activity::stream(&queue_url));
    assert_eq!(in_check["issues"][0]["issue_id"], issue);
    let work = take(&url, &issue, "rework", version(&url, &issue), &proof);
    assert_ne!(work["state_entry_version"], old_entry);
    let (_stream, offer) = assignment(&url);
    let new_run = offer["run_id"].as_str().unwrap();
    assert_ne!(new_run, old_run);
    owner_cli(&url, &issue, new_run, "cancel", version(&url, &issue));
    let parked = show(&url, &issue);
    assert_eq!(parked["status"], "parked");
    assert_eq!(parked["run"]["id"], new_run);
    assert_eq!(parked["state_entry_version"], work["state_entry_version"]);
    let usage = export(&url, "0", "9999999999", None);
    let items = usage["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert!(items.contains(&old_usage));
    let snapshot = frame(&mut activity::stream(&queue_url));
    assert_eq!(snapshot["issues"], json!([]));

    assert_eq!(
        change(&url, &issue, old_run, "resume", USER, old_resume_base).status(),
        204
    );
    quiet(&url);
    assert_eq!(show(&url, &issue), parked);
    assert_eq!(export(&url, "0", "9999999999", None), usage);

    let cursor = in_check["high_water"].as_i64().unwrap();
    let mut replay = activity::stream(&format!("{queue_url}&after={cursor}"));
    assert_eq!(frame(&mut replay), snapshot);
    assert_eq!(
        frame(&mut replay),
        json!({"type":"replay","event":{
            "sequence":cursor+1, "issue_id":issue, "membership":"exited"
        }})
    );
    assert_eq!(
        frame(&mut replay),
        json!({"type":"checkpoint","phase":"replay","through":snapshot["high_water"]})
    );
    drop(replay);
    shutdown(process);
    let db = Connection::open(&f.db).unwrap();
    let stored: (i64, i64) = db
        .query_row(
            "SELECT settlement_timestamp,settlement_sequence FROM runs WHERE id=?",
            [old_run],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        stored,
        (
            anchor["timestamp"].as_i64().unwrap(),
            anchor["sequence"].as_i64().unwrap()
        )
    );
}

#[test]
fn rework_uses_a_fresh_entry_but_retains_exact_stop_and_evidence() {
    let mut f = Fixture::new();
    let (process, url) = server(&f);
    let issue = create(&url, &["--workflow-revision", "13"]);
    let old_proof = publish(&url, &issue);
    let (stream, assignment) = assignment(&url);
    let run = Attempt::new(&assignment);
    assert_eq!(run.start(&url).status(), 204);
    run.submit(&url, version(&url, &issue))
        .error_for_status()
        .unwrap();
    let check = version(&url, &issue);
    let _replacement = publish(&url, &issue);
    let base = version(&url, &issue);
    for request in [
        json!({"workflow_revision":13,"base_version":base}),
        json!({"workflow_revision":13,"base_version":check,"evidence_version":old_proof}),
    ] {
        assert_eq!(issue_action(&url, &issue, "rework", request).status(), 409);
    }
    let queue_url = format!("{url}/v1/activity?state=check");
    let mut queue = activity::stream(&format!("{queue_url}&snapshot=true"));
    let snapshot = frame(&mut queue);
    assert_eq!(snapshot["issues"][0]["issue_id"], issue);
    assert_eq!(snapshot["issues"][0]["state_entry_version"], check);
    assert_eq!(snapshot["issues"][0]["version"], base);
    let work = take(&url, &issue, "rework", base, &old_proof);
    assert_eq!(work["workflow_state"], "build");
    let entry = work["state_entry_version"].as_i64().unwrap();
    assert_eq!(entry, base + 1);
    let exit = frame(&mut queue);
    assert_eq!(exit["event"]["issue_id"], issue);
    assert_eq!(exit["event"]["membership"], "exited");
    assert!(exit["event"].get("workflow_state").is_none());
    drop(queue);
    let current = show(&url, &issue);
    assert_eq!(current["transition_evidence"]["version_id"], old_proof);
    assert_eq!(current["transition_evidence"]["from_entry_version"], check);
    assert_eq!(run.submit(&url, version(&url, &issue)).status(), 409);
    assert_eq!(
        http()
            .get(run.path(&url, "launch"))
            .bearer_auth(&run.key)
            .send()
            .unwrap()
            .status(),
        409
    );
    let receipt = run.finish(&url);
    assert_eq!(receipt["outcome"], "progress");
    assert_eq!(run.finish(&url), receipt);
    run.stop(&url, Uuid::new_v4());
    assert_eq!(show(&url, &issue)["run"]["stop_pending"], true);
    drop(stream);
    shutdown(process);

    let bundle = f.root.path().join("bundle");
    let restored = f.root.path().join("restored");
    for (op, args) in [
        ("create", vec![&f.db, &bundle]),
        ("verify", vec![&bundle]),
        ("restore", vec![&bundle, &restored]),
    ] {
        let output = command().args(["backup", op]).args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    f.db = restored.join("shunt.sqlite");
    let (_server, url) = f.server("");
    let mut stream = assignments(&url);
    assert_eq!(run.finish(&url), receipt);
    assert_eq!(
        show(&url, &issue)["transition_evidence"]["version_id"],
        old_proof
    );
    run.stop(&url, run.execution);
    assert_eq!(show(&url, &issue)["run"]["id"], run.id);
    assert_eq!(show(&url, &issue)["run"]["stop_pending"], false);
    let hold = command()
        .env("SHUNT_USER_KEY", USER)
        .args(["--server", &url, "restore", "status"])
        .output()
        .unwrap();
    let status: Value = serde_json::from_slice(&hold.stdout).unwrap();
    let hold_id = status["restore_id"].as_str().unwrap();
    let release = command()
        .env("SHUNT_USER_KEY", USER)
        .args([
            "--server",
            &url,
            "restore",
            "activate",
            hold_id,
            "--original-fenced",
        ])
        .output()
        .unwrap();
    assert!(
        release.status.success(),
        "{}",
        String::from_utf8_lossy(&release.stderr)
    );
    let next = Attempt::new(&frame(&mut stream));
    assert_ne!(next.id, run.id);
    assert_eq!(next.start(&url).status(), 204);
    let launch: Value = http()
        .get(next.path(&url, "launch"))
        .bearer_auth(&next.key)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(launch["state_entry_version"], entry);
    let queue_url = format!("{url}/v1/activity?state=check");
    let mut queue = activity::stream(&format!("{queue_url}&snapshot=true"));
    assert_eq!(frame(&mut queue)["issues"], json!([]));
    let submitted: Value = next
        .submit(&url, version(&url, &issue))
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let new_entry = submitted["state_entry_version"].as_i64().unwrap();
    assert!(new_entry > entry);
    let event = frame(&mut queue);
    assert_eq!(event["event"]["issue_id"], issue);
    assert_eq!(event["event"]["membership"], "entered");
    assert_eq!(event["event"]["issue_version"], new_entry);
    drop(queue);
    let mut snapshot = activity::stream(&format!("{queue_url}&snapshot=true"));
    assert_eq!(
        frame(&mut snapshot)["issues"][0]["state_entry_version"],
        new_entry
    );
    assert_eq!(
        issue_action(
            &url,
            &issue,
            "rework",
            json!({"workflow_revision":13,"base_version":version(&url,&issue)})
        )
        .status(),
        409
    );
}

#[test]
fn reopen_reblocks_direct_and_alias_dependents_and_fences_only_unadmitted_work() {
    for admitted in [false, true] {
        let f = Fixture::new();
        let (mut process, mut url) = server(&f);
        let issue = create(&url, &["--workflow-revision", "13"]);
        let alias = create(&url, &["--duplicate-of", &issue]);
        let dependent = create(&url, &["--blocked-by", &issue, "--blocked-by", &alias]);
        let unrelated = create(&url, &["--duplicate-of", &alias]);
        let proof = publish(&url, &issue);
        let (mut stream, first) = assignment(&url);
        let root = Attempt::new(&first);
        assert_eq!(root.start(&url).status(), 204);
        root.submit(&url, version(&url, &issue))
            .error_for_status()
            .unwrap();
        issue_action(
            &url,
            &issue,
            "accept",
            json!({"workflow_revision":13,"base_version":version(&url,&issue)}),
        )
        .error_for_status()
        .unwrap();
        let original_receipt = root.finish(&url);
        root.stop(&url, root.execution);
        let claim = frame(&mut stream);
        let attempt = Attempt::new(&claim);
        assert_eq!(show(&url, &dependent)["run"]["id"], attempt.id);
        if admitted {
            assert_eq!(attempt.start(&url).status(), 204);
        }

        let prior = show(&url, &dependent);
        let replacement = publish(&url, &issue);
        assert_ne!(replacement, proof);
        let base = version(&url, &issue);
        let unrelated_version = version(&url, &unrelated);
        if !admitted {
            // Abort the final dependent row after the edge, evidence and fence were staged.
            drop(stream);
            shutdown(process);
            let db = Connection::open(&f.db).unwrap();
            db.execute_batch("CREATE TRIGGER fail_reblock BEFORE INSERT ON activity_related WHEN NEW.kind='blocker_reopened' BEGIN SELECT RAISE(ABORT,'fixture'); END").unwrap();
            drop(db);
            (process, url) = f.server("");
            let before = show(&url, &issue);
            let replay = assignment(&url);
            assert_eq!(replay.1, claim);
            assert_eq!(
                issue_action(
                    &url,
                    &issue,
                    "reopen",
                    json!({"workflow_revision":13,"base_version":base,"evidence_version":proof})
                )
                .status(),
                500
            );
            assert_eq!(show(&url, &issue), before);
            assert_eq!(show(&url, &dependent), prior);
            drop(replay);
            shutdown(process);
            let db = Connection::open(&f.db).unwrap();
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM activity WHERE action='reopen'",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
                0
            );
            db.execute_batch("DROP TRIGGER fail_reblock").unwrap();
            drop(db);
            (process, url) = f.server("");
            let replay = assignment(&url);
            assert_eq!(replay.1, claim);
            stream = replay.0;
        }

        let terminal = show(&url, &issue);
        assert_eq!(terminal["workflow_state"], "done");
        let terminal_entry = terminal["state_entry_version"].as_i64().unwrap();
        assert_eq!(terminal["version"], base);
        let mut queue = activity::stream(&format!("{url}/v1/activity?snapshot=true"));
        assert_eq!(frame(&mut queue)["issues"], json!([]));
        let mut dependent_activity = activity::stream(&format!(
            "{url}/v1/issues/{dependent}/activity?snapshot=true"
        ));
        assert_eq!(
            frame(&mut dependent_activity)["issue"]["version"],
            prior["version"]
        );
        let reopen = take(&url, &issue, "reopen", base, &proof);
        assert_eq!(reopen["workflow_state"], "build");
        assert!(reopen["state_entry_version"].as_i64().unwrap() > terminal_entry);
        let pin = show(&url, &issue)["transition_evidence"].clone();
        assert_eq!(pin["version_id"], proof);
        assert_eq!(pin["from_entry_version"], terminal_entry);
        let event = frame(&mut dependent_activity);
        assert_eq!(event["event"]["issue_id"], dependent);
        assert_eq!(event["event"]["kind"], "blocker_reopened");
        assert_eq!(
            event["event"]["issue_version"],
            prior["version"].as_i64().unwrap() + 1
        );
        let checkpoint = frame(&mut dependent_activity);
        assert_eq!(checkpoint["type"], "checkpoint");
        drop(dependent_activity);
        // Terminal and work are outside the landed actor queue.
        let checkpoint = frame(&mut queue);
        assert_eq!(checkpoint["type"], "checkpoint");
        assert!(
            checkpoint["through"].as_i64().unwrap() >= event["event"]["sequence"].as_i64().unwrap()
        );
        assert_eq!(root.finish(&url), original_receipt);
        let current = show(&url, &dependent);
        assert_eq!(
            current["version"].as_i64().unwrap(),
            prior["version"].as_i64().unwrap() + 1
        );
        assert_eq!(
            current["status"],
            if admitted { "running" } else { "blocked" }
        );
        for blocker in current["blockers"].as_array().unwrap() {
            assert_eq!(blocker["canonical_issue_id"], issue);
            assert_eq!(blocker["complete"], false);
        }
        assert_eq!(version(&url, &unrelated), unrelated_version);
        if admitted {
            let usage = export(&url, "0", "9223372036854775807", None);
            assert_eq!(usage["items"].as_array().unwrap().len(), 1);
            assert_eq!(usage["items"][0]["run_id"], root.id);
            let receipt = attempt.finish(&url);
            assert_eq!(receipt["outcome"], "stalled");
            assert_eq!(attempt.finish(&url), receipt);
            assert_eq!(show(&url, &dependent)["status"], "blocked");
            attempt.stop(&url, Uuid::new_v4());
            assert_eq!(show(&url, &issue)["run"]["id"], root.id);
            assert_eq!(show(&url, &dependent)["run"]["stop_pending"], true);
            attempt.stop(&url, attempt.execution);
        } else {
            assert_eq!(attempt.start(&url).status(), 403);
            assert_eq!(current["run"]["recovery"], "blocked_before_start");
        }
        let usage = export(&url, "0", "9223372036854775807", None);
        let rows = usage["items"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(usage["next_cursor"].is_null());
        let dependent_usage = rows.iter().find(|row| row["run_id"] == attempt.id).unwrap();
        assert_eq!(dependent_usage["issue_id"], dependent);
        assert!(dependent_usage["usage"].is_null());
        if admitted {
            assert_eq!(dependent_usage["outcome"], "stalled");
            assert!(dependent_usage["recovery"].is_null());
        } else {
            assert_eq!(dependent_usage["settled_at"], event["event"]["timestamp"]);
            assert_eq!(dependent_usage["recovery"], "blocked_before_start");
            assert!(dependent_usage["outcome"].is_null());
        }
        let next = Attempt::new(&frame(&mut stream));
        assert_eq!(show(&url, &issue)["run"]["id"], next.id);
        assert_ne!(next.id, root.id);
        assert_eq!(next.start(&url).status(), 204);
        let submitted: Value = next
            .submit(&url, version(&url, &issue))
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        let entered = loop {
            let frame = frame(&mut queue);
            if frame["type"] != "checkpoint" {
                break frame;
            }
        };
        assert_eq!(entered["event"]["issue_id"], issue);
        assert_eq!(entered["event"]["membership"], "entered");
        assert_eq!(
            entered["event"]["issue_version"],
            submitted["state_entry_version"]
        );
        drop(queue);
        drop(stream);
        shutdown(process);
        let db = Connection::open(&f.db).unwrap();
        let event:(i64,Option<String>)=db.query_row(
            "SELECT count(*), r.run_id FROM activity a JOIN activity_related r USING(sequence)
             WHERE a.issue_id=? AND a.action='reopen' AND r.issue_id=? AND r.kind='blocker_reopened'",
            [&issue,&dependent],|row|Ok((row.get(0)?,row.get(1)?)),
        ).unwrap();
        assert_eq!(event, (1, (!admitted).then_some(attempt.id)));
    }
}
