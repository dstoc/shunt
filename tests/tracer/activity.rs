use super::*;
use reqwest::blocking::Response;
use shunt::workflow::WorkflowStateId;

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
    stream_as(route, EXTERNAL)
}

pub(super) fn stream_as(route: &str, key: &str) -> BufReader<Response> {
    BufReader::new(read(route, key).error_for_status().unwrap())
}

fn checkpoint(phase: &str, through: i64) -> Value {
    json!({"type":"checkpoint","phase":phase,"through":through})
}

fn create(url: &str, task: &str) -> String {
    cli(url, &["create", "--title", task])["issue_id"]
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

const ALL_ACTOR: &str = r#"package shunt.routing
destination := {"kind":"external_actor","actor":"tracer"}
"#;

pub(super) fn install_policy(url: &str, source: &str) {
    let path = format!("{url}/v1/policy");
    let current: Value = read(&path, USER)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    http()
        .put(path)
        .bearer_auth(USER)
        .json(&json!({"base_revision":current["revision"],"source":source}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
}

fn action_body(view: &Value) -> Value {
    json!({"base_version":view["version"],"workflow_revision":view["workflow_revision"]})
}

fn workflow_view(url: &str, issue: &str) -> Value {
    read(&format!("{url}/v1/issues/{issue}/workflow"), EXTERNAL)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap()
}

pub(super) fn take(url: &str, issue: &str, action: &str) {
    wait_until(|| workflow_view(url, issue)["route_decision"].is_string());
    let view = workflow_view(url, issue);
    let result = command()
        .env("SHUNT_API_KEY", EXTERNAL)
        .env("SHUNT_SERVER", url)
        .args([
            "issue",
            "transition",
            issue,
            action,
            "--base-version",
            &view["version"].to_string(),
            "--workflow-revision",
            &view["workflow_revision"].to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn scoped_subscriber_preserves_related_blocker_event_and_causal_sequence() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    install_policy(&url, ALL_ACTOR);
    let blocker = create(&url, "private prerequisite");
    let dependent = cli(
        &url,
        &["create", "--title", "dependent", "--blocked-by", &blocker],
    )["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let route = format!("{url}/v1/issues/{dependent}/activity");
    let mut follower = stream(&format!("{route}?snapshot=true"));
    let snapshot = frame(&mut follower);
    assert_eq!(snapshot["issue"]["version"], 1);
    let high_water = snapshot["high_water"].as_i64().unwrap();
    assert_eq!(read(&route, USER).status(), 200);
    assert_eq!(read(&route, RUNNER).status(), 403);
    take(&url, &blocker, "complete");
    wait_until(|| workflow_view(&url, &dependent)["route_decision"].is_string());
    let related = loop {
        let packet = frame(&mut follower);
        if packet["event"]["kind"] == "blocker_completed" {
            break packet["event"].clone();
        }
    };
    assert_eq!(related["issue_id"], dependent);
    assert_eq!(related["actor"], "external:tracer");
    assert_eq!(related["issue_version"], 2);
    assert!(!related.to_string().contains(&blocker));
    drop(follower);
    stop_activity_server(server);

    let (_server, url) = f.server("");
    let mut history = stream(&format!(
        "{url}/v1/issues/{dependent}/activity?after={high_water}"
    ));
    assert_eq!(frame(&mut history)["type"], "opened");
    let replay = frame(&mut history);
    assert_eq!(replay["type"], "replay");
    assert_eq!(replay["event"], related);
    let high_water = queue_high_water(&url);
    assert_eq!(
        read(
            &format!(
                "{url}/v1/issues/{dependent}/activity?after={}",
                high_water + 1
            ),
            EXTERNAL
        )
        .status(),
        409
    );
    for (query, status) in [
        ("after=-1", 422),
        ("scope=all", 400),
        ("since=20&until=20", 422),
    ] {
        assert_eq!(
            read(
                &format!("{url}/v1/issues/{dependent}/activity?{query}"),
                EXTERNAL
            )
            .status(),
            status
        );
    }
    let seq = related["sequence"].as_i64().unwrap();
    let mut parent = stream(&format!(
        "{url}/v1/issues/{blocker}/activity?after={}",
        seq - 1
    ));
    assert_eq!(frame(&mut parent)["type"], "opened");
    let causal = frame(&mut parent);
    assert_eq!(causal["event"]["sequence"], seq);
    assert_eq!(causal["event"]["kind"], "issue_transitioned");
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
    let after: i64 = db
        .query_row("SELECT max(sequence)-1 FROM activity", [], |row| row.get(0))
        .unwrap();
    let first_page = after + 64;
    for id in std::iter::repeat_n(&b, 64).chain([&a, &a]) {
        db.execute(
            "INSERT INTO activity(timestamp,kind,actor,issue_id,workflow_state)
            VALUES(20,'log_appended','fixture',?,?)",
            rusqlite::params![id, WorkflowStateId::IMPLEMENT.as_str()],
        )
        .unwrap();
    }
    let historical_sequence = db.last_insert_rowid();
    let tail_sequence = historical_sequence + 1;
    db.execute(
        "UPDATE activity SET timestamp=19 WHERE sequence=?",
        [historical_sequence],
    )
    .unwrap();
    drop(db);
    let (_server, url) = f.server("");
    let route = format!("{url}/v1/issues/{a}/activity");
    let mut sub = stream(&format!(
        "{route}?snapshot=true&after={after}&since=19&until=20&kind=log_appended"
    ));
    let opened = frame(&mut sub);
    assert_eq!(opened["high_water"], historical_sequence);
    assert_eq!(opened["issue"]["issue_id"], a);
    assert_eq!(frame(&mut sub), checkpoint("replay", first_page));
    let historical = event(
        &mut sub,
        "replay",
        historical_sequence,
        "log_appended",
        "updated",
    );
    assert!(historical["issue_version"].is_null());
    assert_eq!(frame(&mut sub), checkpoint("replay", historical_sequence));
    drop(sub);
    let mut sub = stream(&format!(
        "{route}?since=19&until=20&after={first_page}&history_through={historical_sequence}"
    ));
    assert_eq!(frame(&mut sub)["high_water"], historical_sequence);
    assert_eq!(
        event(
            &mut sub,
            "replay",
            historical_sequence,
            "log_appended",
            "updated"
        ),
        historical
    );
    assert_eq!(frame(&mut sub), checkpoint("replay", historical_sequence));
    assert!(
        command()
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", &url)
            .args([
                "issue",
                "edit",
                &a,
                "--task",
                "edited activity fixture",
                "--base-version",
                "1"
            ])
            .status()
            .unwrap()
            .success()
    );
    event(&mut sub, "tail", tail_sequence, "issue_edited", "updated");
    assert_eq!(frame(&mut sub), checkpoint("tail", tail_sequence));
    drop(sub);
    let mut resume = stream(&format!(
        "{route}?since=19&until=20&after={first_page}&history_through={historical_sequence}"
    ));
    assert_eq!(frame(&mut resume)["high_water"], tail_sequence);
    event(
        &mut resume,
        "replay",
        historical_sequence,
        "log_appended",
        "updated",
    );
    assert_eq!(
        frame(&mut resume),
        checkpoint("replay", historical_sequence)
    );
    event(
        &mut resume,
        "replay",
        tail_sequence,
        "issue_edited",
        "updated",
    );
    assert_eq!(frame(&mut resume), checkpoint("replay", tail_sequence));
}

fn watch_command(url: &str, id: &str, key: &str) -> Command {
    let mut command = command();
    command
        .env("SHUNT_API_KEY", key)
        .env("SHUNT_SERVER", url)
        .args(["workflow", "watch", id])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn watch(url: &str, id: &str, options: &[&str]) -> (Process, mpsc::Receiver<Value>) {
    let mut command = watch_command(url, id, EXTERNAL);
    command.args(options);
    watch_frames(command)
}

fn watch_frames(mut command: Command) -> (Process, mpsc::Receiver<Value>) {
    let mut process = Process(command.stdout(Stdio::piped()).spawn().unwrap());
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
    install_policy(
        &url,
        r#"package shunt.routing
destination := {"kind":"external_actor","actor":"tracer"} if input.issue.task != "after resuming"
"#,
    );
    let issue = create(&url, "watch fixture");
    let other = create(&url, "unrelated fixture");
    let next = |frames: &mpsc::Receiver<Value>| {
        frames
            .recv_timeout(WAIT)
            .expect("workflow watch JSON frame")
    };
    let assert_refused = |mut command: Command, status, key: &str| {
        let mut denied = Process(command.spawn().unwrap());
        assert!(!denied.wait_for_exit().success());
        let stdout = std::io::read_to_string(denied.0.stdout.take().unwrap()).unwrap();
        let stderr = std::io::read_to_string(denied.0.stderr.take().unwrap()).unwrap();
        assert!(stdout.is_empty(), "{stdout}");
        assert!(stderr.contains(&format!("HTTP {status}")), "{stderr}");
        assert!(!stderr.contains(key));
    };
    assert_refused(watch_command(&url, &issue, RUNNER), 403, RUNNER);

    wait_until(|| {
        workflow_view(&url, &issue)["route_decision"].is_string()
            && workflow_view(&url, &other)["route_decision"].is_string()
    });
    let (mut follower, frames) = watch(
        &url,
        &issue,
        &["--snapshot", "--state", WorkflowStateId::IMPLEMENT.as_str()],
    );
    let mut sse = stream(&format!(
        "{url}/v1/issues/{issue}/activity?snapshot=true&state={}",
        WorkflowStateId::IMPLEMENT.as_str()
    ));
    let first = next(&frames);
    assert_eq!(first, frame(&mut sse));
    assert_eq!(first["type"], "snapshot");
    let mut expected_issue = workflow_view(&url, &issue);
    expected_issue
        .as_object_mut()
        .unwrap()
        .remove("route_decision");
    assert_eq!(first["issue"], expected_issue);
    assert_eq!(
        first["issue"]["workflow_state"],
        WorkflowStateId::IMPLEMENT.as_str()
    );
    assert_eq!(first["issue"]["state_entry_version"], 1);
    let starting = first["high_water"].as_i64().unwrap();
    take(&url, &other, "complete");
    let before_restart = next(&frames);
    assert_eq!(before_restart, checkpoint("tail", starting + 2));
    assert_eq!(before_restart, frame(&mut sse));
    drop(sse);

    rustix::process::kill_process(
        rustix::process::Pid::from_child(&server.0),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(server.wait_for_exit().success());
    assert!(follower.wait_for_exit().success());

    let (_server, url) = f.server("");
    take(&url, &issue, "complete");
    let exit_sequence = starting + 4;
    let resume = before_restart["through"].as_i64().unwrap().to_string();
    let (_client, frames) = watch(
        &url,
        &issue,
        &[
            "--snapshot",
            "--state",
            WorkflowStateId::IMPLEMENT.as_str(),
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
    let mut sse = stream(&format!(
        "{url}/v1/issues/{issue}/activity?snapshot=true&state={}&kind=run_assigned&after={resume}&since=-2&until=0&history_through={resume}",
        WorkflowStateId::IMPLEMENT.as_str()
    ));
    let snapshot = next(&frames);
    assert_eq!(
        snapshot,
        json!({"type":"snapshot","high_water":exit_sequence,"issue":null})
    );
    assert_eq!(snapshot, frame(&mut sse));
    let replay = next(&frames);
    assert_eq!(replay, frame(&mut sse));
    assert_eq!(replay["type"], "replay");
    assert_eq!(replay["event"]["membership"], "exited");
    assert_eq!(replay["event"]["issue_id"], issue);
    assert_eq!(replay["event"]["sequence"], exit_sequence);
    assert_eq!(replay["event"].get("run_id"), Some(&Value::Null));
    assert!(replay["event"].get("claim_id").is_none());
    let through = next(&frames);
    assert_eq!(through, checkpoint("replay", exit_sequence));
    assert_eq!(through, frame(&mut sse));
    create(&url, "after resuming");
    let through = next(&frames);
    assert_eq!(through, checkpoint("tail", exit_sequence + 1));
    assert_eq!(through, frame(&mut sse));
    drop(sse);

    let (resumed, frames) = watch(
        &url,
        &issue,
        &[
            "--after",
            &resume,
            "--since",
            "-2",
            "--until",
            "0",
            "--history-through",
            &exit_sequence.to_string(),
        ],
    );
    assert_eq!(
        next(&frames),
        json!({"type":"opened","high_water":exit_sequence + 1})
    );
    assert_eq!(next(&frames), checkpoint("replay", exit_sequence));
    assert_eq!(next(&frames), checkpoint("replay", exit_sequence + 1));
    drop(resumed);

    let high_water = exit_sequence + 1;
    let ahead = (high_water + 1).to_string();
    let response = read(
        &format!("{url}/v1/issues/{issue}/activity?snapshot=true&after={ahead}"),
        EXTERNAL,
    );
    assert_eq!(response.status(), 409);
    assert_eq!(
        response.text().unwrap(),
        "activity cursor ahead of log; request a fresh snapshot"
    );
    let mut rejected = watch_command(&url, &issue, EXTERNAL);
    rejected.args(["--after", &ahead, "--snapshot"]);
    assert_refused(rejected, 409, EXTERNAL);

    let (_client, frames) = watch(&url, &issue, &["--snapshot"]);
    let snapshot = next(&frames);
    assert_eq!(snapshot["type"], "snapshot");
    assert_eq!(snapshot["high_water"], high_water);
    assert_eq!(snapshot["issue"]["issue_id"], issue);
    let receipt = cli(
        &url,
        &[
            "comment",
            &issue,
            "--body",
            "resynchronized watch",
            "--base-version",
            &snapshot["issue"]["version"].to_string(),
        ],
    );
    let update = next(&frames);
    assert_eq!(update["type"], "tail");
    assert_eq!(update["event"]["sequence"], receipt["sequence"]);
    assert_eq!(update["event"]["issue_id"], issue);
    assert_eq!(update["event"]["kind"], "comment_added");
    assert_eq!(update["event"]["issue_version"], receipt["issue_version"]);
    assert_eq!(update["event"]["membership"], "updated");
    let through = receipt["sequence"].as_i64().unwrap();
    assert_eq!(next(&frames), checkpoint("tail", through));

    // A later unrelated change must advance the checkpoint without repeating the update.
    create(&url, "after resuming");
    assert_eq!(next(&frames), checkpoint("tail", through + 1));
}

#[test]
fn direct_member_follows_the_selected_issue_through_restart_and_revocation() {
    use super::declarations::{install_agent_policy, launch_fixture};
    use super::transitions::Agent;

    let f = Fixture::new();
    let (server, url) = f.server("");
    install_agent_policy(&url);
    let prerequisite = create(&url, "owner's prerequisite");
    let workflow = Uuid::new_v4();
    let state = Uuid::new_v4().to_string();
    let other_state = Uuid::new_v4().to_string();
    let graph: Value = write(
        &format!("{url}/v1/workflows"),
        USER,
        json!({
            "id":workflow,"name":"Watch workflow","initial_state_id":state,
            "states":[
                {"id":state,"name":"Watching","category":"active","position":0},
                {"id":other_state,"name":"Off filter","category":"active","position":1}
            ],"transitions":[]
        }),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    write(
        &format!("{url}/v1/projects"),
        USER,
        json!({"id":"ops","name":"Operations","workflow_id":workflow,"workflow_revision":graph["revision"]}),
    )
    .error_for_status()
    .unwrap();
    let dependent: Value = write(
        &format!("{url}/v1/projects/ops/issues"),
        USER,
        json!({"title":"dependent in ops","request_id":Uuid::new_v4()}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    let issue = dependent["issue_id"].as_str().unwrap();
    assert_eq!(
        super::blockers::set(&url, reqwest::Method::PUT, issue, &prerequisite, USER),
        204
    );

    let invoke = |url: &str, key: &str, args: &[&str]| {
        let output = command()
            .env("SHUNT_API_KEY", key)
            .env("SHUNT_SERVER", url)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        output.stdout
    };
    let member_file = f.root.path().join("watcher.key");
    let proof: Value = serde_json::from_slice(&invoke(
        &url,
        USER,
        &["member", "key", "--key-file", member_file.to_str().unwrap()],
    ))
    .unwrap();
    let member = fs::read_to_string(member_file).unwrap();
    let member = member.trim();
    invoke(
        &url,
        USER,
        &[
            "member",
            "grant",
            "watcher",
            "--fingerprint",
            proof["fingerprint"].as_str().unwrap(),
        ],
    );
    let path = |project: &str, reference: &str| {
        format!("/v1/projects/{project}/issues/{reference}/activity")
    };
    let snap = |project, reference, key| {
        frame(&mut stream_as(
            &format!("{url}{}?snapshot=true", path(project, reference)),
            key,
        ))
    };
    assert_eq!(
        snap("default", "1", USER)["issue"]["issue_id"],
        prerequisite
    );
    let selected = snap("ops", "1", member);
    assert_eq!(selected["issue"]["issue_id"], issue);
    assert_eq!(snap("ops", issue, USER)["issue"]["issue_id"], issue);
    for reference in [&prerequisite, &Uuid::new_v4().to_string()] {
        assert_eq!(
            read(&format!("{url}{}", path("ops", reference)), member).status(),
            404
        );
    }
    for denied in [RUNNER, EXTERNAL] {
        assert!(
            read(&format!("{url}{}", path("ops", "1")), denied)
                .status()
                .is_client_error()
        );
    }

    let open = |url: &str, reference: &str, after: Option<i64>| {
        let mut command = command();
        command
            .env("SHUNT_API_KEY", member)
            .env("SHUNT_SERVER", url)
            .args([
                "issue",
                "watch",
                reference,
                "--snapshot",
                "--state",
                &state,
                "--kind",
                "blocker_completed",
            ]);
        if let Some(after) = after {
            command.args(["--after", &after.to_string()]);
        }
        watch_frames(command)
    };
    let next =
        |frames: &mpsc::Receiver<Value>| frames.recv_timeout(WAIT).expect("direct watch frame");
    let read_event = |frames: &mpsc::Receiver<Value>| loop {
        let packet = next(frames);
        if packet["type"] != "checkpoint" {
            break packet;
        }
    };
    let (mut follower, frames) = open(&url, "ops/1", None);
    let first = next(&frames);
    assert_eq!(first["issue"]["issue_id"], issue);
    assert_eq!(first["issue"]["workflow_state"], state);
    let resume = first["high_water"].as_i64().unwrap();

    let (launch, registration) = launch_fixture(&url);
    let run = Agent::registered(&registration);
    run.start(&url).error_for_status().unwrap();
    let candidates: Vec<Value> = run
        .queue(&url, &run.key)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let candidate = candidates
        .iter()
        .find(|item| item["issue"] == prerequisite)
        .unwrap();
    let claim = run.claim(&url, candidate);
    let current = cli(&url, &["show", &prerequisite]);
    run.action(
        &url,
        &claim,
        "complete",
        current["version"].as_i64().unwrap(),
        current["workflow_revision"]
            .as_u64()
            .unwrap()
            .try_into()
            .unwrap(),
    )
    .error_for_status()
    .unwrap();
    let related = read_event(&frames);
    assert_eq!(related["type"], "tail");
    assert_eq!(related["event"]["kind"], "blocker_completed");
    assert_eq!(related["event"]["membership"], "updated");
    assert_eq!(related["event"]["issue_id"], issue);
    assert_eq!(related["event"]["actor"], "run");
    assert!(related["event"]["run_id"].is_null() && related["event"]["claim_id"].is_null());
    let packet = related.to_string();
    for protected in [&run.id, &run.key, &claim, &prerequisite] {
        assert!(!packet.contains(protected));
    }
    run.finish(
        &url,
        &json!({"process":{"status":"exited","code":0,"checkouts":[]}}),
    );
    run.stop(&url, run.execution);
    drop(launch);
    stop_activity_server(server);
    assert!(follower.wait_for_exit().success());

    let (_server, url) = f.server("");
    let move_to = |state: &str| {
        let view: Value = read(&format!("{url}/v1/projects/ops/issues/1"), member)
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        invoke(
            &url,
            member,
            &[
                "issue",
                "move",
                "ops/1",
                "--state",
                state,
                "--base-version",
                &view["version"].to_string(),
            ],
        );
    };
    move_to(&other_state);
    let (mut follower, frames) = open(&url, "ops/1", Some(resume));
    let snapshot = next(&frames);
    assert_eq!(snapshot["type"], "snapshot");
    assert!(snapshot["issue"].is_null());
    let replay = read_event(&frames);
    assert_eq!(replay["type"], "replay");
    assert_eq!(replay["event"], related["event"]);
    let exit = read_event(&frames);
    assert_eq!(exit["type"], "replay");
    assert_eq!(exit["event"]["kind"], "issue_directly_moved");
    assert_eq!(exit["event"]["membership"], "exited");
    assert_eq!(exit["event"]["issue_id"], issue);
    move_to(&state);
    let entered = read_event(&frames);
    assert_eq!(entered["type"], "tail");
    assert_eq!(entered["event"]["membership"], "entered");
    assert_eq!(entered["event"]["issue_id"], issue);

    invoke(&url, USER, &["member", "revoke", "watcher"]);
    loop {
        match frames.recv_timeout(WAIT) {
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Ok(frame) if frame["type"] == "checkpoint" => continue,
            unexpected => panic!("direct issue watch did not close: {unexpected:?}"),
        }
    }
    assert!(follower.wait_for_exit().success());
    assert_eq!(
        read(&format!("{url}{}", path("ops", "1")), member).status(),
        403
    );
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

fn read_queue_page(frames: &mpsc::Receiver<Value>, phase: &str, through: i64) -> Vec<Value> {
    let mut events = Vec::new();
    loop {
        let packet = queue_frame(frames);
        if packet["type"] == "checkpoint" {
            assert_eq!(packet["phase"], phase);
            if packet["through"].as_i64().unwrap() >= through {
                return events;
            }
        } else {
            assert_eq!(packet["type"], phase);
            events.push(packet["event"].clone());
        }
    }
}

fn queue_high_water(url: &str) -> i64 {
    let mut input = stream(&format!("{url}/v1/activity"));
    frame(&mut input)["high_water"].as_i64().unwrap()
}

#[test]
fn comment_replays_at_its_causal_sequence_without_changing_queue_membership() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    install_policy(
        &url,
        r#"package shunt.routing

destination := {"kind":"external_actor","actor":"tracer"} if {
    input.issue.task == "commented queue issue"
}

destination := {"kind":"external_actor","actor":"other"} if {
    input.issue.task != "commented queue issue"
}
"#,
    );
    let issue = create(&url, "commented queue issue");
    wait_until(|| workflow_view(&url, &issue)["route_decision"].is_string());
    let before = workflow_view(&url, &issue);
    let (_client, frames) = actor_queue(&url, &["--snapshot"]);
    let snapshot = queue_frame(&frames);
    assert_eq!(snapshot["issues"][0]["issue_id"], issue);
    let after = snapshot["high_water"].as_i64().unwrap();

    let body = json!({"request_id":Uuid::new_v4(),"base_version":before["version"],
                      "body":"comment body stays private"});
    let append = |url: &str| -> Value {
        write(
            &format!("{url}/v1/issues/{issue}/comments"),
            USER,
            body.clone(),
        )
        .error_for_status()
        .unwrap()
        .json()
        .unwrap()
    };
    let receipt = append(&url);
    assert_eq!(append(&url), receipt);
    wait_until(|| workflow_view(&url, &issue)["route_decision"].is_string());
    let through = queue_high_water(&url);
    let events = read_queue_page(&frames, "tail", through);
    assert_eq!(
        events.len(),
        1,
        "expected only the comment, observed {events:?}"
    );
    let updated = &events[0];
    assert_eq!(updated["sequence"], receipt["sequence"]);
    assert_eq!(updated["issue_version"], receipt["issue_version"]);
    assert_eq!(updated["issue_id"], issue);
    assert_eq!(updated["kind"], "comment_added");
    assert_eq!(updated["membership"], "updated");
    assert!(!updated.to_string().contains("comment body stays private"));
    let current = workflow_view(&url, &issue);
    assert_eq!(current["route_decision"], before["route_decision"]);
    assert_eq!(current["version"], receipt["issue_version"]);
    assert_eq!(
        write(
            &format!("{url}/v1/integration/issues/{issue}/transition/complete"),
            EXTERNAL,
            action_body(&before)
        )
        .status(),
        409
    );
    stop_activity_server(server);

    let (_server, url) = f.server("");
    let (_client, frames) = actor_queue(&url, &["--after", &after.to_string()]);
    assert_eq!(queue_frame(&frames)["high_water"], through);
    assert_eq!(read_queue_page(&frames, "replay", through), events);

    let edit_task = |task: &str, base: i64| {
        let output = command()
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", &url)
            .args([
                "issue",
                "edit",
                &issue,
                "--task",
                task,
                "--base-version",
                &base.to_string(),
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let version = receipt["issue_version"].as_i64().unwrap();
    edit_task("retargeted", version);
    wait_until(|| {
        let owner = cli(&url, &["show", &issue]);
        owner["version"] == version + 1 && owner["hold_reason"].is_null()
    });
    let end = queue_high_water(&url);
    let tail = read_queue_page(&frames, "tail", end);
    assert_eq!(tail.len(), 1);
    assert_eq!(tail[0]["membership"], "exited");
    assert_eq!(tail[0]["issue_id"], issue);
    assert!(workflow_view(&url, &issue)["route_decision"].is_null());

    edit_task("commented queue issue", version + 1);
    wait_until(|| {
        let view = workflow_view(&url, &issue);
        view["version"] == version + 2 && view["route_decision"].is_string()
    });
    let entered = read_queue_page(&frames, "tail", queue_high_water(&url));
    assert_eq!(entered.len(), 1);
    assert_eq!(entered[0]["kind"], "route_entered");
    assert_eq!(entered[0]["membership"], "entered");
    assert_eq!(entered[0]["issue_id"], issue);
    assert_eq!(entered[0]["issue_version"], version + 2);

    let fresh = workflow_view(&url, &issue);
    assert_ne!(fresh["route_decision"], current["route_decision"]);
    let action = format!("{url}/v1/integration/issues/{issue}/transition/complete");
    assert_eq!(
        write(&action, EXTERNAL, action_body(&current)).status(),
        409
    );
    assert_eq!(workflow_view(&url, &issue), fresh);
    let completed: Value = write(&action, EXTERNAL, action_body(&fresh))
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(completed["workflow_state"], WorkflowStateId::DONE.as_str());
    assert_eq!(completed["version"], version + 3);
}

#[test]
fn actor_queue_replays_route_withdrawal_at_the_same_issue_version() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    install_policy(&url, ALL_ACTOR);
    let issue = create(&url, "previous route");
    wait_until(|| workflow_view(&url, &issue)["route_decision"].is_string());
    let view = workflow_view(&url, &issue);
    let (_client, frames) = actor_queue(&url, &["--snapshot"]);
    let mut sse = stream(&format!("{url}/v1/activity?snapshot=true"));
    let snapshot = queue_frame(&frames);
    assert_eq!(snapshot, frame(&mut sse));
    assert_eq!(
        snapshot["issues"],
        json!([{
            "issue_id":issue,
            "workflow_revision":view["workflow_revision"],
            "workflow_state":view["workflow_state"],
            "state_entry_version":view["state_entry_version"],
            "version":view["version"],
        }])
    );
    install_policy(&url, "");
    let end = queue_high_water(&url);
    let exit = json!({"sequence":end,"issue_id":issue,"membership":"exited"});
    let packet = queue_frame(&frames);
    assert_eq!(packet, json!({"type":"tail","event":exit}));
    assert_eq!(packet, frame(&mut sse));
    let through = queue_frame(&frames);
    assert_eq!(through, checkpoint("tail", end));
    assert_eq!(through, frame(&mut sse));
    drop(sse);
    assert_eq!(workflow_view(&url, &issue)["version"], view["version"]);
    assert_eq!(
        write(
            &format!("{url}/v1/integration/issues/{issue}/transition/complete"),
            EXTERNAL,
            action_body(&view)
        )
        .status(),
        409
    );
    stop_activity_server(server);

    // Advance the workflow in the offline fixture. The entry must retain
    // revision 2 even when both the policy and workflow head have changed.
    let db = Connection::open(&f.db).unwrap();
    db.execute_batch(
        "BEGIN;
         INSERT INTO workflow_states(revision,id,kind,name,position)
             SELECT 13,id,kind,name,position FROM workflow_states WHERE revision=2;
         INSERT INTO workflow_definitions(revision,initial,workflow_id,name,description)
             SELECT 13,initial,workflow_id,name,description FROM workflow_definitions WHERE revision=2;
         INSERT INTO workflow_edges(revision,source,action,destination,id,actors_unrestricted,
                                    run,external,user_action)
             SELECT 13,source,action,destination,id,actors_unrestricted,run,external,user_action
             FROM workflow_edges WHERE revision=2;
         UPDATE workflow_heads SET revision=13 WHERE revision=2;
         COMMIT;",
    ).unwrap();
    drop(db);

    let (_server, url) = f.server("");
    assert_eq!(workflow_view(&url, &issue)["workflow_revision"], 13);
    let (_client, frames) = actor_queue(&url, &["--snapshot", "--after", "0"]);
    let mut sse = stream(&format!("{url}/v1/activity?snapshot=true&after=0"));
    let snapshot = queue_frame(&frames);
    assert_eq!(snapshot["issues"], json!([]));
    assert_eq!(snapshot, frame(&mut sse));
    let events = read_queue_page(&frames, "replay", end);
    for event in &events {
        assert_eq!(frame(&mut sse), json!({"type":"replay","event":event}));
    }
    assert_eq!(frame(&mut sse), checkpoint("replay", end));
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["kind"], "route_entered");
    assert_eq!(events[0]["workflow_revision"], 2);
    assert_eq!(events[0]["issue_id"], issue);
    assert_eq!(events[1], exit);
}

#[test]
fn actor_queue_only_refreshes_the_matching_dependent_after_blocker_clearance() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    install_policy(
        &url,
        r#"package shunt.routing

destination := {"kind":"external_actor","actor":"tracer"} if {
    input.issue.task != "unrelated actor"
}

destination := {"kind":"external_actor","actor":"other"} if {
    input.issue.task == "unrelated actor"
}
"#,
    );
    let blocker = create(&url, "shared blocker");
    let child = |task| {
        cli(&url, &["create", "--title", task, "--blocked-by", &blocker])["issue_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let visible = child("actor dependent");
    let hidden = child("unrelated actor");
    wait_until(|| workflow_view(&url, &blocker)["route_decision"].is_string());
    assert!(workflow_view(&url, &visible)["route_decision"].is_null());
    let (_client, frames) = actor_queue(&url, &["--snapshot"]);
    assert_eq!(queue_frame(&frames)["issues"].as_array().unwrap().len(), 1);
    take(&url, &blocker, "complete");
    wait_until(|| {
        [&visible, &hidden].into_iter().all(|issue| {
            let view = cli(&url, &["show", issue]);
            view["version"] == 2
                && view["hold_reason"].is_null()
                && view["blockers"][0]["complete"] == true
        })
    });
    let end = queue_high_water(&url);
    let events = read_queue_page(&frames, "tail", end);
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0]["issue_id"], blocker);
    assert_eq!(events[0]["membership"], "exited");
    assert_eq!(events[1]["issue_id"], visible);
    assert_eq!(events[1]["kind"], "route_entered");
    assert_eq!(events[1]["issue_version"], 2);
    assert!(!json!(events).to_string().contains(&hidden));
    assert!(workflow_view(&url, &hidden)["route_decision"].is_null());
    assert_eq!(
        read(&format!("{url}/v1/activity?snapshot=true"), USER).status(),
        403
    );
}

pub(super) const QUEUE_INITIAL: &str = "013fb7dd-9618-4ddd-90d2-1d66e8dd37a1";
pub(super) const QUEUE_BUILD: &str = "3b9c46dd-26ec-47b5-9bdb-a980d13a2d6e";

pub(super) fn queue_workflow(f: &Fixture) -> PathBuf {
    let definition = f.root.path().join("target.json");
    let terminal = "44934cfd-f589-4a68-bc3b-e586ddb742d2";
    fs::write(
        &definition,
        json!({
            "id":"771d1df4-3589-4c62-8cee-5eb68f0ca3e4",
            "name":"Queue fixture","revision":13,"initial_state_id":QUEUE_INITIAL,
            "states":[
                {"id":QUEUE_INITIAL,"name":"Done","position":0,"category":"active"},
                {"id":QUEUE_BUILD,"name":"Build","position":1,"category":"active"},
                {"id":terminal,"name":"Shipped","position":2,"category":"terminal"}
            ],
            "transitions":[
                {"id":"8af2dc68-d387-4bd6-867f-6ff796c940b8","action":"activate",
                 "source_state_id":QUEUE_INITIAL,"destination_state_id":QUEUE_BUILD,
                 "actors":[{"kind":"external","name":"tracer"}]},
                {"id":"29eff6dd-a410-464c-a9cf-8bb4e77fd071","action":"complete",
                 "source_state_id":QUEUE_BUILD,"destination_state_id":terminal,
                 "actors":[{"kind":"agent"}]}
            ]
        })
        .to_string(),
    )
    .unwrap();
    definition
}

#[test]
fn actor_queue_explains_how_to_replay_an_oversized_same_state_snapshot() {
    let f = Fixture::new();
    let definition = queue_workflow(&f);
    let (_server, url) = f.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    install_policy(
        &url,
        &format!(
            r#"package shunt.routing
destination := {{"kind":"any_actor"}} if input.state.id == "{QUEUE_INITIAL}"
"#
        ),
    );
    create(&url, "ordinary work outside the queue");
    select_fixture_definition(&url, &definition);
    let api = http();
    let mut expected: std::collections::BTreeSet<String> = (0..130)
        .map(|_| {
            let issue: Value = api
                .post(format!("{url}/v1/issues"))
                .bearer_auth(USER)
                .json(&json!({"title":"queue fixture","request_id":Uuid::new_v4()}))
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
    take(&url, &exited, "activate");
    wait_until(|| read(&format!("{url}/v1/activity?snapshot=true"), EXTERNAL).status() == 409);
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
        reject(&[
            "--snapshot",
            "--state",
            WorkflowStateId::DONE.as_str(),
            "--after",
            "9999"
        ])
        .trim(),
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
            assert_eq!(event["workflow_state"], QUEUE_INITIAL);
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
    select_fixture_definition(&url, &definition);
    let issue = cli(&url, &["create", "--title", "shared activity fixture"])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    stop_activity_server(server);
    let db = Connection::open(&f.db).unwrap();
    // Store many related issues in the same canonical actor-routed state.
    db.execute(
        "WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<130)
         INSERT INTO issues(number,id,task,workflow_id,workflow_state,project_id)
         SELECT n+seed.number,printf('00000000-0000-4000-8000-%012d',n),'fanout fixture',
                seed.workflow_id,seed.workflow_state,seed.project_id
         FROM ids CROSS JOIN issues seed WHERE seed.id=?",
        [&issue],
    )
    .unwrap();
    db.execute_batch(
        "UPDATE routing_policy SET source='package shunt.routing
         destination := {\"kind\":\"any_actor\"}';
         INSERT INTO agent_routes
         SELECT i.id,i.version,i.state_entry_version,i.project_id,i.workflow_id,i.workflow_state,h.revision,
                p.revision,i.id,'any_actor',NULL FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id
         CROSS JOIN routing_policy p;",
    )
    .unwrap();
    let hidden = "00000000-0000-4000-8000-000000000130";
    db.execute(
        "UPDATE agent_routes SET outcome='external_actor',target='other' WHERE issue_id=?",
        [hidden],
    )
    .unwrap();
    db.execute(
        "INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version,route_actor)
         SELECT 'route_entered','server',issue_id,state_id,issue_version,
                CASE outcome WHEN 'any_actor' THEN '*' ELSE target END FROM agent_routes",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version)
         VALUES('blocking_relations_added','user',?,?,1)",
        rusqlite::params![issue, QUEUE_INITIAL],
    )
    .unwrap();
    let sequence = db.last_insert_rowid();
    db.execute(
        "INSERT INTO activity_related(sequence,issue_id,kind,workflow_state,issue_version)
         SELECT ?1,id,'blocking_relations_added',workflow_state,version FROM issues WHERE id<>?2",
        rusqlite::params![sequence, issue],
    )
    .unwrap();
    // Replay uses the attribution of the recorded event even after this route changes.
    db.execute(
        "UPDATE agent_routes SET outcome='any_actor',target=NULL WHERE issue_id=?",
        [hidden],
    )
    .unwrap();
    drop(db);
    let (_server, url) = f.server("");
    assert_eq!(
        read(&format!("{url}/v1/activity?snapshot=true"), EXTERNAL).status(),
        409
    );
    let (_client, frames) = actor_queue(&url, &["--after", &(sequence - 1).to_string()]);
    assert_eq!(
        queue_frame(&frames),
        json!({"type":"opened","high_water":sequence})
    );
    let mut received = std::collections::BTreeSet::new();
    for _ in 0..130 {
        let frame = queue_frame(&frames);
        assert_eq!(frame["type"], "replay");
        assert_eq!(frame["event"]["sequence"], sequence);
        assert_eq!(frame["event"]["membership"], "updated");
        assert!(received.insert(frame["event"]["issue_id"].as_str().unwrap().to_owned()));
    }
    assert!(received.contains(&issue));
    assert!(!received.contains(hidden));
    assert_eq!(queue_frame(&frames), checkpoint("replay", sequence));
}

#[test]
fn canonical_actor_queue_captures_active_primary_and_related_activity() {
    let f = Fixture::new();
    let definition = f.root.path().join("backlog-workflow.json");
    let backlog_state = Uuid::new_v4();
    fs::write(
        &definition,
        json!({
            "id":Uuid::new_v4(),"name":"Backlog fixture","revision":31,
            "initial_state_id":backlog_state,
            "states":[{"id":backlog_state,"name":"Inbox","position":0,"category":"backlog"}],
            "transitions":[]
        })
        .to_string(),
    )
    .unwrap();
    let (server, url) = f.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    install_policy(
        &url,
        r#"package shunt.routing
destination := {"kind":"external_actor","actor":"other"} if input.issue.task == "foreign actor"
destination := {"kind":"external_actor","actor":"tracer"} if input.issue.task != "foreign actor"
"#,
    );
    let primary = create(&url, "canonical primary");
    let related = create(&url, "canonical peer");
    let foreign = create(&url, "foreign actor");
    let terminal = create(&url, "terminal fixture");
    select_fixture_definition(&url, &definition);
    let backlog = cli(&url, &["create", "--title", "backlog fixture"])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    take(&url, &terminal, "complete");
    wait_until(|| {
        workflow_view(&url, &primary)["route_decision"].is_string()
            && workflow_view(&url, &related)["route_decision"].is_string()
            && cli(&url, &["show", &foreign])["hold_reason"].is_null()
    });
    let active = workflow_view(&url, &primary)["workflow_state"].clone();
    assert!(Uuid::parse_str(active.as_str().unwrap()).is_ok());
    assert_eq!(
        workflow_view(&url, &backlog)["workflow_state"],
        json!(backlog_state)
    );
    assert_eq!(
        workflow_view(&url, &terminal)["workflow_state"],
        shunt::workflow::WorkflowStateId::DONE.as_str()
    );
    stop_activity_server(server);

    // Emit related facts in the live comment transaction without bumping the
    // peers' versions. This exercises the real SQLite attribution trigger.
    let db = Connection::open(&f.db).unwrap();
    db.execute_batch(
        "CREATE TRIGGER canonical_related_fixture AFTER INSERT ON activity
         WHEN NEW.kind='comment_added'
         BEGIN
             INSERT INTO activity_related(sequence,issue_id,kind,workflow_state,issue_version)
             SELECT NEW.sequence,id,'blocker_resolution_changed',workflow_state,version
             FROM issues WHERE task IN ('canonical peer','foreign actor','backlog fixture','terminal fixture');
         END;",
    ).unwrap();
    drop(db);

    let (server, url) = f.server("");
    let (client, frames) = actor_queue(&url, &["--snapshot"]);
    let snapshot = queue_frame(&frames);
    let after = snapshot["high_water"].as_i64().unwrap();
    let ids: Vec<_> = snapshot["issues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            assert_eq!(item["workflow_state"], active);
            item["issue_id"].as_str().unwrap()
        })
        .collect();
    assert_eq!(ids, [primary.as_str(), related.as_str()]);
    let receipt: Value = write(
        &format!("{url}/v1/issues/{primary}/comments"),
        USER,
        json!({"request_id":Uuid::new_v4(),"base_version":1,"body":"private fixture comment"}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    let updates = read_queue_page(&frames, "tail", receipt["sequence"].as_i64().unwrap());
    assert_eq!(updates.len(), 2);
    for (event, issue, kind) in [
        (&updates[0], &primary, "comment_added"),
        (&updates[1], &related, "blocker_resolution_changed"),
    ] {
        assert_eq!(event["issue_id"], *issue);
        assert_eq!(event["kind"], kind);
        assert_eq!(event["sequence"], receipt["sequence"]);
        assert_eq!(event["membership"], "updated");
        assert_eq!(event["workflow_state"], active);
    }

    install_policy(&url, "");
    let end = queue_high_water(&url);
    let exits = read_queue_page(&frames, "tail", end);
    assert_eq!(exits.len(), 2);
    let mut exited = std::collections::BTreeSet::new();
    for event in &exits {
        let id = event["issue_id"].as_str().unwrap();
        assert_eq!(
            *event,
            json!({"issue_id":id,"sequence":event["sequence"],"membership":"exited"})
        );
        exited.insert(id);
    }
    assert_eq!(
        exited,
        [primary.as_str(), related.as_str()].into_iter().collect()
    );
    for id in [&foreign, &backlog, &terminal] {
        assert!(!json!([&updates, &exits]).to_string().contains(id));
    }
    drop(client);
    stop_activity_server(server);

    let (_server, url) = f.server("");
    let (_client, frames) = actor_queue(&url, &["--snapshot", "--after", &after.to_string()]);
    assert_eq!(queue_frame(&frames)["issues"], json!([]));
    assert_eq!(
        read_queue_page(&frames, "replay", end),
        [updates, exits].concat()
    );
}
