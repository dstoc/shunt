use super::*;
use reqwest::blocking::Response;

fn read(url: &str, key: &str) -> Response {
    http().get(url).bearer_auth(key).send().unwrap()
}

fn write(url: &str, key: &str, body: Value) -> Response {
    http()
        .post(url)
        .bearer_auth(key)
        .json(&body)
        .send()
        .unwrap()
}

pub(super) fn stream(route: &str) -> BufReader<Response> {
    BufReader::new(read(route, EXTERNAL).error_for_status().unwrap())
}

fn checkpoint(phase: &str, through: i64) -> Value {
    json!({"type":"checkpoint","phase":phase,"through":through})
}

fn create(url: &str, task: &str) -> String {
    cli(url, &["create", "--task", task])["issue_id"]
        .as_str()
        .unwrap()
        .into()
}

fn event(
    input: &mut BufReader<Response>,
    phase: &str,
    seq: i64,
    kind: &str,
    membership: &str,
) -> Value {
    let packet = frame(input);
    assert_eq!(packet["type"], phase);
    let data = &packet["event"];
    assert_eq!(data["sequence"], seq);
    assert_eq!(data["kind"], kind);
    assert_eq!(data["membership"], membership);
    data.clone()
}

#[test]
fn scoped_subscriber_resumes_after_restart_and_completes_the_version_it_inspects() {
    let f = Fixture::new();
    let (server, url) = f.server("private launch guidance");
    let a = create(&url, "private task A");
    let route = format!("{url}/v1/issues/{a}/activity");
    let mut sub = stream(&format!("{route}?state=implement&snapshot=true"));
    let snapshot = frame(&mut sub);
    assert_eq!(snapshot["type"], "snapshot");
    assert_eq!(snapshot["issue"]["version"], 1);
    assert_eq!(snapshot["high_water"], 1);
    let (_stream, assignment) = assignment(&url);
    let assigned = event(&mut sub, "tail", 2, "run_assigned", "updated");
    assert_eq!(assigned["issue_version"], 2);
    assert_eq!(frame(&mut sub), checkpoint("tail", 2));
    drop(sub);
    let b = create(&url, "private unrelated task B");
    let run = assignment["run_id"].as_str().unwrap();
    let key = assignment["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    let run_url = format!("{url}/v1/runs/{run}");
    write(
        &format!("{run_url}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    write(
        &format!("{run_url}/logs"),
        key,
        json!({"execution_id":execution,"report":{"sequence":1,"stream":"stdout","text":"private log text","truncated":false}}),
    )
    .error_for_status()
    .unwrap();
    write(
        &format!("{url}/v1/issues/{b}/workflow/complete"),
        EXTERNAL,
        json!({"workflow_revision":2,"base_version":1}),
    )
    .error_for_status()
    .unwrap();
    for rejected in [USER, RUNNER, key] {
        assert_eq!(read(&route, rejected).status(), 403);
    }
    let stale = write(
        &format!("{url}/v1/issues/{a}/workflow/complete"),
        EXTERNAL,
        json!({"workflow_revision":2,"base_version":assigned["issue_version"]}),
    );
    assert_eq!(stale.status(), 409);
    drop(server);

    let (_server, url) = f.server("");
    let workflow = format!("{url}/v1/issues/{a}/workflow");
    let route = format!("{url}/v1/issues/{a}/activity");
    let resume = format!("{route}?snapshot=true&state=implement&after=2");
    let mut sub = stream(&resume);
    let snapshot = frame(&mut sub);
    assert_eq!(snapshot["high_water"], 6);
    assert_eq!(snapshot["issue"]["version"], 3);
    let first = event(&mut sub, "replay", 4, "run_started", "updated");
    drop(sub); // loss before acknowledging a page may redeliver the first event
    let mut sub = stream(&resume);
    assert_eq!(frame(&mut sub), snapshot);
    assert_eq!(
        event(&mut sub, "replay", 4, "run_started", "updated"),
        first
    );
    let logged = event(&mut sub, "replay", 5, "log_appended", "updated");
    assert_eq!(first["issue_version"], logged["issue_version"]);
    assert_eq!(frame(&mut sub), checkpoint("replay", 6));
    let view: Value = read(&workflow, EXTERNAL).json().unwrap();
    let result: Value = write(
        &format!("{workflow}/complete"),
        EXTERNAL,
        json!({"workflow_revision":view["workflow_revision"],"base_version":view["version"]}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    let exit = event(&mut sub, "tail", 7, "issue_transitioned", "exited");
    assert_eq!(exit["actor"], "external:tracer");
    assert!(exit["run_id"].is_null());
    assert_eq!(exit["action"], "complete");
    assert_eq!(exit["from_state"], "implement");
    assert_eq!(exit["workflow_state"], "done");
    assert_eq!(exit["issue_version"], result["version"]);
    assert_eq!(frame(&mut sub), checkpoint("tail", 7));
    for packet in [&snapshot, &assigned, &first, &logged, &exit] {
        let text = packet.to_string();
        for private in [
            b.as_str(),
            key,
            USER,
            RUNNER,
            EXTERNAL,
            SEED,
            "private task",
            "private launch",
            "private log",
        ] {
            assert!(!text.contains(private), "out-of-scope value in activity");
        }
    }
    let mut filtered = stream(&format!(
        "{route}?snapshot=true&after=0&state=implement&kind=run_assigned"
    ));
    assert_eq!(
        frame(&mut filtered),
        json!({"type":"snapshot","high_water":7,"issue":null})
    );
    event(&mut filtered, "replay", 1, "issue_created", "entered");
    event(&mut filtered, "replay", 2, "run_assigned", "updated");
    event(&mut filtered, "replay", 7, "issue_transitioned", "exited");
    assert_eq!(frame(&mut filtered), checkpoint("replay", 7));

    assert_eq!(read(&format!("{route}?after=8"), EXTERNAL).status(), 409);
    assert_eq!(read(&format!("{route}?after=-1"), EXTERNAL).status(), 422);
    assert_eq!(
        read(&format!("{route}?history_through=8"), EXTERNAL).status(),
        409
    );
    assert_eq!(read(&format!("{route}?scope=all"), EXTERNAL).status(), 400);
    assert_eq!(
        read(&format!("{route}?since=20&until=20"), EXTERNAL).status(),
        422
    );
    assert_eq!(
        read(
            &format!("{url}/v1/issues/{}/activity", Uuid::new_v4()),
            EXTERNAL
        )
        .status(),
        404
    );
}

#[test]
fn bounded_replay_checkpoints_filtered_pages_and_keeps_time_bounds_out_of_tail() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    let a = create(&url, "activity fixture");
    let b = create(&url, "unrelated fixture");
    drop(server);
    // Seed a long run of unrelated rows with equal timestamps, and one relevant
    // event at the exclusive upper bound. No sleeps or wall-clock comparisons.
    let db = Connection::open(&f.db).unwrap();
    db.execute("UPDATE activity SET timestamp=10", []).unwrap();
    for id in std::iter::repeat_n(&b, 64).chain([&a, &a]) {
        db.execute(
            "INSERT INTO activity(timestamp,kind,actor,issue_id,workflow_state)
            VALUES(20,'log_appended','fixture',?,'implement')",
            [id],
        )
        .unwrap();
    }
    db.execute("UPDATE activity SET timestamp=19 WHERE sequence=68", [])
        .unwrap();
    drop(db);
    let (_server, url) = f.server("");
    let route = format!("{url}/v1/issues/{a}/activity");
    let mut sub = stream(&format!(
        "{route}?snapshot=true&after=1&since=19&until=20&kind=log_appended"
    ));
    let opened = frame(&mut sub);
    assert_eq!(opened["high_water"], 68);
    assert_eq!(opened["issue"]["issue_id"], a);
    assert_eq!(frame(&mut sub), checkpoint("replay", 65));
    let historical = event(&mut sub, "replay", 68, "log_appended", "updated");
    assert!(historical["issue_version"].is_null());
    assert_eq!(frame(&mut sub), checkpoint("replay", 68));
    drop(sub);
    let mut sub = stream(&format!(
        "{route}?since=19&until=20&after=65&history_through=68"
    ));
    assert_eq!(frame(&mut sub)["high_water"], 68);
    assert_eq!(
        event(&mut sub, "replay", 68, "log_appended", "updated"),
        historical
    );
    assert_eq!(frame(&mut sub), checkpoint("replay", 68));
    write(
        &format!("{url}/v1/issues/{a}/workflow/complete"),
        EXTERNAL,
        json!({"workflow_revision":2,"base_version":1}),
    )
    .error_for_status()
    .unwrap();
    event(&mut sub, "tail", 69, "issue_transitioned", "updated");
    assert_eq!(frame(&mut sub), checkpoint("tail", 69));
    drop(sub);
    let mut resume = stream(&format!(
        "{route}?since=19&until=20&after=65&history_through=68"
    ));
    assert_eq!(frame(&mut resume)["high_water"], 69);
    event(&mut resume, "replay", 68, "log_appended", "updated");
    assert_eq!(frame(&mut resume), checkpoint("replay", 68));
    event(&mut resume, "replay", 69, "issue_transitioned", "updated");
    assert_eq!(frame(&mut resume), checkpoint("replay", 69));
}

fn watch_command(url: &str, id: &str, key: &str) -> Command {
    let mut command = command();
    command
        .env("SHUNT_EXTERNAL_KEY", key)
        .args(["--server", url, "workflow", "watch", id])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn watch(url: &str, id: &str, options: &[&str]) -> (Process, mpsc::Receiver<Value>) {
    let mut process = Process(
        watch_command(url, id, EXTERNAL)
            .args(options)
            .spawn()
            .unwrap(),
    );
    let stdout = process.0.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            let Ok(packet) = serde_json::from_str(&line) else {
                break;
            };
            if tx.send(packet).is_err() {
                break;
            }
        }
    });
    (process, rx)
}

#[test]
fn workflow_watch_streams_cli_frames_and_resumes_after_server_restart() {
    let f = Fixture::new();
    let (mut server, url) = f.server("");
    let issue = create(&url, "watch fixture");
    let other = create(&url, "unrelated fixture");
    let next = |frames: &mpsc::Receiver<Value>| {
        frames
            .recv_timeout(WAIT)
            .expect("workflow watch JSON frame")
    };
    for wrong in [USER, RUNNER] {
        let mut denied = Process(watch_command(&url, &issue, wrong).spawn().unwrap());
        assert!(!denied.wait_for_exit().success());
        let mut stdout = String::new();
        let mut stderr = String::new();
        use std::io::Read;
        denied
            .0
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut stdout)
            .unwrap();
        denied
            .0
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        assert!(stdout.is_empty());
        assert!(stderr.contains("HTTP 403"));
        assert!(!stderr.contains(wrong));
    }

    let (mut follower, frames) = watch(&url, &issue, &["--snapshot", "--state", "implement"]);
    let first = next(&frames);
    assert_eq!(first["type"], "snapshot");
    assert_eq!(first["issue"]["issue_id"], issue);
    assert_eq!(first["high_water"], 2);

    let complete = |url: &str, issue: &str| {
        let mut cli = command();
        let result = cli
            .env("SHUNT_EXTERNAL_KEY", EXTERNAL)
            .args([
                "--server",
                url,
                "workflow",
                "take",
                issue,
                "complete",
                "--base-version",
                "1",
                "--workflow-revision",
                "2",
            ])
            .output()
            .unwrap();
        assert!(result.status.success());
    };
    complete(&url, &other);
    let before_restart = next(&frames);
    assert_eq!(before_restart, checkpoint("tail", 3));

    rustix::process::kill_process(
        rustix::process::Pid::from_child(&server.0),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(server.wait_for_exit().success());
    assert!(follower.wait_for_exit().success());

    let (_server, url) = f.server("");
    complete(&url, &issue);
    let resume = before_restart["through"].as_i64().unwrap().to_string();
    let (_client, frames) = watch(
        &url,
        &issue,
        &[
            "--snapshot",
            "--state",
            "implement",
            "--kind",
            "run_assigned",
            "--after",
            &resume,
            "--since",
            "-2",
            "--until",
            "0",
            "--history-through",
            &resume,
        ],
    );
    assert_eq!(
        next(&frames),
        json!({"type":"snapshot","high_water":4,"issue":null})
    );
    let replay = next(&frames);
    assert_eq!(replay["type"], "replay");
    assert_eq!(replay["event"]["membership"], "exited");
    assert_eq!(replay["event"]["issue_id"], issue);
    assert_eq!(replay["event"]["sequence"], 4);
    assert_eq!(next(&frames), checkpoint("replay", 4));
    create(&url, "after resuming");
    assert_eq!(next(&frames), checkpoint("tail", 5));

    let (_client, frames) = watch(
        &url,
        &issue,
        &[
            "--after",
            "3",
            "--since",
            "-2",
            "--until",
            "0",
            "--history-through",
            "4",
        ],
    );
    assert_eq!(next(&frames), json!({"type":"opened","high_water":5}));
    assert_eq!(next(&frames), checkpoint("replay", 4));
    assert_eq!(next(&frames), checkpoint("replay", 5));
}

pub(super) fn actor_queue(url: &str, options: &[&str]) -> (Process, mpsc::Receiver<Value>) {
    watch(url, "--queue", options)
}

pub(super) fn queue_frame(frames: &mpsc::Receiver<Value>) -> Value {
    frames.recv_timeout(WAIT).expect("actor activity frame")
}

pub(super) fn stop_activity_server(mut process: Process) {
    rustix::process::kill_process(
        rustix::process::Pid::from_child(&process.0),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(process.wait_for_exit().success());
}

#[test]
fn actor_queue_replay_uses_the_definition_recorded_for_each_issue_event() {
    let f = Fixture::new();
    let definition = f.root.path().join("workflow.json");
    let install = |revision, actions| {
        fs::write(
            &definition,
            json!({
                "revision":revision, "initial":"triage",
                "states":{"triage":"external_wait","done":"terminal"},
                "actions":actions
            })
            .to_string(),
        )
        .unwrap();
        f.server_with_workflow("", "127.0.0.1:0", Some(&definition))
    };
    let (server, url) = install(
        13,
        json!([
            {"id":"accept","from":"triage","to":"done","actors":["external:tracer"]}
        ]),
    );
    let visible = cli(
        &url,
        &[
            "create",
            "--task",
            "original member",
            "--workflow-revision",
            "13",
        ],
    )["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    stop_activity_server(server);
    let (server, url) = install(14, json!([]));
    let hidden = cli(
        &url,
        &[
            "create",
            "--task",
            "originally outside queue",
            "--workflow-revision",
            "14",
            "--blocked-by",
            &visible,
        ],
    )["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    stop_activity_server(server);

    // Advance the heads directly in the fixture. The historical targets differ
    // from both current targets even though the issue identities never change.
    Connection::open(&f.db).unwrap().execute_batch(
        "BEGIN;
         INSERT INTO workflow_states SELECT revision+2,id,kind FROM workflow_states WHERE revision IN(13,14);
         INSERT INTO workflow_definitions VALUES(15,'triage','workflow-13'),(16,'triage','workflow-14');
         INSERT INTO workflow_edges SELECT 16,source,action,destination,run,external,evidence_kind,evidence_name
             FROM workflow_edges WHERE revision=13;
         UPDATE workflow_heads SET revision=revision+2 WHERE revision IN(13,14);
         COMMIT;",
    )
    .unwrap();
    // Re-read the original file to check that startup import cannot reset a head.
    let (server, url) = install(
        13,
        json!([{"id":"accept","from":"triage","to":"done","actors":["external:tracer"]}]),
    );
    let (client, frames) = actor_queue(&url, &["--snapshot", "--after", "0"]);
    let snapshot = queue_frame(&frames);
    assert_eq!(snapshot["issues"].as_array().unwrap().len(), 1);
    assert_eq!(snapshot["issues"][0]["issue_id"], hidden);
    assert_eq!(snapshot["issues"][0]["workflow_revision"], 16);
    for (sequence, membership, kind) in [
        (1, "entered", "issue_created"),
        (2, "updated", "blocking_relations_added"),
    ] {
        let packet = queue_frame(&frames);
        assert_eq!(packet["type"], "replay");
        let event = &packet["event"];
        assert_eq!(event["sequence"], sequence);
        assert_eq!(event["membership"], membership);
        assert_eq!(event["kind"], kind);
        assert_eq!(event["issue_id"], visible);
        assert_eq!(event["workflow_revision"], 13);
    }
    assert_eq!(queue_frame(&frames), checkpoint("replay", 2));
    write(
        &format!("{url}/v1/issues/{hidden}/workflow/accept"),
        EXTERNAL,
        json!({"workflow_revision":snapshot["issues"][0]["workflow_revision"],"base_version":snapshot["issues"][0]["version"]}),
    )
    .error_for_status()
    .unwrap();
    let exit = queue_frame(&frames);
    assert_eq!(exit["event"]["issue_id"], hidden);
    assert_eq!(exit["event"]["membership"], "exited");
    assert_eq!(queue_frame(&frames), checkpoint("tail", 3));
    drop(client);
    stop_activity_server(server);
    let output = command()
        .args(["backup", "create"])
        .arg(&f.db)
        .arg(f.root.path().join("heads-backup"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn actor_queue_projects_current_targets_and_resumes_without_exit_payloads() {
    let f = Fixture::new();
    let def = f.root.path().join("workflow.json");
    let target = json!({"revision":13,"initial":"queue",
        "states":{"queue":"external_wait","review":"external_wait","work":"work","done":"terminal"},
        "actions":[{"id":"screen","from":"queue","to":"review","actors":["external:tracer"]},
                   {"id":"approve","from":"review","to":"work","actors":["external:tracer"]},
                   {"id":"complete","from":"work","to":"done","actors":["run"]}]});
    fs::write(&def, target.to_string()).unwrap();
    let (server, url) = f.server_with_workflow("", "127.0.0.1:0", Some(&def));
    let create_in = |url: &str, revision: &str| {
        cli(
            url,
            &[
                "create",
                "--task",
                "queue fixture",
                "--workflow-revision",
                revision,
            ],
        )["issue_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let starter = create(&url, "starter work with external complete");
    let first = create_in(&url, "13");
    let second = create_in(&url, "13");
    stop_activity_server(server);

    let other = json!({"revision":14,"initial":"queue",
        "states":{"queue":"work","review":"external_wait","done":"terminal"},
        "actions":[{"id":"send","from":"queue","to":"review","actors":["run","external:tracer"]},
                   {"id":"approve","from":"review","to":"done","actors":["external:tracer"]}]});
    fs::write(&def, other.to_string()).unwrap();
    let (server, url) = f.server_with_workflow("", "127.0.0.1:0", Some(&def));
    let hidden = create_in(&url, "14");
    stop_activity_server(server);

    let mut another = target;
    another["revision"] = json!(15);
    fs::write(&def, another.to_string()).unwrap();
    let (server, url) = f.server_with_workflow("", "127.0.0.1:0", Some(&def));
    let third = create_in(&url, "15");
    for (id, action) in [(&starter, "complete"), (&hidden, "send")] {
        let view: Value = read(&format!("{url}/v1/issues/{id}/workflow"), EXTERNAL)
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(view["available_actions"], json!([action]));
    }
    for wrong in [USER, RUNNER, "ext_wrong"] {
        assert_eq!(
            read(&format!("{url}/v1/activity?snapshot=true"), wrong).status(),
            403
        );
    }
    assert_eq!(
        read(&format!("{url}/v1/activity?actor=external:other"), EXTERNAL).status(),
        400
    );
    assert_eq!(read(&format!("{url}/v1/issues"), EXTERNAL).status(), 403);
    let mut denied = Process(watch_command(&url, "--queue", USER).spawn().unwrap());
    assert!(!denied.wait_for_exit().success());
    use std::io::Read;
    let mut error = String::new();
    denied
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut error)
        .unwrap();
    assert!(error.contains("HTTP 403"));

    let (mut follower, frames) = actor_queue(&url, &["--snapshot"]);
    let opening = queue_frame(&frames);
    assert_eq!(opening["type"], "snapshot");
    assert_eq!(opening["high_water"], 5);
    let visible = opening["issues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|issue| issue["issue_id"].as_str().unwrap())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        visible,
        [first.as_str(), second.as_str(), third.as_str()].into()
    );
    let fourth = create_in(&url, "15");
    let entry = queue_frame(&frames);
    assert_eq!(entry["event"]["issue_id"], fourth);
    assert_eq!(entry["event"]["membership"], "entered");
    assert_eq!(queue_frame(&frames), checkpoint("tail", 6));

    // The blocked issue is outside the query. Its prerequisite still appears.
    let relation = |blocker: &str, blocked: &str| {
        let output = command()
            .env("SHUNT_USER_KEY", USER)
            .args(["--server", &url, "issue", "block", blocker, blocked])
            .output()
            .unwrap();
        assert!(output.status.success());
    };
    relation(&first, &hidden);
    let projected = queue_frame(&frames);
    assert_eq!(projected["event"]["issue_id"], first);
    assert!(!projected.to_string().contains(&hidden));
    assert_eq!(queue_frame(&frames), checkpoint("tail", 7));

    relation(&second, &first);
    let pair = [queue_frame(&frames), queue_frame(&frames)];
    assert_eq!(pair[0]["event"]["sequence"], 8);
    assert_eq!(pair[1]["event"]["sequence"], 8);
    assert_eq!(pair[0]["event"]["issue_id"], first);
    assert_eq!(pair[1]["event"]["issue_id"], second);
    assert_eq!(queue_frame(&frames), checkpoint("tail", 8));

    let transition = |action: &str, base: i64| {
        write(
            &format!("{url}/v1/issues/{first}/workflow/{action}"),
            EXTERNAL,
            json!({"workflow_revision":13,"base_version":base}),
        )
        .error_for_status()
        .unwrap();
    };
    transition("screen", 3);
    let update = queue_frame(&frames);
    assert_eq!(update["event"]["membership"], "updated");
    assert_eq!(update["event"]["workflow_state"], "review");
    assert_eq!(queue_frame(&frames), checkpoint("tail", 9));
    transition("approve", 4);
    let exit = json!({"sequence":10,"issue_id":first,"membership":"exited"});
    assert_eq!(queue_frame(&frames), json!({"type":"tail","event":exit}));
    assert_eq!(queue_frame(&frames), checkpoint("tail", 10));
    let file = f.root.path().join("fixture.txt");
    fs::write(&file, b"ordinary post-exit fixture").unwrap();
    let result = command()
        .env("SHUNT_USER_KEY", USER)
        .args([
            "--server",
            &url,
            "artifact",
            "upload",
            &first,
            "fixture",
            file.to_str().unwrap(),
            "--base-version",
            "5",
        ])
        .output()
        .unwrap();
    assert!(result.status.success());
    assert_eq!(queue_frame(&frames), checkpoint("tail", 11));

    stop_activity_server(server);
    assert!(follower.wait_for_exit().success());
    let (_server, url) = f.server("");
    let (_follower, frames) = actor_queue(&url, &["--snapshot", "--after", "8"]);
    let snapshot = queue_frame(&frames);
    assert_eq!(snapshot["high_water"], 11);
    assert!(!snapshot.to_string().contains(&first));
    assert!(!snapshot.to_string().contains(&hidden));
    assert!(!snapshot.to_string().contains(&starter));
    assert_eq!(
        queue_frame(&frames),
        json!({"type":"replay","event":update["event"]})
    );
    assert_eq!(queue_frame(&frames), json!({"type":"replay","event":exit}));
    assert_eq!(queue_frame(&frames), checkpoint("replay", 11));

    let (_history_client, history) = actor_queue(&url, &["--after", "0"]);
    assert_eq!(
        queue_frame(&history),
        json!({"type":"opened","high_water":11})
    );
    let mut replayed = Vec::new();
    for _ in 0..9 {
        let packet = queue_frame(&history);
        assert_eq!(packet["type"], "replay");
        let event = &packet["event"];
        assert_ne!(event["issue_id"], starter);
        assert_ne!(event["issue_id"], hidden);
        replayed.push(event["sequence"].as_i64().unwrap());
    }
    assert_eq!(replayed, [2, 3, 5, 6, 7, 8, 8, 9, 10]);
    assert_eq!(queue_frame(&history), checkpoint("replay", 11));

    // Exact-ID authority to leave ordinary work is unaffected. Entering a
    // targeted wait from such work produces an entry, rather than an update.
    let take = |id: &str, action: &str, base, revision| {
        write(
            &format!("{url}/v1/issues/{id}/workflow/{action}"),
            EXTERNAL,
            json!({"workflow_revision":revision,"base_version":base}),
        )
        .error_for_status()
        .unwrap();
    };
    take(&starter, "complete", 1, 2);
    assert_eq!(queue_frame(&frames), checkpoint("tail", 12));
    take(&hidden, "send", 2, 14);
    let entered = queue_frame(&frames);
    assert_eq!(entered["event"]["issue_id"], hidden);
    assert_eq!(entered["event"]["membership"], "entered");
    assert_eq!(entered["event"]["workflow_state"], "review");
    assert_eq!(queue_frame(&frames), checkpoint("tail", 13));
}

fn queue_workflow(f: &Fixture) -> PathBuf {
    let definition = f.root.path().join("target.json");
    fs::write(
        &definition,
        r#"{"revision":13,"initial":"queue",
        "states":{"queue":"external_wait","work":"work","done":"terminal"},
        "actions":[{"id":"activate","from":"queue","to":"work","actors":["external:tracer"]},
                   {"id":"complete","from":"work","to":"done","actors":["run"]}]}"#,
    )
    .unwrap();
    definition
}

#[test]
fn actor_queue_explains_how_to_replay_an_oversized_same_state_snapshot() {
    let f = Fixture::new();
    let definition = queue_workflow(&f);
    let (_server, url) = f.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    create(&url, "ordinary work outside the queue");
    let api = http();
    let mut expected: std::collections::BTreeSet<String> = (0..130)
        .map(|_| {
            let issue: Value = api
                .post(format!("{url}/v1/issues"))
                .bearer_auth(USER)
                .json(&json!({"task":"queue fixture","request_id":Uuid::new_v4(),"workflow_revision":13}))
                .send()
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .unwrap();
            issue["issue_id"].as_str().unwrap().to_owned()
        })
        .collect();
    let exited = expected.pop_first().unwrap();
    write(
        &format!("{url}/v1/issues/{exited}/workflow/activate"),
        EXTERNAL,
        json!({"workflow_revision":13,"base_version":1}),
    )
    .error_for_status()
    .unwrap();
    assert_eq!(expected.len(), 129);

    let reject = |options: &[&str]| {
        let mut cli = Process(
            watch_command(&url, "--queue", EXTERNAL)
                .args(options)
                .spawn()
                .unwrap(),
        );
        assert_eq!(cli.wait_for_exit().code(), Some(1));
        assert!(
            std::io::read_to_string(cli.0.stdout.take().unwrap())
                .unwrap()
                .is_empty()
        );
        std::io::read_to_string(cli.0.stderr.take().unwrap()).unwrap()
    };
    let limit = reject(&["--snapshot"]);
    assert!(limit.contains("HTTP 409") && limit.contains("workflow watch --queue --after 0"));
    assert!(!limit.contains("actor activity snapshot exceeds 128 issues"));
    assert!(!limit.contains(EXTERNAL));
    assert_eq!(
        reject(&["--snapshot", "--state", "done", "--after", "9999"]).trim(),
        "Error: Shunt activity request rejected (HTTP 409)"
    );

    let (_client, frames) = actor_queue(&url, &["--after", "0"]);
    let opened = queue_frame(&frames);
    assert_eq!(opened["type"], "opened");
    let high_water = opened["high_water"].as_i64().unwrap();
    let mut members = std::collections::BTreeSet::new();
    loop {
        let packet = queue_frame(&frames);
        if packet["type"] == "checkpoint" {
            assert_eq!(packet["phase"], "replay");
            if packet["through"] == high_water {
                break;
            }
            continue;
        }
        assert_eq!(packet["type"], "replay");
        let event = &packet["event"];
        let issue = event["issue_id"].as_str().unwrap();
        if event["membership"] == "exited" {
            assert_eq!(issue, exited);
            assert!(members.remove(issue));
        } else {
            assert_eq!(event["membership"], "entered");
            assert_eq!(event["workflow_state"], "queue");
            assert!(members.insert(issue.to_owned()));
        }
    }
    assert_eq!(members, expected);
}

#[test]
fn actor_queue_bounds_snapshot_and_checkpoints_after_large_fanout() {
    let f = Fixture::new();
    let definition = queue_workflow(&f);
    let (server, url) = f.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    let issue = cli(
        &url,
        &[
            "create",
            "--task",
            "shared activity fixture",
            "--workflow-revision",
            "13",
        ],
    )["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    stop_activity_server(server);
    let db = Connection::open(&f.db).unwrap();
    // Populate a large single-sequence fanout without injecting state into an
    // active service. All of these issues are in the actor’s external-wait state.
    db.execute_batch(
        "WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<130)
         INSERT INTO issues(id,task,workflow_id,workflow_state)
         SELECT printf('00000000-0000-4000-8000-%012d',n), 'fanout fixture','workflow-13','queue' FROM ids;",
    )
    .unwrap();
    db.execute(
        "INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version)
         VALUES('blocking_relations_added','user',?,'queue',2)",
        [&issue],
    )
    .unwrap();
    db.execute(
        "INSERT INTO activity_related(sequence,issue_id,kind,workflow_state,issue_version)
         SELECT 2,id,'blocking_relations_added','queue',2 FROM issues WHERE id<>?",
        [&issue],
    )
    .unwrap();
    drop(db);
    let (_server, url) = f.server("");
    assert_eq!(
        read(&format!("{url}/v1/activity?snapshot=true"), EXTERNAL).status(),
        409
    );
    let (_client, frames) = actor_queue(&url, &["--after", "1"]);
    assert_eq!(
        queue_frame(&frames),
        json!({"type":"opened","high_water":2})
    );
    let mut received = std::collections::BTreeSet::new();
    for _ in 0..131 {
        let frame = queue_frame(&frames);
        assert_eq!(frame["type"], "replay");
        assert_eq!(frame["event"]["sequence"], 2);
        assert_eq!(frame["event"]["membership"], "updated");
        assert!(received.insert(frame["event"]["issue_id"].as_str().unwrap().to_owned()));
    }
    assert!(received.contains(&issue));
    assert_eq!(queue_frame(&frames), checkpoint("replay", 2));
}
