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
    // The one-shot CLI uses the same routed visibility, without broad issue reads.
    let one_shot = named
        .cli()
        .env("SHUNT_API_KEY", &actor)
        .args(["--project", "work/ops", "issue", "queue"])
        .output()
        .unwrap();
    assert!(one_shot.status.success(), "{one_shot:?}");
    let mut result: Value = serde_json::from_slice(&one_shot.stdout).unwrap();
    assert_eq!(
        result["issues"][0].as_object_mut().unwrap().remove("title"),
        Some(json!("ops issue one"))
    );
    // The live watch still exposes only routing metadata.
    assert_eq!(result, json!({"issues": snapshot["issues"]}));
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

fn named_queue_high_water(named: &deployment::NamedInstance, actor: &str) -> i64 {
    let mut input = stream_as(&format!("{}/v1/activity", named.url), actor);
    frame(&mut input)["high_water"].as_i64().unwrap()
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
