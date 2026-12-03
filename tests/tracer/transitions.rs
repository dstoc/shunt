use super::*;
use reqwest::blocking::Response;
use rusqlite::params;

fn external_cli(url: &str, args: &[&str]) -> Value {
    let output = command()
        .env("SHUNT_EXTERNAL_KEY", EXTERNAL)
        .args(["--server", url, "workflow"])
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

fn create(url: &str) -> String {
    cli(url, &["create", "--task", "workflow fixture"])["issue_id"]
        .as_str()
        .unwrap()
        .into()
}

fn post(path: &str, key: &str, body: Value) -> Response {
    http()
        .post(path)
        .bearer_auth(key)
        .json(&body)
        .send()
        .unwrap()
}

fn get(path: &str, key: &str) -> Response {
    http().get(path).bearer_auth(key).send().unwrap()
}

fn run_complete(path: &str, key: &str, version: i64, execution: &Value) -> Response {
    post(
        &format!("{path}/complete"),
        key,
        json!({"execution_id":execution,"report":{"workflow_revision":2,"base_version":version}}),
    )
}

fn complete(path: &str, key: &str, version: i64) -> Response {
    post(
        &format!("{path}/complete"),
        key,
        json!({"workflow_revision":2,"base_version":version}),
    )
}

#[test]
fn terminal_transition_fences_a_delivered_executor_and_releases_the_slot() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    let issue = create(&url);
    let (_stream, a) = assignment(&url);
    let next = create(&url);
    let view = external_cli(&url, &["inspect", &issue]);
    assert_eq!(
        view,
        json!({"issue_id":issue,"workflow_revision":2,"workflow_state":"implement",
        "state_entry_version":1,"version":2,"available_actions":["complete"]})
    );
    let done = external_cli(
        &url,
        &[
            "take",
            &issue,
            "complete",
            "--base-version",
            "2",
            "--workflow-revision",
            &view["workflow_revision"].to_string(),
        ],
    );
    assert_eq!(
        done,
        json!({"issue_id":issue,"workflow_revision":2,"workflow_state":"done",
        "state_entry_version":3,"version":3,"available_actions":[]})
    );
    drop(server);
    let (server, url) = f.server("");
    assert_eq!(external_cli(&url, &["inspect", &issue]), done);
    let issue_path = format!("{url}/v1/issues/{issue}/workflow");
    assert_eq!(complete(&issue_path, EXTERNAL, 2).status(), 409);
    assert_eq!(complete(&issue_path, EXTERNAL, 3).status(), 409);

    let marker = f.root.path().join("command-started");
    let mut child = command()
        .args(["--server", &url, "execute", "--", "/usr/bin/touch"])
        .arg(&marker)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    serde_json::to_writer(child.stdin.take().unwrap(), &a).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("HTTP 403"));
    assert!(!marker.exists());
    let (_stream, another) = assignment(&url);
    assert_eq!(cli(&url, &["show", &next])["run"]["id"], another["run_id"]);
    let view = cli(&url, &["show", &issue]);
    assert_eq!(
        (view["status"].as_str(), view["run"]["recovery"].as_str()),
        (Some("idle"), Some("cancelled_before_start"))
    );
    assert_eq!(view["run"]["phase"], "settled");
    assert_eq!(view["strikes"], 0);
    assert_eq!(view["run"]["stop_pending"], false);
    assert!(view["run"]["result"].is_null());
    drop(server);
    let db = Connection::open(&f.db).unwrap();
    let id = a["run_id"].as_str().unwrap();
    let count: i64 = db
        .query_row(
            "SELECT count(*) FROM runs WHERE id=? AND execution_id IS NULL
        AND finish IS NULL AND receipt IS NULL AND retry_after IS NULL AND stop_pending=0",
            [id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
    let mut activity = db
        .prepare(
            "SELECT kind,run_id FROM activity WHERE issue_id=? AND issue_version=3
         AND workflow_state='done' AND actor='external:tracer' ORDER BY sequence",
        )
        .unwrap();
    let events = activity
        .query_map([&issue], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        events,
        [
            ("issue_transitioned".into(), None),
            ("run_cancelled_before_start".into(), Some(id.into())),
        ]
    );
    let bytes = fs::read(&f.db).unwrap();
    for secret in [EXTERNAL, a["run_key"].as_str().unwrap()] {
        assert!(!bytes.windows(secret.len()).any(|w| w == secret.as_bytes()));
    }
}

#[test]
fn admitted_commands_keep_their_process_result_and_only_the_authoring_run_makes_progress() {
    for run_wins in [true, false] {
        let f = Fixture::new();
        let (server, url) = f.server("");
        let issue = create(&url);
        let (_stream, a) = assignment(&url);
        let key = a["run_key"].as_str().unwrap();
        let run = a["run_id"].as_str().unwrap();
        let external_path = format!("{url}/v1/issues/{issue}/workflow");
        let run_path = format!("{url}/v1/runs/{run}/workflow");
        let before = external_cli(&url, &["inspect", &issue]);
        let started = f.root.path().join("started");
        let release = f.root.path().join("release");
        // The command runs only after admission. Hold its exit while the two actors decide.
        let code = if run_wins { 7 } else { 0 };
        let shell = format!(
            r#"cat >/dev/null; touch "$1"; for i in $(seq 1 300); do
            if test -e "$2"; then exit {code}; fi; sleep 0.05; done; exit 98"#
        );
        let proxy = proxy::Proxy::start(url.clone());
        let runner = run_runner(&proxy.url, &shell, &[&started, &release]);
        wait_until(|| started.exists());
        assert_eq!(
            complete(
                &external_path,
                EXTERNAL,
                before["version"].as_i64().unwrap()
            )
            .status(),
            409
        );
        let current: Value = get(&run_path, key)
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(current, external_cli(&url, &["inspect", &issue]));
        let version = current["version"].as_i64().unwrap();
        assert_eq!(version, 3);
        let execution = proxy.traffic.lock().unwrap().writes["start"][0]["execution_id"].clone();
        let act = |path: &str, who: &str| {
            if who == key {
                run_complete(path, who, version, &execution)
            } else {
                complete(path, who, version)
            }
        };
        let ((winner, win_key), (loser, lose_key)) = if run_wins {
            ((&run_path, key), (&external_path, EXTERNAL))
        } else {
            ((&external_path, EXTERNAL), (&run_path, key))
        };
        let done: Value = act(winner, win_key)
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(act(loser, lose_key).status(), 409);
        assert_eq!(act(winner, win_key).status(), 409);
        assert_eq!(done["state_entry_version"], 4);
        let running = cli(&url, &["show", &issue]);
        assert_eq!(running["status"], "running");
        assert_eq!(running["workflow_state"], "done");
        assert_eq!(running["run"]["launch"]["state_entry_version"], 1);
        assert_eq!(running["run"]["launch"]["workflow_state"], "implement");
        assert_eq!(running["run"]["stop_pending"], true);
        let run_route = format!("{url}/v1/runs/{run}");
        assert_eq!(get(&format!("{run_route}/launch"), key).status(), 409);
        for (operation, body) in [
            (
                "proposals",
                json!({"execution_id":execution,"request_id":Uuid::new_v4(),"task":"late proposal","blocks_parent":false}),
            ),
            (
                "handoff",
                json!({"execution_id":execution,"base_version":running["version"]}),
            ),
        ] {
            assert_eq!(
                post(&format!("{run_route}/{operation}"), key, body).status(),
                409
            );
        }
        assert_eq!(cli(&url, &["show", &issue]), running);
        fs::write(release, "exit").unwrap();
        wait_until(|| cli(&url, &["show", &issue])["run"]["stop_pending"] == false);
        let settled = cli(&url, &["show", &issue]);
        let outcome = if run_wins { "progress" } else { "stalled" };
        assert_eq!(settled["run"]["result"]["outcome"], outcome);
        assert_eq!(settled["run"]["result"]["process"]["code"], code);
        assert_eq!(settled["strikes"], i64::from(!run_wins));
        assert_eq!(settled["status"], "idle");
        assert_eq!(get(&run_path, key).status(), 403);
        assert_eq!(
            run_complete(
                &run_path,
                key,
                settled["version"].as_i64().unwrap(),
                &execution
            )
            .status(),
            403
        );
        drop(runner);
        drop(proxy);
        drop(server);
        let db = Connection::open(&f.db).unwrap();
        let author = if run_wins { run } else { "external:tracer" };
        let matching: i64 = db.query_row(
            "SELECT count(*) FROM activity WHERE kind='issue_transitioned'
             AND issue_id=? AND actor=? AND run_id IS ? AND action='complete' AND workflow_revision=2
             AND from_state='implement' AND from_entry_version=1 AND workflow_state='done' AND issue_version=4",
            params![issue, author, run_wins.then_some(run)],
            |row| row.get(0),
        ).unwrap();
        assert_eq!(matching, 1);
        let total: i64 = db.query_row(
            "SELECT count(*) FROM activity WHERE kind IN ('issue_transitioned','run_cancelled_before_start')",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(total, 1);
        drop(db);
        let (_server, url) = f.server("");
        assert_eq!(cli(&url, &["show", &issue]), settled);
        let report = json!({"process":settled["run"]["result"]["process"], "usage":null});
        let replay: Value = post(
            &format!("{url}/v1/runs/{run}/finish"),
            key,
            json!({"execution_id":execution,"report":report}),
        )
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
        assert_eq!(replay, settled["run"]["result"]);
    }
}

#[test]
fn failed_cancellation_event_restores_the_claim_and_original_state_entry() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    let issue = create(&url);
    let (_stream, a) = assignment(&url);
    let original = cli(&url, &["show", &issue]);
    drop(server);
    fail_activity(&f.db, "run_cancelled_before_start");
    let (server, url) = f.server("");
    let path = format!("{url}/v1/issues/{issue}/workflow");
    assert_eq!(complete(&path, EXTERNAL, 2).status(), 500);
    assert_eq!(cli(&url, &["show", &issue]), original);
    let (_replay_stream, replay) = assignment(&url);
    assert!(a == replay, "original claim was not redelivered");
    drop(server);
    let db = Connection::open(&f.db).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM activity WHERE kind IN
        ('issue_transitioned','run_cancelled_before_start')",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    db.execute_batch("DROP TRIGGER injected_failure").unwrap();
    drop(db);
    let (_server, url) = f.server("");
    let (_stream, restored) = assignment(&url);
    assert!(restored == a);
    let run = a["run_id"].as_str().unwrap();
    assert_eq!(
        post(
            &format!("{url}/v1/runs/{run}/start"),
            a["run_key"].as_str().unwrap(),
            json!({"execution_id":Uuid::new_v4()})
        )
        .status(),
        204
    );
}

#[test]
fn workflow_routes_enforce_credential_domains_and_derive_the_actor_on_commit() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let issue = create(&url);
    let (_stream, a) = assignment(&url);
    let run = a["run_id"].as_str().unwrap();
    let key = a["run_key"].as_str().unwrap();
    let issue_path = format!("{url}/v1/issues/{issue}");
    let external = format!("{issue_path}/workflow");
    let attempt = format!("{url}/v1/runs/{run}");
    let run_path = format!("{attempt}/workflow");
    let start = json!({"execution_id":Uuid::new_v4()});
    assert_eq!(
        post(&format!("{attempt}/start"), key, start.clone()).status(),
        204
    );
    let version = external_cli(&url, &["inspect", &issue])["version"]
        .as_i64()
        .unwrap();
    for wrong in [USER, RUNNER, key] {
        assert_eq!(get(&external, wrong).status(), 403);
        assert_eq!(complete(&external, wrong, version).status(), 403);
    }
    for wrong in [USER, RUNNER, EXTERNAL] {
        assert_eq!(get(&run_path, wrong).status(), 403);
        assert_eq!(
            run_complete(&run_path, wrong, version, &start["execution_id"]).status(),
            403
        );
    }
    let other = format!("{url}/v1/runs/{}/workflow", Uuid::new_v4());
    assert_eq!(
        run_complete(&other, key, version, &start["execution_id"]).status(),
        403
    );
    assert_eq!(get(&issue_path, EXTERNAL).status(), 403);
    assert_eq!(
        post(
            &format!("{url}/v1/issues"),
            EXTERNAL,
            json!({"task":"denied","request_id":Uuid::new_v4()})
        )
        .status(),
        403
    );
    assert_eq!(
        get(&format!("{url}/v1/runner/holds"), EXTERNAL).status(),
        403
    );
    assert_eq!(
        http()
            .post(format!("{url}/v1/assignments"))
            .bearer_auth(EXTERNAL)
            .json(&shunt::runner_declaration::Declaration::local_command())
            .send()
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        post(&format!("{attempt}/start"), EXTERNAL, start.clone()).status(),
        403
    );
    assert_eq!(get(&format!("{attempt}/launch"), EXTERNAL).status(), 403);
    assert_eq!(
        post(
            &format!("{external}/complete"),
            EXTERNAL,
            json!({"base_version":version})
        )
        .status(),
        422
    );
    assert_eq!(
        post(
            &format!("{run_path}/complete"),
            key,
            json!({"execution_id":start["execution_id"],"report":{"base_version":version}})
        )
        .status(),
        422
    );
    assert_eq!(
        post(
            &format!("{external}/complete"),
            EXTERNAL,
            json!({"workflow_revision":2,"base_version":version,"run_id":run})
        )
        .status(),
        422
    );
    assert_eq!(
        post(
            &format!("{run_path}/complete"),
            key,
            json!({"execution_id":start["execution_id"],"report":{"workflow_revision":2,"base_version":version,"issue_id":Uuid::new_v4()}})
        )
        .status(),
        422
    );
    assert_eq!(cli(&url, &["show", &issue])["version"], version);
}

