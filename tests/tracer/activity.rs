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

pub(super) fn stream_as(route: &str, key: &str) -> BufReader<Response> {
    BufReader::new(read(route, key).error_for_status().unwrap())
}

fn checkpoint(phase: &str, through: i64) -> Value {
    json!({"type":"checkpoint","phase":phase,"through":through})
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

fn action_body(view: &Value) -> Value {
    json!({"base_version":view["version"],"workflow_revision":view["workflow_revision"]})
}

fn workflow_view_as(url: &str, actor: &str, issue: &str) -> Value {
    read(&format!("{url}/v1/issues/{issue}/workflow"), actor)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap()
}

#[test]
fn scoped_subscriber_preserves_related_blocker_event_and_causal_sequence() {
    let root = TempDir::new().unwrap();
    let (server, named) = deployment::NamedInstance::start(root.path(), "work");
    let url = &named.url;
    let actor = activation::named_actor(&named, root.path());
    named.set_policy(1, ALL_ACTOR);
    let blocker = super::blockers::named_new_issue(&named, "private prerequisite");
    let dependent =
        named.issue(&["create", "--title", "dependent", "--blocked-by", &blocker])["issue_id"]
            .as_str()
            .unwrap()
            .to_owned();
    let route = format!("{url}/v1/issues/{dependent}/activity");
    assert_eq!(read(&route, &actor).status(), 403);
    let mut follower = stream_as(&format!("{route}?snapshot=true"), &named.owner);
    let snapshot = frame(&mut follower);
    assert_eq!(snapshot["issue"]["version"], 1);
    let high_water = snapshot["high_water"].as_i64().unwrap();
    assert_eq!(read(&route, &named.owner).status(), 200);
    assert_eq!(read(&route, RUNNER).status(), 403);
    super::blockers::named_complete(&named, &actor, &blocker);
    activation::named_observation(&named, &actor, &dependent);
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

    let (_server, named) = named.reopen();
    let url = &named.url;
    let mut history = stream_as(
        &format!("{url}/v1/issues/{dependent}/activity?after={high_water}"),
        &named.owner,
    );
    assert_eq!(frame(&mut history)["type"], "opened");
    let replay = frame(&mut history);
    assert_eq!(replay["type"], "replay");
    assert_eq!(replay["event"], related);
    let high_water = named_queue_high_water(&named, &actor);
    assert_eq!(
        read(
            &format!(
                "{url}/v1/issues/{dependent}/activity?after={}",
                high_water + 1
            ),
            &named.owner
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
                &named.owner
            )
            .status(),
            status
        );
    }
    let seq = related["sequence"].as_i64().unwrap();
    let mut parent = stream_as(
        &format!("{url}/v1/issues/{blocker}/activity?after={}", seq - 1),
        &named.owner,
    );
    assert_eq!(frame(&mut parent)["type"], "opened");
    let causal = frame(&mut parent);
    assert_eq!(causal["event"]["sequence"], seq);
    assert_eq!(causal["event"]["kind"], "issue_transitioned");
}

