use super::*;

fn release_restore(url: &str, directory: &Path) {
    let manifest: Value =
        serde_json::from_slice(&fs::read(directory.join("restore-manifest.json")).unwrap())
            .unwrap();
    let id = manifest["restore"]["restore_id"].as_str().unwrap();
    assert!(
        command()
            .env("SHUNT_USER_KEY", USER)
            .args([
                "--server",
                url,
                "restore",
                "activate",
                id,
                "--original-fenced"
            ])
            .status()
            .unwrap()
            .success()
    );
}

fn schedule(url: &str, args: &[&str]) -> Value {
    let output = command()
        .env("SHUNT_USER_KEY", USER)
        .args(["--server", url, "schedule"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn user_schedule_controls_survive_restart_independently() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    assert_eq!(
        schedule(&url, &["set", "pause", "--base-revision", "0"])["paused"],
        true
    );
    let create = [
        "create",
        "--expression",
        "0 0 29 2 *",
        "--timezone",
        "UTC",
        "--task",
        "no-op",
    ];
    let created = schedule(&url, &create);
    assert_eq!(created["schedule"]["enabled"], true);
    assert_eq!(created["schedule"]["workflow_state"], "implement");
    assert_eq!(schedule(&url, &create), created);
    for key in [RUNNER, EXTERNAL] {
        assert_eq!(
            http()
                .get(format!("{url}/v1/schedule"))
                .bearer_auth(key)
                .send()
                .unwrap()
                .status(),
            403
        );
        assert_eq!(
            http()
                .post(format!("{url}/v1/schedule/control"))
                .bearer_auth(key)
                .json(&json!({"action":"resume","base_revision":2}))
                .send()
                .unwrap()
                .status(),
            403
        );
    }
    assert_eq!(
        schedule(&url, &["set", "disable", "--base-revision", "2"])["schedule"]["enabled"],
        false
    );
    drop(server);
    let (_server, url) = f.server("");
    let status = schedule(&url, &["show"]);
    assert_eq!(status["paused"], true);
    assert_eq!(status["schedule"]["enabled"], false);
    assert!(status["latest_receipt"].is_null());
    let resumed = schedule(&url, &["set", "resume", "--base-revision", "3"]);
    assert_eq!(resumed["paused"], false);
    assert_eq!(resumed["schedule"]["enabled"], false);
    schedule(&url, &["set", "enable", "--base-revision", "4"]);
    wait_until(|| schedule(&url, &["show"])["schedule"]["next_due"].is_i64());
}

/// Advance only the disposable server's realtime clock. Tokio deadlines and the
/// runner recovery lease clock keep their normal monotonic behavior.
#[cfg(all(
    target_os = "linux",
    target_env = "gnu",
    target_pointer_width = "64",
    not(target_feature = "crt-static")
))]
#[test]
fn pinned_timer_keeps_its_imported_wait_through_overlap_restart_and_restore() {
    let mut f = Fixture::new();
    let dir = f.root.path().to_path_buf();
    let lib = dir.join("wall-clock.so");
    assert!(
        Command::new("cc")
            .args(["-shared", "-fPIC", "-o"])
            .arg(&lib)
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/schedule-clock.c"
            ))
            .status()
            .unwrap()
            .success()
    );
    let clock = dir.join("clock");
    const BASE: i64 = 29_454_840; // a UTC epoch minute divisible by five
    let advance = |offset: i64| {
        let tmp = dir.join("clock.next");
        fs::write(&tmp, ((BASE + offset) * 60).to_string()).unwrap();
        fs::rename(tmp, &clock).unwrap();
    };
    let file = dir.join("workflow.json");
    let spec = json!({"revision":13,"initial_external_wait":"done",
        "activate":{"actor":"external:tracer","to_work":"build"},"complete":{"to_terminal":"shipped"}});
    fs::write(&file, spec.to_string()).unwrap();
    let activate = |url: &str, id: &str| {
        let output = command()
            .env("SHUNT_EXTERNAL_KEY", EXTERNAL)
            .args([
                "--server",
                url,
                "workflow",
                "activate",
                id,
                "--base-version",
                "1",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let serve = |f: &Fixture, definition: Option<&Path>| {
        let mut cmd = command();
        cmd.env("LD_PRELOAD", &lib).env("FIXTURE_CLOCK", &clock);
        f.server_command("", "127.0.0.1:0", definition, cmd)
    };
    let receipt = |url: &str, offset: i64, want: &str| {
        advance(offset);
        wait_until(|| schedule(url, &["show"])["latest_receipt"]["utc_minute"] == BASE + offset);
        let receipt = schedule(url, &["receipt", &(BASE + offset).to_string()]);
        assert_eq!(receipt["disposition"], want);
        receipt
    };

    advance(0);
    let (server, url) = serve(&f, Some(&file));
    let created = schedule(
        &url,
        &[
            "create",
            "--expression",
            "*/5 * * * *",
            "--timezone",
            "UTC",
            "--workflow-revision",
            "13",
            "--task",
            "no-op",
        ],
    );
    assert_eq!(created["schedule"]["considered_through"], BASE);
    assert_eq!(created["schedule"]["workflow_revision"], 13);
    assert_eq!(created["schedule"]["workflow_state"], "done");
    let open = assignments(&url); // capacity is present before the timer creates the issue
    let first = receipt(&url, 5, "created");
    let issue = first["issue_id"].as_str().unwrap();
    let waiting = cli(&url, &["show", issue]);
    assert_eq!(waiting["workflow_revision"], 13);
    assert_eq!(waiting["workflow_state"], "done");
    assert_eq!(waiting["status"], "external_wait");
    assert_eq!(waiting["state_entry_version"], 1);
    assert!(waiting["run"].is_null());
    receipt(&url, 10, "skipped_overlap"); // issue still open, no attempt
    assert!(cli(&url, &["show", issue])["run"].is_null());
    drop(open);
    activate(&url, issue);
    let (_stream, a) = assignment(&url);
    let run = format!("{url}/v1/runs/{}", a["run_id"].as_str().unwrap());
    let key = a["run_key"].as_str().unwrap();
    let execution_id = Uuid::new_v4();
    let valid_create =
        json!({"expression":"*/5 * * * *","timezone":"UTC","task":"no-op","workflow_revision":13});
    for credential in [RUNNER, EXTERNAL, key] {
        for response in [
            http()
                .get(format!("{url}/v1/schedule"))
                .bearer_auth(credential)
                .send()
                .unwrap(),
            http()
                .post(format!("{url}/v1/schedule"))
                .bearer_auth(credential)
                .json(&valid_create)
                .send()
                .unwrap(),
            http()
                .get(format!("{url}/v1/schedule/receipts/{}", BASE + 5))
                .bearer_auth(credential)
                .send()
                .unwrap(),
            http()
                .post(format!("{url}/v1/schedule/control"))
                .bearer_auth(credential)
                .json(&json!({"action":"pause","base_revision":1}))
                .send()
                .unwrap(),
        ] {
            assert_eq!(response.status(), 403);
        }
    }
    assert_eq!(http().post(format!("{url}/v1/schedule")).bearer_auth(USER)
        .json(&json!({"workflow_revision":2,"expression":"*/5 * * * *","timezone":"UTC","task":"no-op"})).send().unwrap().status(),409);
    let post = |url: &str, key: &str, body: Value| {
        http()
            .post(url)
            .bearer_auth(key)
            .json(&body)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
    };
    post(
        &format!("{run}/start"),
        key,
        json!({ "execution_id":execution_id }),
    );
    let prior = cli(&url, &["show", issue]);

    assert_eq!(prior["run"]["launch"]["state_entry_version"], 2);
    assert_eq!(prior["run"]["launch"]["workflow_revision"], 13);
    post(
        &format!("{run}/logs"),
        key,
        json!({"execution_id":execution_id,"report":{"sequence":1,"stream":"stdout","text":"retained marker","truncated":false}}),
    );
    let version = cli(&url, &["show", issue])["version"].clone();
    post(
        &format!("{run}/workflow/complete"),
        key,
        json!({"execution_id":execution_id,"report":{"base_version":version}}),
    );
    receipt(&url, 15, "skipped_overlap");
    post(
        &format!("{run}/finish"),
        key,
        json!({"execution_id":execution_id,"report":{"process":{"status":"exited","code":0,"revision":f.revision},"usage":null}}),
    );
    post(
        &format!("{run}/ownership"),
        RUNNER,
        json!({"execution_id":Uuid::new_v4(),"observation":"stopped"}),
    );
    receipt(&url, 20, "skipped_overlap");
    post(
        &format!("{run}/ownership"),
        RUNNER,
        json!({"execution_id":execution_id,"observation":"stopped"}),
    );
    let history = cli(
        &url,
        &["show", issue, "--run", a["run_id"].as_str().unwrap()],
    );
    assert_eq!(history["run"]["logs"][0]["text"], "retained marker");
    assert_eq!(history["run"]["result"]["outcome"], "progress");
    assert_eq!(cli(&url, &["show", issue])["workflow_state"], "shipped");
    drop(server);
    let mut newer = spec.clone();
    newer["revision"] = json!(14);
    newer["initial_external_wait"] = json!("new-intake");
    fs::write(&file, newer.to_string()).unwrap();
    let (server, url) = serve(&f, Some(&file));
    let runner = run_runner(&url, "cat >/dev/null; exit 0", &[], None);
    let second = receipt(&url, 30, "created"); // jump over minute 25
    let next_issue = second["issue_id"].as_str().unwrap();
    assert_ne!(next_issue, issue);
    assert_eq!(cli(&url, &["show", next_issue])["status"], "external_wait");
    assert_eq!(cli(&url, &["show", next_issue])["workflow_revision"], 13);
    assert_eq!(cli(&url, &["show", next_issue])["workflow_state"], "done");
    activate(&url, next_issue);
    wait_until(|| {
        let view = cli(&url, &["show", next_issue]);
        view["run"]["phase"] == "settled" && view["run"]["stop_pending"] == false
    });
    let view = cli(&url, &["show", next_issue]);
    assert_eq!(view["task"], "no-op");
    assert_eq!(view["run"]["result"]["process"]["code"], 0);
    drop(runner);
    advance(41); // jump to a nonmatching minute
    wait_until(|| schedule(&url, &["show"])["schedule"]["next_due"] == BASE + 45);
    advance(35);
    drop(server);
    let (server, url) = serve(&f, Some(&file)); // earlier wall time cannot lower the durable floor
    wait_until(|| schedule(&url, &["show"])["schedule"]["next_due"] == BASE + 45);
    assert_eq!(
        schedule(&url, &["show"])["schedule"]["considered_through"],
        BASE + 41
    );
    receipt(&url, 45, "skipped_overlap");
    drop(server);
    advance(65);
    let (mut server, url) = serve(&f, None); // restart skips even the matching current minute
    wait_until(|| schedule(&url, &["show"])["schedule"]["next_due"] == BASE + 70);
    schedule(&url, &["set", "pause", "--base-revision", "1"]);
    advance(80);
    schedule(&url, &["set", "resume", "--base-revision", "2"]);
    wait_until(|| schedule(&url, &["show"])["schedule"]["next_due"] == BASE + 85);
    receipt(&url, 85, "skipped_overlap");
    assert_eq!(schedule(&url, &["receipt", &(BASE + 5).to_string()]), first);
    rustix::process::kill_process(
        rustix::process::Pid::from_child(&server.0),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(server.wait_for_exit().success());
    let db = Connection::open(&f.db).unwrap();
    let mut stmt = db
        .prepare("SELECT utc_minute-? FROM schedule_receipts ORDER BY utc_minute")
        .unwrap();
    let processed = stmt
        .query_map([BASE], |r| r.get::<_, i64>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(processed, [5, 10, 15, 20, 30, 45, 85]);
    assert_eq!(
        db.query_row("SELECT count(*) FROM issues", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        2
    );
    drop(stmt);
    drop(db);
    let bundle = dir.join("bundle");
    let target = dir.join("restore");
    let backup = |args: &[&Path], action: &str| {
        let out = command()
            .args(["backup", action])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let source = fs::read(&f.db).unwrap();
    backup(&[&f.db, &bundle], "create");
    let manifest = fs::read(bundle.join("manifest.json")).unwrap();
    let image = fs::read(bundle.join("shunt.sqlite")).unwrap();
    let archived = backup(&[&bundle], "verify");
    let restored = backup(&[&bundle, &target], "restore");
    assert!(restored["restore"]["restore_id"].is_string());
    assert_ne!(
        restored["restore"]["restored_sha256"],
        restored["restore"]["snapshot_sha256"]
    );
    assert_eq!(fs::read(&f.db).unwrap(), source);
    assert_eq!(fs::read(bundle.join("manifest.json")).unwrap(), manifest);
    assert_eq!(fs::read(bundle.join("shunt.sqlite")).unwrap(), image);
    assert_eq!(backup(&[&bundle], "verify"), archived);
    f.db = dir.join("moved.sqlite");
    fs::rename(target.join("shunt.sqlite"), &f.db).unwrap();
    for off in [100, 110] {
        advance(off);
        let (_restored, url) = serve(&f, None);
        let status = schedule(&url, &["show"]);
        assert_eq!(status["restore_held"], true);
        assert_eq!(status["paused"], false);
        assert_eq!(status["schedule"]["workflow_revision"], 13);
        assert_eq!(status["latest_receipt"]["utc_minute"], BASE + 85);
        assert_eq!(schedule(&url, &["receipt", &(BASE + 5).to_string()]), first);
        assert_eq!(
            cli(
                &url,
                &["show", issue, "--run", a["run_id"].as_str().unwrap()]
            ),
            history
        );
        assert_eq!(cli(&url, &["show", next_issue])["run"], view["run"]);
    }
    let (_restored, url) = serve(&f, None);
    assert_eq!(
        schedule(&url, &["show"])["schedule"]["considered_through"],
        BASE + 85
    );
    release_restore(&url, &target);
    assert_eq!(
        schedule(&url, &["show"])["schedule"]["considered_through"],
        BASE + 110
    );
    wait_until(|| schedule(&url, &["show"])["schedule"]["next_due"] == BASE + 115);
    receipt(&url, 115, "skipped_overlap");
    for off in [95, 100, 105, 110] {
        assert_eq!(
            http()
                .get(format!("{url}/v1/schedule/receipts/{}", BASE + off))
                .bearer_auth(USER)
                .send()
                .unwrap()
                .status(),
            404
        );
    }
}

#[test]
fn moved_restored_database_keeps_restore_hold_across_two_restarts() {
    let mut f = Fixture::new();
    let (mut server, url) = f.server("");
    schedule(
        &url,
        &[
            "create",
            "--expression",
            "0 0 29 2 *",
            "--timezone",
            "UTC",
            "--task",
            "no-op",
        ],
    );
    rustix::process::kill_process(
        rustix::process::Pid::from_child(&server.0),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(server.wait_for_exit().success());
    let bundle = f.root.path().join("bundle");
    let restored = f.root.path().join("restore");
    for (action, src, dest) in [("create", &f.db, &bundle), ("restore", &bundle, &restored)] {
        let output = command()
            .args(["backup", action])
            .arg(src)
            .arg(dest)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    f.db = f.root.path().join("relocated.sqlite");
    fs::rename(restored.join("shunt.sqlite"), &f.db).unwrap();
    for _ in 0..2 {
        let (_server, url) = f.server("");
        let view = schedule(&url, &["show"]);
        assert_eq!(view["restore_held"], true);
        assert_eq!(view["paused"], false);
        assert_eq!(view["schedule"]["enabled"], true);
        assert_eq!(view["revision"], 1);
        assert!(view["schedule"]["next_due"].is_null());
    }
    let (_server, url) = f.server("");
    release_restore(&url, &restored);
    wait_until(|| schedule(&url, &["show"])["schedule"]["next_due"].is_i64());
}

#[test]
fn manual_receipt_replays_on_held_restore_without_admitting_pending_run() {
    use super::quarantine::{post, stop};

    let mut f = Fixture::new();
    let definition = f.root.path().join("manual-workflow.json");
    fs::write(
        &definition,
        r#"{"revision":13,"initial_external_wait":"intake",
        "activate":{"actor":"external:tracer","to_work":"build"},
        "complete":{"to_terminal":"shipped"}}"#,
    )
    .unwrap();
    let (mut server, url) = f.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    let initial = schedule(
        &url,
        &[
            "create",
            "--workflow-revision",
            "13",
            "--expression",
            "0 0 29 2 *",
            "--timezone",
            "UTC",
            "--task",
            "manual no-op",
        ],
    );
    let request = Uuid::new_v4().to_string();
    let fresh = Uuid::new_v4().to_string();
    let trigger = |url: &str, key: &str, id: &str| {
        post(
            &format!("{url}/v1/schedule/trigger"),
            key,
            json!({"request_id":id}),
        )
    };
    let request_args = ["trigger", "--request-id", &request];
    let receipt = schedule(&url, &request_args);
    assert_eq!(receipt["request_id"], request);
    let issue = receipt["issue_id"].as_str().unwrap();
    let view = cli(&url, &["show", issue]);
    assert_eq!(view["workflow_revision"], 13);
    assert_eq!(view["status"], "external_wait");
    assert_eq!(view["state_entry_version"], 1);
    assert_eq!(
        schedule(&url, &["show"])["schedule"]["considered_through"],
        initial["schedule"]["considered_through"]
    );
    assert!(schedule(&url, &["show"])["latest_receipt"].is_null());
    schedule(&url, &["set", "disable", "--base-revision", "1"]);
    assert_eq!(trigger(&url, USER, &fresh).status(), 409);
    assert_eq!(schedule(&url, &request_args), receipt);
    schedule(&url, &["set", "enable", "--base-revision", "2"]);

    let output = command()
        .env("SHUNT_EXTERNAL_KEY", EXTERNAL)
        .args([
            "--server",
            &url,
            "workflow",
            "activate",
            issue,
            "--base-version",
            "1",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let (stream, a) = assignment(&url);
    let run = a["run_id"].as_str().unwrap();
    let key = a["run_key"].as_str().unwrap();
    for bad_key in [RUNNER, EXTERNAL, key] {
        assert_eq!(trigger(&url, bad_key, &request).status(), 403);
        assert_eq!(trigger(&url, bad_key, &fresh).status(), 403);
    }
    let pending = cli(&url, &["show", issue, "--run", run]);
    assert_eq!(pending["run"]["phase"], "assigned");
    let end = |server: &mut Process| {
        rustix::process::kill_process(
            rustix::process::Pid::from_child(&server.0),
            rustix::process::Signal::TERM,
        )
        .unwrap();
        assert!(server.wait_for_exit().success());
    };
    drop(stream);
    end(&mut server);

    let bundle = f.root.path().join("manual-bundle");
    let restore = f.root.path().join("manual-restore");
    for (operation, src, dest) in [("create", &f.db, &bundle), ("restore", &bundle, &restore)] {
        let output = command()
            .args(["backup", operation])
            .arg(src)
            .arg(dest)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let source = f.db.clone();
    f.db = restore.join("shunt.sqlite");
    let (mut restored, url) = f.server("");
    let mut observer = assignments(&url);
    let calls = f.root.path().join("held-command");
    let held_runner = run_runner(&url, "touch \"$1\"", &[&calls], None);
    let mut frames = String::new();
    std::io::Read::read_to_string(&mut observer, &mut frames).unwrap();
    assert!(frames.contains("superseded") && !frames.contains("data:"));
    let manifest: Value =
        serde_json::from_slice(&fs::read(restore.join("restore-manifest.json")).unwrap()).unwrap();
    assert_eq!(
        post(
            &format!("{url}/v1/restore"),
            USER,
            json!({"restore_id":manifest["restore"]["restore_id"],"original_fenced":true})
        )
        .status(),
        409
    );
    let paused = schedule(&url, &["show"]);
    assert_eq!(paused["restore_held"], true);
    assert_eq!(paused["paused"], false);
    assert_eq!(schedule(&url, &request_args), receipt);
    assert_eq!(trigger(&url, USER, &fresh).status(), 409);
    assert_eq!(schedule(&url, &["show"]), paused);
    assert_eq!(cli(&url, &["show", issue, "--run", run]), pending);
    assert_eq!(
        post(
            &format!("{url}/v1/runs/{run}/start"),
            key,
            json!({"execution_id": Uuid::new_v4()})
        )
        .status(),
        409
    );
    assert_eq!(cli(&url, &["show", issue, "--run", run]), pending);
    assert!(!calls.exists());
    drop(held_runner);
    end(&mut restored);
    let db = Connection::open(&f.db).unwrap();
    assert_eq!(
        db.query_row("SELECT count(*) FROM manual_schedule_receipts", [], |r| r
            .get::<_, i64>(
            0
        ))
        .unwrap(),
        1
    );
    assert!(
        db.query_row(
            "SELECT execution_id IS NULL AND NOT stop_pending FROM runs WHERE id=?",
            [run],
            |r| r.get::<_, bool>(0)
        )
        .unwrap()
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM activity WHERE run_id=? AND kind='run_started'",
            [run],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    drop(db);

    // Run ordinary settlement on the original database. The restored copy stays paused.
    f.db = source;
    let (_server, url) = f.server("");
    let (_stream, replayed) = assignment(&url);
    assert_eq!(replayed, a);
    let owner = Uuid::new_v4().to_string();
    let path = format!("{url}/v1/runs/{run}");
    post(&format!("{path}/start"), key, json!({"execution_id":owner}))
        .error_for_status()
        .unwrap();
    let version = cli(&url, &["show", issue])["version"].clone();
    post(
        &format!("{path}/workflow/complete"),
        key,
        json!({"execution_id":owner,"report":{"base_version":version}}),
    )
    .error_for_status()
    .unwrap();
    assert_eq!(trigger(&url, USER, &fresh).status(), 409);
    post(
        &format!("{path}/finish"),
        key,
        json!({"execution_id":owner,"report":{"process":{"status":"exited","code":0,"revision":f.revision}}}),
    )
    .error_for_status()
    .unwrap();
    stop(&url, run, &Uuid::new_v4().to_string());
    assert_eq!(trigger(&url, USER, &fresh).status(), 409);
    stop(&url, run, &owner);
    let accepted = trigger(&url, USER, &fresh)
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .unwrap();
    assert_ne!(accepted["issue_id"], issue);
    assert_eq!(
        cli(&url, &["show", accepted["issue_id"].as_str().unwrap()])["status"],
        "external_wait"
    );
    assert_eq!(schedule(&url, &request_args), receipt);
}