#[test]
fn simultaneous_run_and_external_writes_commit_one_entry_at_the_observed_version() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    let issue = create(&url);
    let (_stream, a) = assignment(&url);
    let run = a["run_id"].as_str().unwrap();
    let execution = json!(Uuid::new_v4());
    let key = a["run_key"].as_str().unwrap();
    let run_path = format!("{url}/v1/runs/{run}");
    assert_eq!(
        post(
            &format!("{run_path}/start"),
            key,
            json!({"execution_id":execution})
        )
        .status(),
        204
    );
    let barrier = std::sync::Barrier::new(2);
    let outcomes = thread::scope(|scope| {
        let run_write = scope.spawn(|| {
            barrier.wait();
            run_complete(&format!("{run_path}/workflow"), key, 3, &execution)
                .status()
                .as_u16()
        });
        barrier.wait();
        let external = complete(&format!("{url}/v1/issues/{issue}/workflow"), EXTERNAL, 3)
            .status()
            .as_u16();
        (run_write.join().unwrap(), external)
    });
    assert!(matches!(outcomes, (200, 409) | (409, 200)));
    let done = external_cli(&url, &["inspect", &issue]);
    assert_eq!(
        (
            done["version"].as_i64(),
            done["state_entry_version"].as_i64()
        ),
        (Some(4), Some(4))
    );
    drop(server);
    let db = Connection::open(&f.db).unwrap();
    let (author, run_id): (String, Option<String>) = db
        .query_row(
            "SELECT actor,run_id FROM activity
        WHERE kind='issue_transitioned' AND issue_id=? AND issue_version=4",
            [&issue],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    if outcomes.0 == 200 {
        assert_eq!((author.as_str(), run_id.as_deref()), (run, Some(run)));
    } else {
        assert_eq!((author.as_str(), run_id), ("external:tracer", None));
    }
}