#[test]
fn bounded_replay_checkpoints_filtered_pages_and_keeps_time_bounds_out_of_tail() {
    let root = TempDir::new().unwrap();
    let (server, named) = deployment::NamedInstance::start(root.path(), "work");
    let a = super::blockers::named_new_issue(&named, "activity fixture");
    let b = super::blockers::named_new_issue(&named, "unrelated fixture");
    stop_activity_server(server);
    // Seed a long run of unrelated rows with equal timestamps, and one relevant
    // event at the exclusive upper bound. No sleeps or wall-clock comparisons.
    let db = Connection::open(named.database()).unwrap();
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
    let (_server, named) = named.reopen();
    let url = &named.url;
    let route = format!("{url}/v1/issues/{a}/activity");
    let mut sub = stream_as(
        &format!("{route}?snapshot=true&after={after}&since=19&until=20&kind=log_appended"),
        &named.owner,
    );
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
    let mut sub = stream_as(
        &format!(
            "{route}?since=19&until=20&after={first_page}&history_through={historical_sequence}"
        ),
        &named.owner,
    );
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
        named
            .cli()
            .env("SHUNT_PROJECT", "work/default")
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
    let mut resume = stream_as(
        &format!(
            "{route}?since=19&until=20&after={first_page}&history_through={historical_sequence}"
        ),
        &named.owner,
    );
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
        .args(["issue", "watch", id])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn named_watch_command(named: &deployment::NamedInstance, actor: &str, id: &str) -> Command {
    let mut command = named.cli();
    command
        .env("SHUNT_API_KEY", actor)
        .env("SHUNT_PROJECT", "work/default")
        .args(["issue", "watch", id])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn named_watch(
    named: &deployment::NamedInstance,
    actor: &str,
    id: &str,
    options: &[&str],
) -> (Process, mpsc::Receiver<Value>) {
    let mut command = named_watch_command(named, actor, id);
    command.args(options);
    watch_frames(command)
}

pub(super) fn watch_frames(mut command: Command) -> (Process, mpsc::Receiver<Value>) {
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
fn issue_watch_streams_cli_frames_and_resumes_after_server_restart() {
    let root = TempDir::new().unwrap();
    let (mut server, named) = deployment::NamedInstance::start(root.path(), "work");
    let url = &named.url;
    let actor = activation::named_actor(&named, root.path());
    named.set_policy(
        1,
        r#"package shunt.routing
destination := {"kind":"external_actor","actor":"tracer"} if input.issue.task != "after resuming"
"#,
    );
    let issue = super::blockers::named_new_issue(&named, "watch fixture");
    let other = super::blockers::named_new_issue(&named, "unrelated fixture");
    let next =
        |frames: &mpsc::Receiver<Value>| frames.recv_timeout(WAIT).expect("issue watch JSON frame");
    let assert_refused = |mut command: Command, diagnostic: &str, key: &str| {
        let mut denied = Process(command.spawn().unwrap());
        assert!(!denied.wait_for_exit().success());
        let stdout = std::io::read_to_string(denied.0.stdout.take().unwrap()).unwrap();
        let stderr = std::io::read_to_string(denied.0.stderr.take().unwrap()).unwrap();
        assert!(stdout.is_empty(), "{stdout}");
        assert!(stderr.contains(diagnostic), "{stderr}");
        assert!(!stderr.contains(key));
    };
    assert_refused(
        watch_command(&named.origin, &issue, RUNNER),
        "not available for these credentials",
        RUNNER,
    );

    activation::named_observation(&named, &actor, &issue);
    activation::named_observation(&named, &actor, &other);
    let (mut follower, frames) = named_watch(
        &named,
        &named.owner,
        &issue,
        &["--snapshot", "--state", WorkflowStateId::IMPLEMENT.as_str()],
    );
    let mut sse = stream_as(
        &format!(
            "{url}/v1/projects/default/issues/{issue}/activity?snapshot=true&state={}",
            WorkflowStateId::IMPLEMENT.as_str()
        ),
        &named.owner,
    );
    let first = next(&frames);
    assert_eq!(first, frame(&mut sse));
    assert_eq!(first["type"], "snapshot");
    assert_eq!(
        first["issue"]["workflow_state"],
        WorkflowStateId::IMPLEMENT.as_str()
    );
    assert_eq!(first["issue"]["state_entry_version"], 1);
    let starting = first["high_water"].as_i64().unwrap();
    super::blockers::named_complete(&named, &actor, &other);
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

    let (_server, named) = named.reopen();
    let url = &named.url;
    super::blockers::named_complete(&named, &actor, &issue);
    let exit_sequence = starting + 4;
    let resume = before_restart["through"].as_i64().unwrap().to_string();
    let (_client, frames) = named_watch(
        &named,
        &named.owner,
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
    let mut sse = stream_as(
        &format!(
            "{url}/v1/projects/default/issues/{issue}/activity?snapshot=true&state={}&kind=run_assigned&after={resume}&since=-2&until=0&history_through={resume}",
            WorkflowStateId::IMPLEMENT.as_str()
        ),
        &named.owner,
    );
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
    super::blockers::named_new_issue(&named, "after resuming");
    let through = next(&frames);
    assert_eq!(through, checkpoint("tail", exit_sequence + 1));
    assert_eq!(through, frame(&mut sse));
    drop(sse);

    let (resumed, frames) = named_watch(
        &named,
        &named.owner,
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
        &format!("{url}/v1/projects/default/issues/{issue}/activity?snapshot=true&after={ahead}"),
        &named.owner,
    );
    assert_eq!(response.status(), 409);
    assert_eq!(
        response.text().unwrap(),
        "activity cursor ahead of log; request a fresh snapshot"
    );
    let mut rejected = named_watch_command(&named, &named.owner, &issue);
    rejected.args(["--after", &ahead, "--snapshot"]);
    assert_refused(rejected, "HTTP 409", &named.owner);

    let (_client, frames) = named_watch(&named, &named.owner, &issue, &["--snapshot"]);
    let snapshot = next(&frames);
    assert_eq!(snapshot["type"], "snapshot");
    assert_eq!(snapshot["high_water"], high_water);
    assert_eq!(snapshot["issue"]["issue_id"], issue);
    let receipt = named.issue(&[
        "comment",
        &issue,
        "--body",
        "resynchronized watch",
        "--base-version",
        &snapshot["issue"]["version"].to_string(),
    ]);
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
    super::blockers::named_new_issue(&named, "after resuming");
    assert_eq!(next(&frames), checkpoint("tail", through + 1));
}

#[test]
fn integration_watches_routed_issues_only_in_the_selected_project() {
    use super::integration_key::grant_actor_projects_with;

    let root = TempDir::new().unwrap();
    let (_server, named) = deployment::NamedInstance::start(root.path(), "work");
    let url = &named.url;
    let actor = activation::named_actor(&named, root.path());
    for project in ["ops", "peer", "denied"] {
        write(
            &format!("{url}/v1/projects"),
            &named.owner,
            json!({
                "id":project,"name":project,
                "workflow_id":"66978f1f-b3c7-4f83-8af8-a5a69c2b8b0d",
                "workflow_revision":shunt::workflow::WORKFLOW_REVISION
            }),
        )
        .error_for_status()
        .unwrap();
    }
    grant_actor_projects_with(url, &named.owner, "tracer", &["ops", "peer"]);
    named.set_policy(
        1,
        r#"package shunt.routing
destination := {"kind":"external_actor","actor":"tracer"} if input.issue.task != "unrouted"
"#,
    );
    let create = |project, title| {
        let view: Value = write(
            &format!("{url}/v1/projects/{project}/issues"),
            &named.owner,
            json!({"title":title,"request_id":Uuid::new_v4()}),
        )
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
        view["issue_id"].as_str().unwrap().to_owned()
    };
    let assert_routed = |project, issue: &str| {
        wait_until(|| {
            read(
                &format!("{url}/v1/integration/projects/{project}/issues/{issue}/workflow"),
                &actor,
            )
            .status()
                == 200
        });
    };
    let ops = create("ops", "ops issue one");
    let peer = create("peer", "peer issue one");
    let hidden = create("denied", "ungranted project");
    let unrouted = create("ops", "unrouted");
    assert_routed("ops", &ops);
    assert_routed("peer", &peer);

    let watch = |args: &[&str]| {
        let mut command = named.cli();
        command.env("SHUNT_API_KEY", &actor).args(args);
        watch_frames(command)
    };
    let (queue, frames) = watch(&[
        "--project",
        "work/ops",
        "issue",
        "watch",
        "--queue",
        "--snapshot",
    ]);
    let snapshot = queue_frame(&frames);
    assert_eq!(snapshot["issues"].as_array().unwrap().len(), 1);
    assert_eq!(snapshot["issues"][0]["issue_id"], ops);
    assert!(snapshot.get("high_water").is_none());
    let before = snapshot["through"].as_str().unwrap().to_owned();
    drop(queue);

    let (mut single, one_issue) = watch(&["issue", "watch", "work/ops/1", "--snapshot"]);
    let one = queue_frame(&one_issue);
    assert_eq!(one["issue"]["issue_id"], ops);
    let single_token = one["through"].as_str().unwrap();
    let (peer_watch, peer_frames) = watch(&["issue", "watch", "work/peer/1"]);
    assert_eq!(queue_frame(&peer_frames)["issue"]["issue_id"], peer);
    drop(peer_watch);
    for path in [
        "projects/denied/activity".to_owned(),
        format!("projects/denied/issues/{hidden}/activity"),
        format!("projects/ops/issues/{peer}/activity"),
        format!("projects/ops/issues/{unrouted}/activity"),
    ] {
        assert_eq!(
            read(&format!("{url}/v1/{path}"), &actor).status(),
            403,
            "{path}"
        );
    }
    let resume_http = |path, token: &str| {
        http()
            .get(format!("{url}/v1/{path}"))
            .bearer_auth(&actor)
            .header("last-event-id", token)
            .send()
            .unwrap()
    };
    assert_eq!(resume_http("projects/peer/activity", &before).status(), 422);
    assert_eq!(
        resume_http("projects/ops/activity", single_token).status(),
        422
    );
    assert_eq!(
        resume_http("projects/ops/issues/1/activity", &before).status(),
        422
    );
    assert_eq!(
        read(
            &format!("{url}/v1/projects/ops/issues/1/activity?state=anything"),
            &actor
        )
        .status(),
        422
    );

    let later_peer = create("peer", "peer issue two");
    assert_routed("peer", &later_peer);
    let later_ops = create("ops", "ops issue two");
    assert_routed("ops", &later_ops);
    assert_eq!(
        resume_http("projects/ops/issues/3/activity", single_token).status(),
        422
    );
    let (resume, frames) = watch(&[
        "--project",
        "work/ops",
        "issue",
        "watch",
        "--queue",
        "--after",
        &before,
    ]);
    let page = queue_frame(&frames);
    let events = page["events"].as_array().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["issue_id"], later_ops);
    assert_eq!(events[0]["membership"], "entered");
    assert!(events[0].get("sequence").is_none());
    assert!(page.get("high_water").is_none());
    assert!(!page.to_string().contains(&later_peer));

    let route = |id| format!("{url}/v1/integration/projects/ops/issues/{id}");
    let view: Value = read(&format!("{}/workflow", route(&later_ops)), &actor)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    write(
        &format!("{}/transition/complete", route(&later_ops)),
        &actor,
        action_body(&view),
    )
    .error_for_status()
    .unwrap();
    let exit = queue_frame(&frames);
    let events = exit["events"].as_array().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["issue_id"], later_ops);
    assert_eq!(events[0]["membership"], "exited");
    assert_eq!(exit["more"], false);
    drop(resume);

    write(
        &format!("{url}/v1/projects/ops/issues/{ops}/comments"),
        &named.owner,
        json!({"request_id":Uuid::new_v4(),"base_version":1,"body":"do not expose comment text"}),
    )
    .error_for_status()
    .unwrap();
    let update = queue_frame(&one_issue);
    assert_eq!(update["events"][0]["issue_id"], ops);
    assert_eq!(update["events"][0]["membership"], "updated");
    assert!(!update.to_string().contains("do not expose comment text"));
    let (resumed_issue, issue_frames) = watch(&[
        "--project",
        "work/ops",
        "issue",
        "watch",
        &ops,
        "--after",
        single_token,
    ]);
    assert_eq!(queue_frame(&issue_frames)["events"], update["events"]);
    drop(resumed_issue);

    grant_actor_projects_with(url, &named.owner, "tracer", &["peer"]);
    assert!(single.wait_for_exit().success());
    assert_eq!(resume_http("projects/ops/activity", &before).status(), 403);
    assert_eq!(
        resume_http("projects/ops/issues/1/activity", single_token).status(),
        403
    );
    assert_eq!(
        read(&format!("{url}/v1/projects/peer/activity"), &actor).status(),
        200
    );
}

#[test]
fn direct_member_follows_the_selected_issue_through_restart_and_revocation() {
    use super::transitions::Agent;

    let root = TempDir::new().unwrap();
    let (server, named) = deployment::NamedInstance::start(root.path(), "work");
    let url = &named.url;
    let actor = activation::named_actor(&named, root.path());
    named.configure_fixed_runner();
    let origin = &named.origin;
    let prerequisite = super::blockers::named_new_issue(&named, "owner's prerequisite");
    let workflow = Uuid::new_v4();
    let state = Uuid::new_v4().to_string();
    let other_state = Uuid::new_v4().to_string();
    let graph: Value = write(
        &format!("{url}/v1/workflows"),
        &named.owner,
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
        &named.owner,
        json!({"id":"ops","name":"Operations","workflow_id":workflow,"workflow_revision":graph["revision"]}),
    )
    .error_for_status()
    .unwrap();
    let dependent: Value = write(
        &format!("{url}/v1/projects/ops/issues"),
        &named.owner,
        json!({"title":"dependent in ops","request_id":Uuid::new_v4()}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    let issue = dependent["issue_id"].as_str().unwrap();
    assert_eq!(
        super::blockers::set(
            url,
            reqwest::Method::PUT,
            issue,
            &prerequisite,
            &named.owner
        ),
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
    let member_file = root.path().join("watcher.key");
    let proof: Value = serde_json::from_slice(&invoke(
        origin,
        &named.owner,
        &["member", "key", "--key-file", member_file.to_str().unwrap()],
    ))
    .unwrap();
    let member = fs::read_to_string(member_file).unwrap();
    let member = member.trim();
    invoke(
        origin,
        &named.owner,
        &[
            "--instance",
            "work",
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
        snap("default", "1", &named.owner)["issue"]["issue_id"],
        prerequisite
    );
    let selected = snap("ops", "1", member);
    assert_eq!(selected["issue"]["issue_id"], issue);
    assert_eq!(snap("ops", issue, &named.owner)["issue"]["issue_id"], issue);
    for reference in [&prerequisite, &Uuid::new_v4().to_string()] {
        assert_eq!(
            read(&format!("{url}{}", path("ops", reference)), member).status(),
            404
        );
    }
    for denied in [RUNNER, actor.as_str()] {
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
    let (mut follower, frames) = open(&named.origin, "work/ops/1", None);
    let first = next(&frames);
    assert_eq!(first["issue"]["issue_id"], issue);
    assert_eq!(first["issue"]["workflow_state"], state);
    let resume = first["high_water"].as_i64().unwrap();

    let (launch, registration) = named.launch_default_agent();
    let run = Agent::registered(&registration);
    run.start(origin).error_for_status().unwrap();
    let candidates: Vec<Value> = run
        .queue(origin, &run.key)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let candidate = candidates
        .iter()
        .find(|item| item["issue"] == prerequisite)
        .unwrap();
    let claim = run.claim(origin, candidate);
    let current = named.issue(&["show", &prerequisite]);
    run.action(
        origin,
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
        origin,
        &json!({"process":{"status":"exited","code":0,"checkouts":[]}}),
    );
    run.stop(origin, run.execution);
    drop(launch);
    stop_activity_server(server);
    assert!(follower.wait_for_exit().success());

    let (_server, named) = named.reopen();
    let url = &named.url;
    let move_to = |state: &str| {
        let view: Value = read(&format!("{url}/v1/projects/ops/issues/1"), member)
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        invoke(
            &named.origin,
            member,
            &[
                "issue",
                "move",
                "work/ops/1",
                "--state",
                state,
                "--base-version",
                &view["version"].to_string(),
            ],
        );
    };
    move_to(&other_state);
    let (mut follower, frames) = open(&named.origin, "work/ops/1", Some(resume));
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

    invoke(
        &named.origin,
        &named.owner,
        &["--instance", "work", "member", "revoke", "watcher"],
    );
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

fn legacy_queue(
    named: &deployment::NamedInstance,
    key: &str,
    options: &[&str],
) -> BufReader<Response> {
    let mut url = reqwest::Url::parse(&format!("{}/v1/activity", named.url)).unwrap();
    let mut params = url.query_pairs_mut();
    let mut options = options.iter();
    while let Some(flag) = options.next() {
        match *flag {
            "--snapshot" => {
                params.append_pair("snapshot", "true");
            }
            "--after" => {
                params.append_pair("after", options.next().unwrap());
            }
            other => panic!("unknown legacy queue fixture flag {other}"),
        }
    }
    drop(params);
    stream_as(url.as_str(), key)
}

fn read_queue_page(frames: &mut BufReader<Response>, phase: &str, through: i64) -> Vec<Value> {
    let mut events = Vec::new();
    loop {
        let packet = frame(frames);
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

fn named_take(named: &deployment::NamedInstance, actor: &str, issue: &str, action: &str) {
    let observation = activation::named_observation(named, actor, issue);
    write(
        &format!(
            "{}/v1/integration/projects/default/issues/{issue}/transition/{action}",
            named.url
        ),
        actor,
        action_body(&observation),
    )
    .error_for_status()
    .unwrap();
}

fn named_queue_high_water(named: &deployment::NamedInstance, actor: &str) -> i64 {
    let mut input = stream_as(&format!("{}/v1/activity", named.url), actor);
    frame(&mut input)["high_water"].as_i64().unwrap()
}

#[test]
fn comment_replays_at_its_causal_sequence_without_changing_queue_membership() {
    let root = TempDir::new().unwrap();
    let (server, named) = deployment::NamedInstance::start(root.path(), "work");
    let url = &named.url;
    let actor = activation::named_actor(&named, root.path());
    named.set_policy(
        1,
        r#"package shunt.routing

destination := {"kind":"external_actor","actor":"tracer"} if {
    input.issue.task == "commented queue issue"
}

destination := {"kind":"external_actor","actor":"other"} if {
    input.issue.task != "commented queue issue"
}
"#,
    );
    let issue = super::blockers::named_new_issue(&named, "commented queue issue");
    wait_until(|| workflow_view_as(url, &actor, &issue)["route_decision"].is_string());
    let before = workflow_view_as(url, &actor, &issue);
    let mut frames = legacy_queue(&named, &actor, &["--snapshot"]);
    let snapshot = frame(&mut frames);
    assert_eq!(snapshot["issues"][0]["issue_id"], issue);
    let after = snapshot["high_water"].as_i64().unwrap();

    let body = json!({"request_id":Uuid::new_v4(),"base_version":before["version"],
                      "body":"comment body stays private"});
    let append = || -> Value {
        write(
            &format!("{url}/v1/projects/default/issues/{issue}/comments"),
            named.owner.as_str(),
            body.clone(),
        )
        .error_for_status()
        .unwrap()
        .json()
        .unwrap()
    };
    let receipt = append();
    assert_eq!(append(), receipt);
    wait_until(|| workflow_view_as(url, &actor, &issue)["route_decision"].is_string());
    let through = named_queue_high_water(&named, &actor);
    let events = read_queue_page(&mut frames, "tail", through);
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
    let current = workflow_view_as(url, &actor, &issue);
    assert_eq!(current["route_decision"], before["route_decision"]);
    assert_eq!(current["version"], receipt["issue_version"]);
    assert_eq!(
        write(
            &format!("{url}/v1/integration/projects/default/issues/{issue}/transition/complete"),
            actor.as_str(),
            action_body(&before)
        )
        .status(),
        409
    );
    stop_activity_server(server);

    let (_server, named) = named.reopen();
    let url = &named.url;
    let mut frames = legacy_queue(&named, &actor, &["--after", &after.to_string()]);
    assert_eq!(frame(&mut frames)["high_water"], through);
    assert_eq!(read_queue_page(&mut frames, "replay", through), events);

    let edit_task = |task: &str, base: i64| {
        let output = named
            .cli()
            .env("SHUNT_PROJECT", "work/default")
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
        let owner = named.issue(&["show", &issue]);
        owner["version"] == version + 1 && owner["hold_reason"].is_null()
    });
    let end = named_queue_high_water(&named, &actor);
    let tail = read_queue_page(&mut frames, "tail", end);
    assert_eq!(tail.len(), 1);
    assert_eq!(tail[0]["membership"], "exited");
    assert_eq!(tail[0]["issue_id"], issue);
    assert!(workflow_view_as(url, &actor, &issue)["route_decision"].is_null());

    edit_task("commented queue issue", version + 1);
    wait_until(|| {
        let view = workflow_view_as(url, &actor, &issue);
        view["version"] == version + 2 && view["route_decision"].is_string()
    });
    let entered = read_queue_page(&mut frames, "tail", named_queue_high_water(&named, &actor));
    assert_eq!(entered.len(), 1);
    assert_eq!(entered[0]["kind"], "route_entered");
    assert_eq!(entered[0]["membership"], "entered");
    assert_eq!(entered[0]["issue_id"], issue);
    assert_eq!(entered[0]["issue_version"], version + 2);

    let fresh = workflow_view_as(url, &actor, &issue);
    assert_ne!(fresh["route_decision"], current["route_decision"]);
    let action =
        format!("{url}/v1/integration/projects/default/issues/{issue}/transition/complete");
    assert_eq!(
        write(&action, actor.as_str(), action_body(&current)).status(),
        409
    );
    assert_eq!(workflow_view_as(url, &actor, &issue), fresh);
    let completed: Value = write(&action, actor.as_str(), action_body(&fresh))
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(completed["workflow_state"], WorkflowStateId::DONE.as_str());
    assert_eq!(completed["version"], version + 3);
}

#[test]
fn actor_queue_replays_route_withdrawal_at_the_same_issue_version() {
    let root = TempDir::new().unwrap();
    let (server, named) = deployment::NamedInstance::start(root.path(), "work");
    let url = &named.url;
    let actor = activation::named_actor(&named, root.path());
    named.set_policy(1, ALL_ACTOR);
    let issue = super::blockers::named_new_issue(&named, "previous route");
    wait_until(|| workflow_view_as(url, &actor, &issue)["route_decision"].is_string());
    let view = workflow_view_as(url, &actor, &issue);
    let mut frames = legacy_queue(&named, &actor, &["--snapshot"]);
    let mut sse = stream_as(&format!("{url}/v1/activity?snapshot=true"), &actor);
    let snapshot = frame(&mut frames);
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
    named.set_policy(2, "");
    let end = named_queue_high_water(&named, &actor);
    let exit = json!({"sequence":end,"issue_id":issue,"membership":"exited"});
    let packet = frame(&mut frames);
    assert_eq!(packet, json!({"type":"tail","event":exit}));
    assert_eq!(packet, frame(&mut sse));
    let through = frame(&mut frames);
    assert_eq!(through, checkpoint("tail", end));
    assert_eq!(through, frame(&mut sse));
    drop(sse);
    assert_eq!(
        workflow_view_as(url, &actor, &issue)["version"],
        view["version"]
    );
    assert_eq!(
        write(
            &format!("{url}/v1/integration/projects/default/issues/{issue}/transition/complete"),
            actor.as_str(),
            action_body(&view)
        )
        .status(),
        403
    );
    stop_activity_server(server);

    // Publish a new head via the named instance without changing the recorded entry.
    let (_server, named) = named.reopen();
    let url = &named.url;
    let workflow = named.default_scope().workflow.to_string();
    let path = format!("{url}/v1/workflows/{workflow}");
    let mut graph: Value = read(&path, &named.owner)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let prior_revision = graph["revision"].as_u64().unwrap();
    graph["name"] = json!("New starter name");
    let new: Value = http()
        .put(path)
        .bearer_auth(&named.owner)
        .json(&graph)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert!(new["revision"].as_u64().unwrap() > prior_revision);
    assert_eq!(
        workflow_view_as(url, &actor, &issue)["workflow_revision"],
        new["revision"]
    );
    let mut frames = legacy_queue(&named, &actor, &["--snapshot", "--after", "0"]);
    let mut sse = stream_as(&format!("{url}/v1/activity?snapshot=true&after=0"), &actor);
    let snapshot = frame(&mut frames);
    assert_eq!(snapshot["issues"], json!([]));
    assert_eq!(snapshot, frame(&mut sse));
    let published = snapshot["high_water"].as_i64().unwrap();
    assert!(published > end);
    let events = read_queue_page(&mut frames, "replay", published);
    for event in &events {
        assert_eq!(frame(&mut sse), json!({"type":"replay","event":event}));
    }
    assert_eq!(frame(&mut sse), checkpoint("replay", published));
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["kind"], "route_entered");
    assert_eq!(events[0]["workflow_revision"], prior_revision);
    assert_eq!(events[0]["issue_id"], issue);
    assert_eq!(events[1], exit);
}

#[test]
fn actor_queue_only_refreshes_the_matching_dependent_after_blocker_clearance() {
    let root = TempDir::new().unwrap();
    let (_server, named) = deployment::NamedInstance::start(root.path(), "work");
    let url = &named.url;
    let actor = activation::named_actor(&named, root.path());
    named.set_policy(
        1,
        r#"package shunt.routing

destination := {"kind":"external_actor","actor":"tracer"} if {
    input.issue.task != "unrelated actor"
}

destination := {"kind":"external_actor","actor":"other"} if {
    input.issue.task == "unrelated actor"
}
"#,
    );
    let blocker = super::blockers::named_new_issue(&named, "shared blocker");
    let child = |task| {
        named.issue(&["create", "--title", task, "--blocked-by", &blocker])["issue_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let visible = child("actor dependent");
    let hidden = child("unrelated actor");
    wait_until(|| workflow_view_as(url, &actor, &blocker)["route_decision"].is_string());
    assert!(workflow_view_as(url, &actor, &visible)["route_decision"].is_null());
    let mut frames = legacy_queue(&named, &actor, &["--snapshot"]);
    assert_eq!(frame(&mut frames)["issues"].as_array().unwrap().len(), 1);
    super::blockers::named_complete(&named, &actor, &blocker);
    wait_until(|| {
        [&visible, &hidden].into_iter().all(|issue| {
            let view = named.issue(&["show", issue]);
            view["version"] == 2
                && view["hold_reason"].is_null()
                && view["blockers"][0]["complete"] == true
        })
    });
    let end = named_queue_high_water(&named, &actor);
    let events = read_queue_page(&mut frames, "tail", end);
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0]["issue_id"], blocker);
    assert_eq!(events[0]["membership"], "exited");
    assert_eq!(events[1]["issue_id"], visible);
    assert_eq!(events[1]["kind"], "route_entered");
    assert_eq!(events[1]["issue_version"], 2);
    assert!(!json!(events).to_string().contains(&hidden));
    assert!(workflow_view_as(url, &actor, &hidden)["route_decision"].is_null());
    assert_eq!(
        read(
            &format!("{url}/v1/activity?snapshot=true"),
            named.owner.as_str()
        )
        .status(),
        403
    );
}

pub(super) const QUEUE_INITIAL: &str = "013fb7dd-9618-4ddd-90d2-1d66e8dd37a1";
pub(super) const QUEUE_BUILD: &str = "3b9c46dd-26ec-47b5-9bdb-a980d13a2d6e";

pub(super) fn queue_definition() -> Value {
    let terminal = "44934cfd-f589-4a68-bc3b-e586ddb742d2";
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
}

#[test]
fn legacy_actor_queue_replays_after_an_oversized_snapshot() {
    let root = TempDir::new().unwrap();
    let (_server, named) = deployment::NamedInstance::start(root.path(), "work");
    let url = &named.url;
    let actor = activation::named_actor(&named, root.path());
    named.set_policy(
        1,
        &format!(
            r#"package shunt.routing
destination := {{"kind":"any_actor"}} if input.state.id == "{QUEUE_INITIAL}"
"#
        ),
    );
    super::blockers::named_new_issue(&named, "ordinary work outside the queue");
    named.install_default_workflow(queue_definition());
    let api = http();
    let mut expected: std::collections::BTreeSet<String> = (0..130)
        .map(|_| {
            let issue: Value = api
                .post(format!("{url}/v1/projects/default/issues"))
                .bearer_auth(named.owner.as_str())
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
    named_take(&named, &actor, &exited, "activate");
    wait_until(|| {
        read(&format!("{url}/v1/activity?snapshot=true"), actor.as_str()).status() == 409
    });
    assert_eq!(expected.len(), 129);

    let limit = read(&format!("{url}/v1/activity?snapshot=true"), &actor);
    assert_eq!(limit.status(), 409);
    assert_eq!(
        limit.text().unwrap(),
        shunt::activity::ACTOR_SNAPSHOT_LIMIT_CONFLICT
    );
    assert_eq!(
        read(
            &format!(
                "{url}/v1/activity?snapshot=true&state={}&after=9999",
                WorkflowStateId::DONE.as_str()
            ),
            &actor,
        )
        .status(),
        409
    );

    let mut frames = legacy_queue(&named, &actor, &["--after", "0"]);
    let opened = frame(&mut frames);
    assert_eq!(opened["type"], "opened");
    let high_water = opened["high_water"].as_i64().unwrap();
    let mut members = std::collections::BTreeSet::new();
    loop {
        let packet = frame(&mut frames);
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
    let root = TempDir::new().unwrap();
    let (server, named) = deployment::NamedInstance::start(root.path(), "work");
    let actor = activation::named_actor(&named, root.path());
    named.install_default_workflow(queue_definition());
    let issue = named.issue(&["create", "--title", "shared activity fixture"])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    stop_activity_server(server);
    let db = Connection::open(named.database()).unwrap();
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
                p.revision,i.id,'any_actor',NULL,NULL FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id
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
    let (_server, named) = named.reopen();
    let url = &named.url;
    assert_eq!(
        read(&format!("{url}/v1/activity?snapshot=true"), actor.as_str()).status(),
        409
    );
    let mut frames = legacy_queue(&named, &actor, &["--after", &(sequence - 1).to_string()]);
    assert_eq!(
        frame(&mut frames),
        json!({"type":"opened","high_water":sequence})
    );
    let mut received = std::collections::BTreeSet::new();
    for _ in 0..130 {
        let frame = frame(&mut frames);
        assert_eq!(frame["type"], "replay");
        assert_eq!(frame["event"]["sequence"], sequence);
        assert_eq!(frame["event"]["membership"], "updated");
        assert!(received.insert(frame["event"]["issue_id"].as_str().unwrap().to_owned()));
    }
    assert!(received.contains(&issue));
    assert!(!received.contains(hidden));
    assert_eq!(frame(&mut frames), checkpoint("replay", sequence));
}

#[test]
fn canonical_actor_queue_captures_active_primary_and_related_activity() {
    let root = TempDir::new().unwrap();
    let (server, named) = deployment::NamedInstance::start(root.path(), "work");
    let actor = activation::named_actor(&named, root.path());
    let url = &named.url;
    let backlog_state = Uuid::new_v4();
    let definition = json!({
        "id":Uuid::new_v4(),"name":"Backlog fixture","revision":31,
        "initial_state_id":backlog_state,
        "states":[{"id":backlog_state,"name":"Inbox","position":0,"category":"backlog"}],
        "transitions":[]
    });
    named.set_policy(
        1,
        r#"package shunt.routing
destination := {"kind":"external_actor","actor":"other"} if input.issue.task == "foreign actor"
destination := {"kind":"external_actor","actor":"tracer"} if input.issue.task != "foreign actor"
"#,
    );
    let primary = super::blockers::named_new_issue(&named, "canonical primary");
    let related = super::blockers::named_new_issue(&named, "canonical peer");
    let foreign = super::blockers::named_new_issue(&named, "foreign actor");
    let terminal = super::blockers::named_new_issue(&named, "terminal fixture");
    named.install_default_workflow(definition);
    let backlog = named.issue(&["create", "--title", "backlog fixture"])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    super::blockers::named_complete(&named, &actor, &terminal);
    wait_until(|| {
        workflow_view_as(url, &actor, &primary)["route_decision"].is_string()
            && workflow_view_as(url, &actor, &related)["route_decision"].is_string()
            && named.issue(&["show", &foreign])["hold_reason"].is_null()
    });
    let active = workflow_view_as(url, &actor, &primary)["workflow_state"].clone();
    assert!(Uuid::parse_str(active.as_str().unwrap()).is_ok());
    assert_eq!(
        workflow_view_as(url, &actor, &backlog)["workflow_state"],
        json!(backlog_state)
    );
    assert_eq!(
        workflow_view_as(url, &actor, &terminal)["workflow_state"],
        shunt::workflow::WorkflowStateId::DONE.as_str()
    );
    stop_activity_server(server);

    // Emit related facts in the live comment transaction without bumping the
    // peers' versions. This exercises the real SQLite attribution trigger.
    let db = Connection::open(named.database()).unwrap();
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

    let (server, named) = named.reopen();
    let url = &named.url;
    let mut frames = legacy_queue(&named, &actor, &["--snapshot"]);
    let snapshot = frame(&mut frames);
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
        &format!("{url}/v1/projects/default/issues/{primary}/comments"),
        named.owner.as_str(),
        json!({"request_id":Uuid::new_v4(),"base_version":1,"body":"private fixture comment"}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    let updates = read_queue_page(&mut frames, "tail", receipt["sequence"].as_i64().unwrap());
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

    named.set_policy(2, "");
    let end = named_queue_high_water(&named, &actor);
    let exits = read_queue_page(&mut frames, "tail", end);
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
    drop(frames);
    stop_activity_server(server);

    let (_server, named) = named.reopen();
    let mut frames = legacy_queue(
        &named,
        &actor,
        &["--snapshot", "--after", &after.to_string()],
    );
    assert_eq!(frame(&mut frames)["issues"], json!([]));
    assert_eq!(
        read_queue_page(&mut frames, "replay", end),
        [updates, exits].concat()
    );
}
