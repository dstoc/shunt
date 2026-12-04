use super::declarations::{agent_history, claim_fixture, install_routing_policy, launch_fixture};
use super::*;

const DEFINITION: &str = r#"{"revision": 13, "initial": "intake", "states": {"intake": "external_wait", "build": "work", "shipped": "terminal"}, "actions": [{"id": "activate", "from": "intake", "to": "build", "actors": ["external:tracer"]}, {"id": "complete", "from": "build", "to": "shipped", "actors": ["run"]}]}"#;

fn workflow(url: &str, args: &[&str]) -> std::process::Output {
    command()
        .env("SHUNT_EXTERNAL_KEY", EXTERNAL)
        .args(["--server", url, "workflow"])
        .args(args)
        .output()
        .unwrap()
}

pub(super) fn installed(f: &Fixture) -> (Process, String) {
    let file = f.root.path().join("definition.json");
    fs::write(&file, DEFINITION).unwrap();
    f.server_with_workflow("", "127.0.0.1:0", Some(&file))
}

pub(super) fn imported(url: &str, task: &str) -> String {
    cli(
        url,
        &["create", "--task", task, "--workflow-revision", "13"],
    )["issue_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn backup(action: &str, paths: &[&Path]) {
    let output = command()
        .args(["backup", action])
        .args(paths)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn only_explicit_activation_routes_the_pinned_entry_and_survives_restore() {
    let mut f = Fixture::new();
    let (mut server, url) = installed(&f);
    let issue = imported(&url, "wait for assessment");
    let dependent = cli(
        &url,
        &[
            "create",
            "--task",
            "after completion",
            "--blocked-by",
            &issue,
        ],
    );
    let dependent = dependent["issue_id"].as_str().unwrap();
    let before = cli(&url, &["show", dependent]);
    let runner = run_runner(&url, "cat >/dev/null", &[]);
    // A younger, eligible issue traverses the runner while the older wait is skipped.
    let control = cli(&url, &["create", "--task", "prove runner capacity"]);
    let control = control["issue_id"].as_str().unwrap();
    wait_until(|| {
        let issue = cli(&url, &["show", control]);
        issue["run"]["stop_pending"] == false && issue["run"]["phase"] == "settled"
    });
    let initial = cli(&url, &["show", &issue]);
    assert_eq!(initial["status"], "external_wait");
    assert!(initial["run"].is_null());
    let route = format!("{url}/v1/issues/{issue}/activity");
    let mut stream = activity::stream(&format!(
        "{route}?state=intake&snapshot=true&kind=log_appended"
    ));
    let snapshot = frame(&mut stream);
    assert_eq!(snapshot["issue"]["available_actions"], json!(["activate"]));
    let base = snapshot["issue"]["version"].as_i64().unwrap();
    let barrier = std::sync::Barrier::new(2);
    let results = thread::scope(|scope| {
        let call = || {
            barrier.wait();
            workflow(
                &url,
                &[
                    "take",
                    &issue,
                    "activate",
                    "--base-version",
                    &base.to_string(),
                ],
            )
        };
        let first = scope.spawn(call);
        [call(), first.join().unwrap()]
    });
    assert_eq!(results.iter().filter(|r| r.status.success()).count(), 1);
    let rejected = results.iter().find(|r| !r.status.success()).unwrap();
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("HTTP 409"));
    let response: Value =
        serde_json::from_slice(&results.iter().find(|r| r.status.success()).unwrap().stdout)
            .unwrap();
    assert_eq!(response["available_actions"], json!([]));
    let exit = frame(&mut stream);
    assert_eq!(exit["type"], "tail");
    let change = &exit["event"];
    assert_eq!(change["membership"], "exited");
    assert_eq!(change["actor"], "external:tracer");
    assert_eq!(change["action"], "activate");
    assert_eq!(change["from_entry_version"], 1);
    assert_eq!(change["issue_version"], base + 1);
    assert!(change["run_id"].is_null());
    drop(stream);
    let mut replay = activity::stream(&format!(
        "{route}?state=build&kind=run_finished&after={}",
        snapshot["high_water"]
    ));
    assert_eq!(frame(&mut replay)["type"], "opened");
    let entered = frame(&mut replay);
    assert_eq!(entered["type"], "replay");
    assert_eq!(entered["event"]["membership"], "entered");
    assert_eq!(entered["event"]["sequence"], change["sequence"]);
    drop(replay);
    wait_until(|| {
        let run = cli(&url, &["show", &issue])["run"].clone();
        run["phase"] == "settled" && run["stop_pending"] == false
    });
    let settled = cli(&url, &["show", &issue]);
    assert_eq!(settled["run"]["launch"]["workflow_state"], "build");
    assert_eq!(settled["run"]["launch"]["workflow_revision"], 13);
    assert_eq!(settled["run"]["launch"]["state_entry_version"], base + 1);
    assert_eq!(settled["run"]["result"]["outcome"], "stalled");
    assert_eq!(cli(&url, &["show", dependent]), before);
    drop(runner);
    rustix::process::kill_process(
        rustix::process::Pid::from_child(&server.0),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(server.wait_for_exit().success());
    let dir = f.root.path().join("bundle");
    let restored = f.root.path().join("restored");
    backup("create", &[&f.db, &dir]);
    backup("verify", &[&dir]);
    backup("restore", &[&dir, &restored]);
    f.db = restored.join("shunt.sqlite");
    let (_server, url) = f.server("");
    assert_eq!(cli(&url, &["show", &issue]), settled);
    let fresh = imported(&url, "use restored revision");
    assert_eq!(cli(&url, &["show", &fresh])["workflow_state"], "intake");
}

#[test]
fn only_an_admitted_run_completes_imported_work_and_releases_its_dependents() {
    let f = Fixture::new();
    let (server, url) = installed(&f);
    let issue = imported(&url, "wait");
    let dep = cli(
        &url,
        &["create", "--task", "dependent", "--blocked-by", &issue],
    );
    let dep = dep["issue_id"].as_str().unwrap();
    let path = format!("{url}/v1/issues/{issue}/workflow");
    let base = cli(&url, &["show", &issue])["version"].as_i64().unwrap();
    let post = |path: &str, key: &str, body: Value| {
        http()
            .post(path)
            .bearer_auth(key)
            .json(&body)
            .send()
            .unwrap()
    };
    for key in [USER, RUNNER] {
        assert_eq!(
            post(
                &format!("{path}/activate"),
                key,
                json!({"base_version":base})
            )
            .status(),
            403
        );
    }
    assert_eq!(
        post(
            &format!("{path}/activate"),
            EXTERNAL,
            json!({"base_version":base-1})
        )
        .status(),
        409
    );
    assert_eq!(
        post(
            &format!("{path}/activate"),
            EXTERNAL,
            json!({"base_version":base})
        )
        .status(),
        200
    );
    let (assignment_stream, a) = assignment(&url);
    let run = a["run_id"].as_str().unwrap();
    let key = a["run_key"].as_str().unwrap();
    let owner = Uuid::new_v4();
    let run_url = format!("{url}/v1/runs/{run}");
    post(
        &format!("{run_url}/start"),
        key,
        json!({"execution_id":owner}),
    )
    .error_for_status()
    .unwrap();
    let work: Value = http()
        .get(format!("{run_url}/workflow"))
        .bearer_auth(key)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(work["available_actions"], json!(["complete"]));
    let body = json!({"base_version":work["version"]});
    assert_eq!(
        post(&format!("{path}/complete"), EXTERNAL, body.clone()).status(),
        409
    );
    let complete_url = format!("{run_url}/workflow/complete");
    let report = json!({"execution_id":owner,"report":body});
    let before = cli(&url, &["show", &issue]);
    assert_eq!(
        post(
            &complete_url,
            key,
            json!({"execution_id":Uuid::new_v4(),"report":body})
        )
        .status(),
        403
    );
    assert_eq!(cli(&url, &["show", &issue]), before);
    let terminal: Value = post(&complete_url, key, report.clone())
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(terminal["workflow_state"], "shipped");
    assert_eq!(terminal["available_actions"], json!([]));
    drop(assignment_stream);
    drop(server);
    let (server, restarted) = f.server_at("", url.strip_prefix("http://").unwrap());
    assert_eq!(restarted, url);
    assert_eq!(post(&complete_url, key, report).status(), 409);
    let after_retry = cli(&url, &["show", &issue]);
    assert_eq!(after_retry["version"], terminal["version"]);
    assert_eq!(after_retry["workflow_state"], "shipped");
    assert_eq!(cli(&url, &["show", dep])["blockers"][0]["complete"], true);
    let receipt: Value = post(
        &format!("{run_url}/finish"),
        key,
        json!({"execution_id":owner,"report":{"process":{"status":"exited","code":7,"revision":f.revision}}}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    assert_eq!(receipt["outcome"], "progress");
    drop(server);
    let db = Connection::open(&f.db).unwrap();
    let effects:Vec<String>=db.prepare("SELECT a.action FROM activity_related r JOIN activity a USING(sequence) WHERE r.issue_id=? AND r.kind='blocker_completed'").unwrap().query_map([dep],|r|r.get(0)).unwrap().collect::<Result<_,_>>().unwrap();
    assert_eq!(effects, ["complete"]);
}

#[test]
fn imported_work_resumes_after_rejection_and_preserves_history_through_restore() {
    use super::blockers::{issue_activity, set};
    use super::quarantine::{post, run_cli, stop};
    use reqwest::Method;
    let mut f = Fixture::new();
    let (mut server, url) = installed(&f);
    let parent = imported(&url, "activated parent");
    let wait = imported(&url, "waiting for assessment");
    assert!(
        workflow(&url, &["take", &parent, "activate", "--base-version", "1"])
            .status
            .success()
    );
    let (_a_stream, a) = assignment(&url);
    let run = a["run_id"].as_str().unwrap();
    let key = a["run_key"].as_str().unwrap();
    let owner = Uuid::new_v4().to_string();
    let route = format!("{url}/v1/runs/{run}");
    post(
        &format!("{route}/start"),
        key,
        json!({"execution_id":owner}),
    )
    .error_for_status()
    .unwrap();
    let created = run_cli(
        &url,
        key,
        &[
            "propose",
            run,
            "--execution-id",
            &owner,
            "--task",
            "proposed",
            "--blocks-parent",
        ],
    );
    let child = created["issue_id"].as_str().unwrap();
    assert!(set(&url, Method::PUT, &wait, child, USER).is_success());
    assert_eq!(cli(&url, &["show", &wait])["status"], "blocked");
    let base = run_cli(&url, key, &["inspect", run])["version"].to_string();
    let confirmed = run_cli(
        &url,
        key,
        &[
            "handoff",
            run,
            "--execution-id",
            &owner,
            "--base-version",
            &base,
        ],
    );
    let ver = cli(&url, &["show", child])["version"].to_string();
    let reject = command()
        .env("SHUNT_USER_KEY", USER)
        .args([
            "--server",
            &url,
            "issue",
            "reject",
            child,
            "--base-version",
            &ver,
        ])
        .output()
        .unwrap();
    assert!(reject.status.success());
    let rejected = cli(&url, &["show", child]);
    assert_eq!(rejected["status"], "rejected");
    assert_eq!(rejected["workflow_revision"], 2);
    assert!(rejected["workflow_state"].is_null());
    let waiting = cli(&url, &["show", &wait]);
    assert_eq!(waiting["status"], "external_wait");
    assert_eq!(waiting["state_entry_version"], 1);
    assert!(waiting["run"].is_null());
    let last = issue_activity(&url, &wait, 0).pop().unwrap();
    assert_eq!(last["kind"], "blocker_resolution_changed");
    assert_eq!(last["workflow_state"], "intake");
    post(
        &format!("{route}/finish"),
        key,
        json!({"execution_id":owner,"report":{"process":{"status":"exited","code":7,"revision":f.revision}}}),
    )
    .error_for_status()
    .unwrap();
    stop(&url, run, &owner);
    let history = cli(&url, &["show", &parent, "--run", run]);
    assert_eq!(history["run"]["handoff"], confirmed);
    assert_eq!(history["run"]["result"]["outcome"], "progress");
    assert_eq!(history["run"]["launch"]["workflow_revision"], 13);
    let (_next_stream, next) = assignment(&url);
    assert!(set(&url, Method::PUT, &parent, &wait, USER).is_success());
    assert_eq!(
        post(
            &format!("{url}/v1/runs/{}/start", next["run_id"].as_str().unwrap()),
            next["run_key"].as_str().unwrap(),
            json!({"execution_id":Uuid::new_v4()})
        )
        .status(),
        403
    );
    let fenced = cli(&url, &["show", &parent]);
    assert_eq!(fenced["run"]["recovery"], "blocked_before_start");
    assert_eq!(fenced["run"]["launch"]["workflow_state"], "build");
    assert_eq!(
        fenced["state_entry_version"],
        history["run"]["launch"]["state_entry_version"]
    );
    rustix::process::kill_process(
        rustix::process::Pid::from_child(&server.0),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(server.wait_for_exit().success());
    let bundle = f.root.path().join("bundle");
    let restored = f.root.path().join("restored");
    backup("create", &[&f.db, &bundle]);
    backup("verify", &[&bundle]);
    backup("restore", &[&bundle, &restored]);
    f.db = restored.join("shunt.sqlite");
    let (_server, url) = f.server("");
    assert_eq!(cli(&url, &["show", child]), rejected);
    assert_eq!(cli(&url, &["show", &parent, "--run", run]), history);
    assert_eq!(cli(&url, &["show", &parent])["run"], fenced["run"]);
    assert!(set(&url, Method::DELETE, &parent, &wait, USER).is_success());
    let manifest: Value =
        serde_json::from_slice(&fs::read(restored.join("restore-manifest.json")).unwrap()).unwrap();
    let restore_id = manifest["restore"]["restore_id"].as_str().unwrap();
    assert!(
        command()
            .env("SHUNT_USER_KEY", USER)
            .args([
                "--server",
                &url,
                "restore",
                "activate",
                restore_id,
                "--original-fenced"
            ])
            .status()
            .unwrap()
            .success()
    );
    let (_fresh_stream, fresh) = assignment(&url);
    let key = fresh["run_key"].as_str().unwrap();
    let route = format!("{url}/v1/runs/{}", fresh["run_id"].as_str().unwrap());
    let fresh_owner = Uuid::new_v4();
    post(
        &format!("{route}/start"),
        key,
        json!({"execution_id":fresh_owner}),
    )
    .error_for_status()
    .unwrap();
    let base = cli(&url, &["show", &parent])["version"].clone();
    let terminal: Value = post(
        &format!("{route}/workflow/complete"),
        key,
        json!({"execution_id":fresh_owner,"report":{"base_version":base}}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    assert_eq!(terminal["workflow_state"], "shipped");
}

fn refused_start(f: &Fixture, listen: &str, definition: &Path) -> String {
    let mut failed = Process(
        command()
            .env("SHUNT_SERVER_SEED", SEED)
            .env("SHUNT_USER_KEY", USER)
            .env("SHUNT_RUNNER_KEY", RUNNER)
            .env("SHUNT_EXTERNAL_KEY", EXTERNAL)
            .args([
                "serve",
                "--listen",
                listen,
                "--revision",
                "main",
                "--repository",
            ])
            .arg(&f.repo)
            .arg("--database")
            .arg(&f.db)
            .arg("--workflow-definition")
            .arg(definition)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    assert!(!failed.wait_for_exit().success());
    assert!(
        std::io::read_to_string(failed.0.stdout.take().unwrap())
            .unwrap()
            .is_empty()
    );
    std::io::read_to_string(failed.0.stderr.take().unwrap()).unwrap()
}

#[test]
fn rejected_startup_cannot_begin_recovery_or_replace_a_pinned_definition() {
    let f = Fixture::new();
    let (mut server, url) = installed(&f);
    install_routing_policy(
        &url,
        r#"package shunt.routing
        destination := {"kind":"agent"} if input.state.id != "intake"
        destination := {"kind":"external_actor","actor":"tracer"} if input.state.id == "intake"
    "#,
    );
    let observe = |url: &str, issue: &str| -> (String, String) {
        let mut observed = Value::Null;
        wait_until(|| {
            let response = workflow(url, &["inspect", issue]);
            assert!(response.status.success());
            observed = serde_json::from_slice(&response.stdout).unwrap();
            observed["route_decision"].is_string()
        });
        (
            observed["workflow_revision"].to_string(),
            observed["route_decision"].as_str().unwrap().to_owned(),
        )
    };
    let take = |url: &str, id: &str, action: &str, base: &str, revision: &str, route: &str| {
        workflow(
            url,
            &[
                "take",
                id,
                action,
                "--base-version",
                base,
                "--workflow-revision",
                revision,
                "--route-decision",
                route,
            ],
        )
    };
    let id = imported(&url, "retained entry");
    let (revision, route) = observe(&url, &id);
    let activated = take(&url, &id, "activate", "1", &revision, &route);
    assert!(
        activated.status.success(),
        "{}",
        String::from_utf8_lossy(&activated.stderr)
    );
    let (_availability, registered) = launch_fixture(&url);
    let run = registered["run_id"].as_str().unwrap();
    let execution = Uuid::new_v4();
    let key = registered["run_key"].as_str().unwrap();
    super::quarantine::post(
        &format!("{url}/v1/runs/{run}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    let claim = claim_fixture(&url, run, key, execution);
    let launch = |url: &str| -> Value {
        http()
            .get(format!("{url}/v1/runs/{run}/launch"))
            .query(&[("execution_id", execution)])
            .bearer_auth(key)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    let view = cli(&url, &["show", &id]);
    assert_eq!(view["claim"]["id"], claim);
    let frozen = launch(&url);
    let history = agent_history(&url, run);
    for action in ["activate", "complete"] {
        let rejected = take(
            &url,
            &id,
            action,
            &view["version"].to_string(),
            &revision,
            &route,
        );
        assert!(!rejected.status.success());
        assert!(String::from_utf8_lossy(&rejected.stderr).contains("HTTP 409"));
    }
    assert_eq!(cli(&url, &["show", &id]), view);
    rustix::process::kill_process(
        rustix::process::Pid::from_child(&server.0),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(server.wait_for_exit().success());
    let deadline = || {
        Connection::open(&f.db)
            .unwrap()
            .query_row(
                "SELECT reconcile_deadline FROM runs WHERE id=?",
                [run],
                |r| r.get::<_, Option<i64>>(0),
            )
            .unwrap()
    };
    assert_eq!(deadline(), None);
    let definition = f.root.path().join("definition.json");
    for invalid in [
        DEFINITION.replace("external:tracer", "other"),
        DEFINITION.replace("13", "2"),
        DEFINITION.replace("build", "intake"),
        DEFINITION.replace("build", "two words"),
        DEFINITION.replace("\"to\": \"build\"", "\"to\": \"missing\""),
        " ".repeat(8193),
        DEFINITION.replace("build", "revised"),
    ] {
        fs::write(&definition, invalid).unwrap();
        refused_start(&f, "127.0.0.1:0", &definition);
        assert_eq!(deadline(), None, "failed startup changed the active run");
    }
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let listen = occupied.local_addr().unwrap().to_string();
    let next_definition = DEFINITION.replace("13", "14").replace("build", "revised");
    fs::write(&definition, &next_definition).unwrap();
    let before = fs::read(&f.db).unwrap();
    assert!(refused_start(&f, &listen, &definition).contains("bind Shunt server"));
    let installed: i64 = Connection::open(&f.db)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM workflow_states WHERE revision=14",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!((installed, deadline()), (0, None));
    assert!(
        fs::read(&f.db).unwrap() == before,
        "failed bind changed database bytes"
    );
    drop(occupied);
    let (mut restarted, url) = f.server_at("", &listen);
    assert_eq!(launch(&url), frozen);
    assert_eq!(agent_history(&url, run), history);
    assert_eq!(cli(&url, &["show", &id])["workflow_state"], "build");
    rustix::process::kill_process(
        rustix::process::Pid::from_child(&restarted.0),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(restarted.wait_for_exit().success());
    let (_server, url) = f.server_with_workflow("", &listen, Some(&definition));
    assert_eq!(launch(&url), frozen);
    assert_eq!(agent_history(&url, run), history);
    let fresh = cli(
        &url,
        &[
            "create",
            "--task",
            "new revision",
            "--workflow-revision",
            "14",
        ],
    );
    let fresh = fresh["issue_id"].as_str().unwrap();
    let (revision, route) = observe(&url, fresh);
    let changed = take(&url, fresh, "activate", "1", &revision, &route);
    assert!(changed.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&changed.stdout).unwrap()["workflow_state"],
        "revised"
    );
}

#[test]
fn activation_commits_only_explicit_exact_evidence_and_restores_the_pin() {
    for kind in ["file", "folder"] {
        let mut f = Fixture::new();
        let definition = f.root.path().join("evidence.json");
        let mut spec: Value = serde_json::from_str(DEFINITION).unwrap();
        spec["actions"][0]["evidence"] = json!({"kind":kind,"name":"assessment"});
        fs::write(&definition, spec.to_string()).unwrap();
        let (server, url) = f.server_with_workflow("", "127.0.0.1:0", Some(&definition));
        let issue = imported(&url, "assess");
        let other = imported(&url, "other");
        let publish = |id: &str, base: i64, name: &str, kind: &str| {
            let query = [
                ("name", name.to_string()),
                ("base_version", base.to_string()),
                ("request_id", Uuid::new_v4().to_string()),
            ];
            let digest = hex::encode(ring::digest::digest(&ring::digest::SHA256, b"a"));
            let request = if kind == "file" {
                http()
                    .post(format!("{url}/v1/issues/{id}/artifacts"))
                    .query(&[("sha256", &digest)])
                    .body("a")
            } else {
                http().post(format!("{url}/v1/issues/{id}/folders")).json(&json!({"files":[{"entry":{"path":"a","bytes":1,"sha256":digest},"content_base64":"YQ=="}]}))
            };
            let receipt: Value = request
                .bearer_auth(USER)
                .query(&query)
                .send()
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .unwrap();
            receipt["version_id"].as_str().unwrap().to_owned()
        };
        let old = publish(&issue, 1, "assessment", kind);
        let fresh = publish(&issue, 2, "assessment", kind);
        let wrong_name = publish(&issue, 3, "other", kind);
        let wrong_kind = publish(
            &issue,
            4,
            "assessment",
            if kind == "file" { "folder" } else { "file" },
        );
        let foreign = publish(&other, 1, "assessment", kind);
        let before = cli(&url, &["show", &issue]);
        assert_eq!(before["version"], 5);
        assert_eq!(before["workflow_state"], "intake");
        let take = |url: &str, key: &str, body: Value| {
            http()
                .post(format!("{url}/v1/issues/{issue}/workflow/activate"))
                .bearer_auth(key)
                .json(&body)
                .send()
                .unwrap()
                .status()
        };
        assert_eq!(take(&url, EXTERNAL, json!({"base_version":5})), 409);
        for v in [&wrong_name, &wrong_kind, &foreign] {
            assert_eq!(
                take(
                    &url,
                    EXTERNAL,
                    json!({"base_version":5,"evidence_version":v})
                ),
                409
            );
        }
        assert_eq!(
            take(
                &url,
                EXTERNAL,
                json!({"base_version":2,"evidence_version":old})
            ),
            409
        );
        assert_eq!(
            take(&url, USER, json!({"base_version":5,"evidence_version":old})),
            403
        );
        assert_eq!(cli(&url, &["show", &issue]), before);
        drop(server);
        let db = Connection::open(&f.db).unwrap();
        db.execute_batch("CREATE TRIGGER fail_pin BEFORE INSERT ON transition_evidence BEGIN SELECT RAISE(ABORT,'fixture'); END").unwrap();
        drop(db);
        let (server, url) = f.server("");
        assert_eq!(
            take(
                &url,
                EXTERNAL,
                json!({"base_version":5,"evidence_version":old})
            ),
            500
        );
        assert_eq!(cli(&url, &["show", &issue]), before);
        drop(server);
        let db = Connection::open(&f.db).unwrap();
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM activity WHERE action='activate'",
                [],
                |r| r.get::<_, u32>(0)
            )
            .unwrap(),
            0
        );
        db.execute_batch("DROP TRIGGER fail_pin").unwrap();
        drop(db);
        let (server, url) = f.server("");
        let selected = if kind == "file" { &old } else { &fresh };
        assert!(
            workflow(
                &url,
                &[
                    "take",
                    &issue,
                    "activate",
                    "--base-version",
                    "5",
                    "--evidence-version",
                    selected
                ]
            )
            .status
            .success()
        );
        let expected = json!({"action":"activate","actor":"external:tracer","kind":kind,"name":"assessment","version_id":selected,"workflow_revision":13,"issue_version":6,"from_entry_version":1});
        assert_eq!(
            cli(&url, &["show", &issue])["transition_evidence"],
            expected
        );
        let mut server = server;
        rustix::process::kill_process(
            rustix::process::Pid::from_child(&server.0),
            rustix::process::Signal::TERM,
        )
        .unwrap();
        assert!(server.wait_for_exit().success());
        let bundle = f.root.path().join("bundle");
        let restore = f.root.path().join("restored");
        backup("create", &[&f.db, &bundle]);
        backup("verify", &[&bundle]);
        backup("restore", &[&bundle, &restore]);
        f.db = restore.join("shunt.sqlite");
        let (_server, url) = f.server("");
        let restored = cli(&url, &["show", &issue]);
        assert_eq!(restored["transition_evidence"], expected);
        let hold = command()
            .env("SHUNT_USER_KEY", USER)
            .args(["--server", &url, "restore", "status"])
            .output()
            .unwrap();
        assert!(serde_json::from_slice::<Value>(&hold.stdout).unwrap()["restore_id"].is_string());
    }
}

#[test]
fn configured_submit_and_evidenced_accept_share_the_pinned_workflow() {
    let f = Fixture::new();
    let path = f.root.path().join("check.json");
    fs::write(
        &path,
        r#"{
        "revision":13,"initial":"build",
        "states":{"build":"work","check":"external_wait","accepted":"terminal"},
        "actions":[
            {"id":"submit","from":"build","to":"check","actors":["run"]},
            {"id":"accept","from":"check","to":"accepted","actors":["external:tracer"],
             "evidence":{"kind":"file","name":"proof"}}
        ]
    }"#,
    )
    .unwrap();
    let (_server, url) = f.server_with_workflow("", "127.0.0.1:0", Some(&path));
    let issue = imported(&url, "ordinary decision");
    let (mut stream, assignment) = assignment(&url);
    let run = assignment["run_id"].as_str().unwrap();
    let key = assignment["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    let route = format!("{url}/v1/runs/{run}");
    let post = |route: &str, key: &str, body: Value| {
        http()
            .post(route)
            .bearer_auth(key)
            .json(&body)
            .send()
            .unwrap()
    };
    let queued = imported(&url, "eligible next issue");
    assert_eq!(
        post(
            &format!("{route}/start"),
            key,
            json!({"execution_id":execution})
        )
        .status(),
        204
    );
    let run_view: Value = http()
        .get(format!("{route}/workflow"))
        .bearer_auth(key)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(run_view["available_actions"], json!(["submit"]));
    let base = run_view["version"].as_i64().unwrap();
    let issue_action = |name: &str| format!("{url}/v1/issues/{issue}/workflow/{name}");
    assert_eq!(
        post(
            &issue_action("submit"),
            EXTERNAL,
            json!({"base_version":base})
        )
        .status(),
        409
    );
    assert_eq!(
        post(
            &format!("{route}/workflow/complete"),
            key,
            json!({"execution_id":execution,"report":{"base_version":base}})
        )
        .status(),
        409
    );
    let submit = command()
        .env("SHUNT_RUN_KEY", key)
        .args([
            "--server",
            &url,
            "run",
            "take",
            run,
            "submit",
            "--execution-id",
            &execution.to_string(),
            "--base-version",
            &base.to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        submit.status.success(),
        "{}",
        String::from_utf8_lossy(&submit.stderr)
    );
    let run_view: Value = serde_json::from_slice(&submit.stdout).unwrap();
    assert_eq!(run_view["workflow_state"], "check");
    assert_eq!(run_view["available_actions"], json!([]));
    let mut changes = activity::stream(&format!("{url}/v1/issues/{issue}/activity?snapshot=true"));
    assert_eq!(
        frame(&mut changes)["issue"]["available_actions"],
        json!(["accept"])
    );
    drop(changes);
    let exit_entry = run_view["state_entry_version"].as_i64().unwrap();
    assert_eq!(
        post(
            &format!("{route}/workflow/accept"),
            key,
            json!({"execution_id":execution,"report":{"base_version":exit_entry}})
        )
        .status(),
        409
    );
    let report = json!({"execution_id":execution,"report":{"process":{"status":"exited","code":0,"revision":"fixture"}}});
    let finish = || {
        post(&format!("{route}/finish"), key, report.clone())
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap()
    };
    let receipt = finish();
    assert_eq!(receipt["outcome"], "progress");
    assert_eq!(finish(), receipt);
    let current = cli(&url, &["show", &issue]);
    assert_eq!(current["status"], "external_wait");
    assert_eq!(current["run"]["stop_pending"], true);
    let version = current["version"].as_i64().unwrap();
    let digest = hex::encode(ring::digest::digest(&ring::digest::SHA256, b"evidence"));
    let proof: Value = http()
        .post(format!("{url}/v1/issues/{issue}/artifacts"))
        .bearer_auth(USER)
        .query(&[
            ("name", "proof".to_owned()),
            ("base_version", version.to_string()),
            ("request_id", Uuid::new_v4().to_string()),
            ("sha256", digest),
        ])
        .body("evidence")
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let evidence = proof["version_id"].as_str().unwrap();
    assert_eq!(
        post(
            &issue_action("accept"),
            EXTERNAL,
            json!({"base_version":version,"evidence_version":evidence})
        )
        .status(),
        409
    );
    let accept = workflow(
        &url,
        &[
            "take",
            &issue,
            "accept",
            "--base-version",
            &(version + 1).to_string(),
            "--evidence-version",
            evidence,
        ],
    );
    assert!(
        accept.status.success(),
        "{}",
        String::from_utf8_lossy(&accept.stderr)
    );
    let done = cli(&url, &["show", &issue]);
    assert_eq!(done["workflow_state"], "accepted");
    assert_eq!(done["transition_evidence"]["actor"], "external:tracer");
    assert_eq!(done["transition_evidence"]["version_id"], evidence);
    assert_eq!(
        done["transition_evidence"]["from_entry_version"],
        exit_entry
    );
    assert!(cli(&url, &["show", &queued])["run"].is_null());
    post(
        &format!("{route}/ownership"),
        RUNNER,
        json!({"execution_id":Uuid::new_v4(),"observation":"stopped"}),
    )
    .error_for_status()
    .unwrap();
    assert!(cli(&url, &["show", &queued])["run"].is_null());
    post(
        &format!("{route}/ownership"),
        RUNNER,
        json!({"execution_id":execution,"observation":"stopped"}),
    )
    .error_for_status()
    .unwrap();
    let next = frame(&mut stream);
    assert_eq!(cli(&url, &["show", &queued])["run"]["id"], next["run_id"]);
}