#[test]
fn issue_completed_before_assignment_stays_idle_and_is_skipped_by_dispatch() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    let done = create(&url);
    external_cli(
        &url,
        &[
            "take",
            &done,
            "complete",
            "--base-version",
            "1",
            "--workflow-revision",
            "2",
        ],
    );
    let waiting = create(&url);
    let (_stream, a) = assignment(&url);
    assert_eq!(cli(&url, &["show", &waiting])["run"]["id"], a["run_id"]);
    let view = cli(&url, &["show", &done]);
    assert_eq!(view["status"], "idle");
    assert!(view["run"].is_null());
    drop(server);
    fs::rename(&f.repo, f.root.path().join("missing-repo")).unwrap();
    let (_server, url) = f.server("");
    assert_eq!(cli(&url, &["show", &done]), view);
}

#[test]
fn failed_run_transition_cannot_earn_progress_at_finish() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    let issue = create(&url);
    let (_stream, a) = assignment(&url);
    let run = a["run_id"].as_str().unwrap();
    let execution = json!(Uuid::new_v4());
    let key = a["run_key"].as_str().unwrap();
    let route = format!("/v1/runs/{run}");
    assert_eq!(
        post(
            &format!("{url}{route}/start"),
            key,
            json!({"execution_id":execution})
        )
        .status(),
        204
    );
    drop(server);
    fail_activity(&f.db, "issue_transitioned");
    let (_server, url) = f.server("");
    let path = format!("{url}{route}/workflow");
    assert_eq!(run_complete(&path, key, 3, &execution).status(), 500);
    let view = external_cli(&url, &["inspect", &issue]);
    assert_eq!(view["version"], 3);
    assert_eq!(view["workflow_state"], "implement");
    let report = json!({"process":{"status":"exited","code":0,"revision":f.revision},"usage":null});
    let receipt: Value = post(
        &format!("{url}{route}/finish"),
        key,
        json!({"execution_id":execution,"report":report}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    assert_eq!(receipt["outcome"], "stalled");
    assert_eq!(cli(&url, &["show", &issue])["strikes"], 1);
}
