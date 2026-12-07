use super::activity::{QUEUE_INITIAL, queue_definition};
use super::blockers::issue_activity_at;
use super::declarations::claim_fixture;
use super::deployment::{NamedInstance, success};
use super::quarantine::post;
use super::restore::stop_server;
use super::*;
use std::fs::File;
use std::io::{Read, Write};
use std::net::TcpStream;

fn comments(url: &str, id: &str) -> String {
    format!("{url}/v1/issues/{id}/comments")
}

fn checked(request_id: Uuid, base: i64, text: &str) -> Value {
    json!({"request_id":request_id,"base_version":base,"body":text})
}

fn named_comment_command(instance: &NamedInstance, id: &str) -> Command {
    let mut cmd = instance.cli();
    cmd.env("SHUNT_PROJECT", "work/default")
        .args(["issue", "comment", id]);
    cmd
}

fn create(instance: &NamedInstance, title: &str) -> String {
    instance.issue(&["create", "--title", title])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn scoped_issue(instance: &NamedInstance, project: &str, args: &[&str]) -> Value {
    success(
        instance
            .cli()
            .env("SHUNT_PROJECT", project)
            .arg("issue")
            .args(args),
    )
}

fn named_comments(url: &str, id: &str) -> String {
    format!("{url}/v1/projects/default/issues/{id}/comments")
}

fn comment_activity(instance: &NamedInstance, issue: &str) -> Vec<Value> {
    issue_activity_at(
        &format!(
            "{}/v1/projects/default/issues/{issue}/activity",
            instance.url
        ),
        0,
        &instance.owner,
    )
}

fn restore_named(
    root: &Path,
    server: Process,
    instance: NamedInstance,
) -> (Process, NamedInstance) {
    stop_server(server);
    let restored = root.join("restored");
    instance.restore_copy(&root.join("bundle"), &restored);
    NamedInstance::open(restored, "work", instance.owner)
}

#[test]
fn comment_stdin_and_literal_arguments_round_trip_exactly() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = instance.owner.as_str();

    let id = create(&instance, "comment input");
    let number = instance.issue(&["show", &id])["number"].to_string();
    let request = Uuid::new_v4().to_string();
    let body = format!("{}\n\n", "é".repeat(2047));
    let path = root.path().join("note.txt");
    std::fs::write(&path, &body).unwrap();
    let output = named_comment_command(&instance, &number)
        .args([
            "--base-version",
            "1",
            "--request-id",
            &request,
            "--body",
            "-",
        ])
        .stdin(File::open(path).unwrap())
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output);
    let first: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(first["issue_version"], 2);
    assert_eq!(
        instance.issue(&[
            "comment",
            &id,
            "--base-version",
            "1",
            "--request-id",
            &request,
            "--body",
            &body,
        ]),
        first
    );

    let mut pipe = Process(
        named_comment_command(&instance, &id)
            .args(["--blind", "--body", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    pipe.0
        .stdin
        .take()
        .unwrap()
        .write_all(b"piped note\n")
        .unwrap();
    assert!(pipe.wait_for_exit().success());

    let at_literal = named_comment_command(&instance, &id)
        .current_dir(root.path())
        .args(["--blind", "--body", "@note.txt"])
        .output()
        .unwrap();
    assert!(at_literal.status.success(), "{:?}", at_literal);
    instance.issue(&["comment", &id, "--body=--blind", "--blind"]);
    assert_eq!(
        post(
            &named_comments(url, &id),
            owner,
            checked(Uuid::new_v4(), 5, "-")
        )
        .status(),
        200
    );
    let page = instance.issue(&["comments", &id]);
    let bodies: Vec<_> = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["body"].as_str().unwrap())
        .collect();
    assert_eq!(bodies, [&body, "piped note\n", "@note.txt", "--blind", "-"]);
}

#[test]
fn stdin_comment_rejects_invalid_input_without_mutating_issue() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");

    let id = create(&instance, "rejected comment input");
    let before = comment_activity(&instance, &id);
    let oversized = format!("{}x", "é".repeat(2048));
    for (body, error) in [
        (b"".as_slice(), "expected nonblank comment text"),
        (b" \n\t", "expected nonblank comment text"),
        (b"text\0", "without NUL"),
        (b"\xff", "must be valid UTF-8"),
        (oversized.as_bytes(), "exceeds 4096 bytes"),
    ] {
        let mut child = Process(
            named_comment_command(&instance, &id)
                .args(["--blind", "--body", "-"])
                .stdin(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut stdin = child.0.stdin.take();
        stdin.as_mut().unwrap().write_all(body).unwrap();
        // Oversized input must fail even if the writer has not closed the pipe.
        if body != oversized.as_bytes() {
            drop(stdin.take());
        }
        assert!(!child.wait_for_exit().success());
        let mut stderr = String::new();
        child
            .0
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        assert!(stderr.contains(error), "{stderr}");
    }
    assert_eq!(instance.issue(&["show", &id])["version"], 1);
    assert_eq!(instance.issue(&["comments", &id])["items"], json!([]));
    assert_eq!(comment_activity(&instance, &id), before);
}

#[test]
fn abandoned_response_replays_original_comment_after_later_write_and_restart() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = instance.owner.as_str();
    let graph = instance.install_default_workflow(queue_definition());
    let issue = create(&instance, "commented issue");
    select_fixture_workflow_as(
        url,
        owner,
        "default",
        "66978f1f-b3c7-4f83-8af8-a5a69c2b8b0d",
    );
    let other = create(&instance, "unrelated issue");
    let actor = activation::named_actor(&instance, root.path());
    instance.set_policy(
        1,
        &format!(
            r#"package shunt.routing
destination := {{"kind":"external_actor","actor":"tracer"}} if input.state.id == "{QUEUE_INITIAL}"
"#
        ),
    );
    assert_eq!(
        activation::named_observation(&instance, &actor, &issue)["workflow_revision"],
        graph["revision"]
    );
    let request = Uuid::new_v4();
    let marker = "First note\nwith private text";
    let body = checked(request, 1, marker).to_string();
    let address = instance.origin.strip_prefix("http://").unwrap();
    let mut connection = TcpStream::connect(address).unwrap();
    connection.set_write_timeout(Some(WAIT)).unwrap();
    write!(connection,
        "POST /instances/work/v1/projects/default/issues/{issue}/comments HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {owner}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len(),
    ).unwrap();
    // Observe the commit using another connection. The original caller never reads its response.
    wait_until(|| {
        instance.issue(&["comments", &issue])["items"]
            .as_array()
            .unwrap()
            .len()
            == 1
    });
    drop(connection);
    let first = instance.issue(&["comments", &issue])["items"][0].clone();
    assert_eq!(first["body"], marker);
    assert_eq!(first["issue_version"], 2);
    let blind = instance.issue(&["comment", &issue, "--blind", "--body", "Later note"]);
    assert_eq!(blind["issue_version"], 3);
    stop_server(server);

    let (_server, instance) = instance.reopen();
    let url = &instance.url;
    let owner = instance.owner.as_str();
    let receipt = instance.issue(&[
        "comment",
        &issue,
        "--base-version",
        "1",
        "--body",
        marker,
        "--request-id",
        &request.to_string(),
    ]);
    assert_eq!(
        receipt,
        json!({"issue_version":2,"sequence":first["sequence"]})
    );
    let route = named_comments(url, &issue);
    for changed in [
        checked(request, 1, "different text"),
        checked(request, 2, marker),
        json!({"request_id":request,"blind":true,"body":marker}),
    ] {
        assert_eq!(post(&route, owner, changed).status(), 409);
    }
    assert_eq!(
        post(
            &named_comments(url, &other),
            owner,
            checked(request, 1, marker)
        )
        .status(),
        409
    );
    assert_eq!(instance.issue(&["show", &issue])["version"], 3);
    assert_eq!(instance.issue(&["show", &issue])["state_entry_version"], 1);
    assert_eq!(instance.issue(&["show", &other])["version"], 1);
    assert_eq!(
        instance.issue(&["comments", &other]),
        json!({"items":[],"next_after":null})
    );
    let page = instance.issue(&["comments", &issue]);
    assert_eq!(page["items"].as_array().unwrap().len(), 2);
    assert_eq!(page["items"][0], first);
    let events: Vec<_> = comment_activity(&instance, &issue)
        .into_iter()
        .filter(|e| e["kind"] == "comment_added")
        .collect();
    assert_eq!(events.len(), 2);
    for (event, item) in events.iter().zip(page["items"].as_array().unwrap()) {
        for field in ["sequence", "issue_version", "timestamp"] {
            assert_eq!(event[field], item[field]);
        }
        assert_eq!(event["actor"], "user");
        assert_eq!(event["workflow_state"], QUEUE_INITIAL);
        assert!(event["run_id"].is_null());
        assert!(event.get("body").is_none());
        assert!(!event.to_string().contains("private text"));
    }
    let after = first["sequence"].as_i64().unwrap() - 1;
    let mut queue = sse_stream(
        &format!("{url}/v1/activity?state={QUEUE_INITIAL}&kind=comment_added&after={after}"),
        &actor,
        WAIT,
    );
    assert_eq!(frame(&mut queue)["type"], "opened");
    for item in page["items"].as_array().unwrap() {
        let frame = frame(&mut queue);
        assert_eq!(frame["type"], "replay");
        let event = &frame["event"];
        assert_eq!(event["sequence"], item["sequence"]);
        assert_eq!(event["issue_version"], item["issue_version"]);
        assert_eq!(event["kind"], "comment_added");
        assert!(event.get("body").is_none());
        assert!(!event.to_string().contains("private text"));
    }
    assert!(instance.issue(&["show", &issue]).get("comments").is_none());
}

#[test]
fn checked_comment_race_and_failed_insert_keep_one_write_per_version() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = instance.owner.as_str();

    let database = instance.database();
    let issue = create(&instance, "race fixture");
    let route = named_comments(url, &issue);
    let barrier = std::sync::Barrier::new(2);
    let outcomes = thread::scope(|scope| {
        let write = |body| {
            barrier.wait();
            post(&route, owner, checked(Uuid::new_v4(), 1, body))
        };
        let a = scope.spawn(move || write("from A"));
        let b = scope.spawn(move || write("from B"));
        [a.join().unwrap(), b.join().unwrap()]
    });
    let mut statuses = outcomes
        .iter()
        .map(|r| r.status().as_u16())
        .collect::<Vec<_>>();
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 409]);
    let stale = outcomes.into_iter().find(|r| r.status() == 409).unwrap();
    assert!(
        stale
            .text()
            .unwrap()
            .contains(&format!("GET /v1/projects/default/issues/{issue}"))
    );
    assert_eq!(instance.issue(&["show", &issue])["version"], 2);
    stop_server(server);

    Connection::open(&database)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_comment BEFORE INSERT ON issue_comments
         BEGIN SELECT RAISE(ABORT, 'fixture comment failure'); END;",
        )
        .unwrap();
    let (server, instance) = instance.reopen();
    let url = &instance.url;
    let owner = instance.owner.as_str();
    let request = checked(Uuid::new_v4(), 2, "atomic attempt");
    let before = comment_activity(&instance, &issue);
    assert_eq!(
        post(&named_comments(url, &issue), owner, request.clone()).status(),
        500
    );
    assert_eq!(instance.issue(&["show", &issue])["version"], 2);
    assert_eq!(comment_activity(&instance, &issue), before);
    assert_eq!(
        instance.issue(&["comments", &issue])["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    stop_server(server);
    Connection::open(&database)
        .unwrap()
        .execute_batch("DROP TRIGGER fail_comment")
        .unwrap();
    let (_server, instance) = instance.reopen();
    let url = &instance.url;
    let owner = instance.owner.as_str();
    let receipt: Value = post(&named_comments(url, &issue), owner, request)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(receipt["issue_version"], 3);
    assert_eq!(comment_activity(&instance, &issue).len(), before.len() + 1);
}

#[test]
fn comment_bounds_and_pagination_use_issue_version_order() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = instance.owner.as_str();

    let id = create(&instance, "bounded fixture");
    let route = named_comments(url, &id);
    let origin = &instance.origin;
    let number = instance.issue(&["show", &id])["number"].as_i64().unwrap();
    assert_eq!(
        http()
            .get(comments(origin, &number.to_string()))
            .bearer_auth(owner)
            .send()
            .unwrap()
            .status(),
        404
    );
    let request = Uuid::new_v4();
    for bad in [" ", "NUL\0byte", &"é".repeat(2049)] {
        assert_eq!(post(&route, owner, checked(request, 1, bad)).status(), 422);
    }
    for bad in [
        json!({"request_id":request,"body":"missing mode"}),
        json!({"request_id":request,"base_version":1,"blind":true,"body":"two modes"}),
        checked(request, 0, "zero version"),
        checked(request, 1, &"x".repeat(32768)),
    ] {
        assert_eq!(post(&route, owner, bad).status(), 422);
    }
    for args in [&[][..], &["--base-version", "1", "--blind"]] {
        let output = instance
            .cli()
            .env("SHUNT_PROJECT", "work/default")
            .args(["issue", "comment", &id, "--body", "fixture"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
    }
    assert_eq!(instance.issue(&["show", &id])["version"], 1);
    let largest = "é".repeat(2048);
    assert_eq!(
        post(&route, owner, checked(request, 1, &largest)).status(),
        200
    );
    for n in 0..32 {
        assert_eq!(
            post(
                &route,
                owner,
                json!({"request_id":Uuid::new_v4(),"blind":true,"body":format!("comment {n}")})
            )
            .status(),
            200
        );
    }
    let first = instance.issue(&["comments", &id]);
    let items = first["items"].as_array().unwrap();
    assert_eq!(items.len(), 32);
    assert_eq!(items[0]["body"], largest);
    assert_eq!(first["next_after"], 33);
    assert!(
        items
            .iter()
            .enumerate()
            .all(|(i, row)| row["issue_version"] == i + 2)
    );
    let tail = instance.issue(&["comments", &id, "--after", "33"]);
    assert_eq!(tail["items"].as_array().unwrap().len(), 1);
    assert_eq!(tail["items"][0]["body"], "comment 31");
    assert_eq!(tail["items"][0]["issue_version"], 34);
    assert!(tail["next_after"].is_null());
    assert_eq!(
        http()
            .get(format!("{route}?after=-1"))
            .bearer_auth(owner)
            .send()
            .unwrap()
            .status(),
        422
    );
}

#[test]
fn owner_comments_select_the_exact_project_and_keep_existing_write_fences() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = instance.owner.as_str();

    let origin = &instance.origin;
    let actor = activation::named_actor(&instance, root.path());
    let local = create(&instance, "local issue");
    let configured: Value = http()
        .get(format!("{url}/v1/projects/default/pickup"))
        .bearer_auth(owner)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let name = "Ops / Night";
    post(
        &format!("{url}/v1/projects"),
        owner,
        json!({"id":"ops","name":name,"workflow_id":configured["default_workflow_id"],
               "workflow_revision":shunt::workflow::WORKFLOW_REVISION}),
    )
    .error_for_status()
    .unwrap();
    let sibling = scoped_issue(
        &instance,
        "work/ops",
        &["create", "--title", "sibling issue"],
    );
    let sibling = sibling["issue_id"].as_str().unwrap();
    let reference = "work/ops/1";
    assert_eq!(instance.issue(&["show", reference])["issue_id"], sibling);
    assert_eq!(instance.issue(&["show", "1"])["issue_id"], local);

    let default_receipt = instance.issue(&["comment", &local, "--blind", "--body", "local"]);
    let request = Uuid::new_v4();
    let note = "sibling observation";
    let request_id = request.to_string();
    let mut args = [
        "comment",
        reference,
        "--base-version",
        "1",
        "--request-id",
        &request_id,
        "--body",
        note,
    ];
    let receipt = instance.issue(&args);
    assert_eq!(receipt["issue_version"], 2);
    args[1] = "1";
    assert_eq!(scoped_issue(&instance, "work/ops", &args), receipt);

    let sibling_page = scoped_issue(&instance, "work/ops", &["comments", "1"]);
    assert_eq!(sibling_page, instance.issue(&["comments", reference]));
    assert_eq!(sibling_page["items"].as_array().unwrap().len(), 1);
    assert_eq!(sibling_page["items"][0]["body"], note);
    assert_eq!(sibling_page["items"][0]["sequence"], receipt["sequence"]);
    assert_eq!(
        scoped_issue(&instance, "work/ops", &["comments", "1", "--after", "2"])["items"],
        json!([])
    );
    let local_page = instance.issue(&["comments", &local]);
    assert_eq!(local_page, instance.issue(&["comments", "1"]));
    assert_eq!(local_page["items"].as_array().unwrap().len(), 1);
    assert_eq!(local_page["items"][0]["body"], "local");
    assert_eq!(
        local_page["items"][0]["sequence"],
        default_receipt["sequence"]
    );

    let scoped = format!("{url}/v1/projects/ops/issues/{sibling}/comments");
    let read = |path: &str, key| http().get(path).bearer_auth(key).send().unwrap();
    let retry = checked(request, 1, note);
    for path in [
        comments(origin, sibling),
        format!("{url}/v1/projects/default/issues/{sibling}/comments"),
        format!("{url}/v1/projects/ops/issues/{local}/comments"),
        format!("{url}/v1/projects/auto/issues/1/comments"),
        format!("{url}/v1/projects/ops/issues/999/comments"),
    ] {
        assert_eq!(read(&path, owner).status(), 404);
        assert_eq!(post(&path, owner, retry.clone()).status(), 404);
    }
    for key in [RUNNER, &actor] {
        assert_eq!(read(&scoped, key).status(), 403);
        assert_eq!(post(&scoped, key, retry.clone()).status(), 403);
    }
    let before = instance.issue(&["show", reference]);
    let stale = post(&scoped, owner, checked(Uuid::new_v4(), 1, "stale"));
    assert_eq!(stale.status(), 409);
    let hint = stale.text().unwrap();
    let recovery = hint
        .strip_prefix("stale issue version. Fetch the current issue with GET ")
        .unwrap();
    assert_eq!(recovery, format!("/v1/projects/ops/issues/{sibling}"));
    let recovered: Value = read(&format!("{url}{recovery}"), owner)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(recovered["issue_id"], sibling);
    assert_eq!(recovered["version"], receipt["issue_version"]);
    assert_eq!(recovered, before);

    let stale_cli = instance
        .cli()
        .env("SHUNT_PROJECT", "work/ops")
        .args(["issue", "comment", reference])
        .args(["--base-version", "1", "--body", "stale CLI"])
        .output()
        .unwrap();
    assert!(!stale_cli.status.success() && stale_cli.stdout.is_empty());
    let diagnostic = String::from_utf8_lossy(&stale_cli.stderr);
    assert!(
        diagnostic.contains("GET /instances/work/v1/projects/ops/issues/1"),
        "{diagnostic}"
    );
    assert_eq!(instance.issue(&["show", reference]), before);
    assert_eq!(instance.issue(&["comments", reference]), sibling_page);

    let edited = instance
        .cli()
        .args([
            "--project",
            "work/ops",
            "issue",
            "comment-edit",
            sibling,
            "2",
            "--base-revision",
            "1",
            "--body",
            "Corrected sibling note",
        ])
        .output()
        .unwrap();
    assert!(edited.status.success(), "{edited:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&edited.stdout).unwrap()["revision"],
        2
    );
    let history = scoped_issue(&instance, "work/ops", &["comment-history", sibling, "2"]);
    assert_eq!(history["items"][0]["body"], note);
    assert_eq!(history["items"][1]["body"], "Corrected sibling note");
    let sibling_page = scoped_issue(&instance, "work/ops", &["comments", "1"]);
    assert_eq!(sibling_page["items"][0]["body"], "Corrected sibling note");
    http()
        .put(format!("{url}/v1/projects/ops/pickup"))
        .bearer_auth(owner)
        .json(&json!({"base_revision":1,"paused":true}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    http()
        .put(format!("{url}/v1/projects/ops/archive"))
        .bearer_auth(owner)
        .json(&json!({"base_revision":1,"archived":true}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(
        post(&scoped, owner, retry).json::<Value>().unwrap(),
        receipt
    );
    assert_eq!(
        post(&scoped, owner, checked(Uuid::new_v4(), 2, "archived")).status(),
        409
    );
    let archived = read(&scoped, owner);
    assert_eq!(archived.headers()["cache-control"], "no-store");
    assert_eq!(archived.json::<Value>().unwrap(), sibling_page);
    assert_eq!(instance.issue(&["comments", &local]), local_page);
}

#[test]
fn owner_comments_remain_available_under_restore_hold() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = instance.owner.as_str();

    let issue = create(&instance, "restore fixture");
    instance.configure_fixed_runner();
    let actor = activation::named_actor(&instance, root.path());
    let origin = &instance.origin;
    let (stream, offer) = instance.launch_default_agent();
    let key = offer["run_key"].as_str().unwrap();
    let run = offer["run_id"].as_str().unwrap();
    let execution = Uuid::new_v4();
    post(
        &format!("{origin}/v1/runs/{run}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    let claim = claim_fixture(origin, run, key, execution);
    let request = json!({"request_id":Uuid::new_v4(),"blind":true,"body":"private restored note"});
    let route = named_comments(url, &issue);
    let first: Value = post(&route, owner, request.clone())
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    for role in [key, RUNNER, &actor] {
        assert_eq!(post(&route, role, request.clone()).status(), 403);
        assert_eq!(
            http()
                .get(&route)
                .bearer_auth(role)
                .send()
                .unwrap()
                .status(),
            403
        );
    }
    assert_eq!(http().get(&route).send().unwrap().status(), 403);
    assert_eq!(
        http().post(&route).json(&request).send().unwrap().status(),
        403
    );
    let read = http().get(&route).bearer_auth(owner).send().unwrap();
    assert_eq!(read.headers()["cache-control"], "no-store");
    let expected: Value = read.json().unwrap();
    drop(stream);

    let (_server, instance) = restore_named(root.path(), server, instance);
    let url = &instance.url;
    let owner = instance.owner.as_str();
    let restore = || {
        http()
            .get(format!("{url}/v1/restore"))
            .bearer_auth(owner)
            .send()
            .unwrap()
            .json::<Value>()
            .unwrap()
    };
    let hold = restore();
    assert!(hold["restore_id"].is_string());
    assert_eq!(instance.issue(&["comments", &issue]), expected);
    let qualified = format!("{url}/v1/projects/default/issues/{issue}/comments");
    assert_eq!(instance.issue(&["comments", "1"]), expected);
    let replay: Value = post(&qualified, owner, request)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(replay, first);
    let next = instance.issue(&[
        "comment",
        "1",
        "--blind",
        "--body",
        "observation while held",
    ]);
    assert_eq!(
        next["issue_version"].as_i64().unwrap(),
        first["issue_version"].as_i64().unwrap() + 1
    );
    assert_eq!(restore(), hold);
    let historical = instance.history(run);
    assert_eq!(historical["claims"][0]["issue_id"], issue);
    assert_eq!(historical["claims"][0]["id"], claim);
}

#[test]
fn admitted_agent_reads_and_comments_with_exact_authority() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = instance.owner.as_str();
    let actor = activation::named_actor(&instance, root.path());
    let origin = &instance.origin;

    let issue = create(&instance, "agent observation target");
    let peer = create(&instance, "unclaimed while held");
    instance.configure_fixed_runner();
    let (stream, offer) = instance.launch_default_agent();
    let run = offer["run_id"].as_str().unwrap();
    let key = offer["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    let scope = format!("?run_id={run}&execution_id={execution}");
    let read = |url: &str, issue: &str, key: &str, scope: &str| {
        http()
            .get(format!("{url}/v1/issues/{issue}{scope}"))
            .bearer_auth(key)
            .send()
            .unwrap()
    };
    let append = |url: &str, issue: &str, key: &str, scope: &str, request: &Value| {
        post(
            &format!("{}{scope}", comments(url, issue)),
            key,
            request.clone(),
        )
    };
    let get = |url: &str, path: &str, key: &str, scope: &str| {
        http()
            .get(format!("{url}{path}{scope}"))
            .bearer_auth(key)
            .send()
            .unwrap()
    };
    let history = format!("/v1/issues/{issue}/comments");
    let request_id = Uuid::new_v4();
    let request = checked(request_id, 1, "agent observation");
    assert_eq!(read(origin, &issue, key, &scope).status(), 403);
    assert_eq!(append(origin, &issue, key, &scope, &request).status(), 403);
    for path in ["/v1/issues", history.as_str()] {
        assert_eq!(get(origin, path, key, &scope).status(), 403);
    }
    post(
        &format!("{origin}/v1/runs/{run}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();

    let qualified = format!("/v1/projects/default/issues/{issue}/comments");
    assert_eq!(get(origin, &qualified, key, "").status(), 403);
    assert_eq!(
        post(&format!("{origin}{qualified}"), key, request.clone()).status(),
        403
    );
    assert_eq!(get(url, &qualified, owner, &scope).status(), 422);
    assert_eq!(
        post(&format!("{url}{qualified}{scope}"), owner, request.clone()).status(),
        422
    );

    let wrong_run = format!("?run_id={}&execution_id={execution}", Uuid::new_v4());
    let wrong_execution = format!("?run_id={run}&execution_id={}", Uuid::new_v4());
    for (key, scope) in [
        (key, ""),
        (key, wrong_run.as_str()),
        (key, wrong_execution.as_str()),
    ] {
        for path in ["/v1/issues", history.as_str()] {
            assert_eq!(get(origin, path, key, scope).status(), 403);
        }
        assert_eq!(read(origin, &issue, key, scope).status(), 403);
        assert_eq!(append(origin, &issue, key, scope, &request).status(), 403);
    }
    for denied in [owner, RUNNER, &actor] {
        for path in ["/v1/issues", history.as_str()] {
            assert_eq!(get(origin, path, denied, &scope).status(), 404);
        }
        assert_eq!(read(origin, &issue, denied, &scope).status(), 404);
        assert_eq!(
            append(origin, &issue, denied, &scope, &request).status(),
            404
        );
    }
    for malformed in [
        format!("?run_id={run}"),
        format!("?execution_id={execution}"),
        format!("?run_id=invalid&execution_id={execution}"),
    ] {
        for path in ["/v1/issues", history.as_str()] {
            assert_eq!(get(url, path, owner, &malformed).status(), 422);
        }
        assert_eq!(read(url, &issue, owner, &malformed).status(), 422);
        assert_eq!(
            append(url, &issue, owner, &malformed, &request).status(),
            422
        );
    }
    let missing = Uuid::new_v4().to_string();
    assert_eq!(read(origin, &missing, key, &scope).status(), 404);
    assert_eq!(
        append(origin, &missing, key, &scope, &request).status(),
        404
    );
    let execution_arg = execution.to_string();
    let agent_env = [
        ("SHUNT_AGENT_RUN", run),
        ("SHUNT_AGENT_EXECUTION", execution_arg.as_str()),
        ("SHUNT_API_KEY", key),
    ];
    let issue_command = |args: &[&str], env: &[(&str, &str)]| {
        let mut cmd = command();
        cmd.env("SHUNT_API_KEY", owner)
            .envs(env.iter().copied())
            .env("SHUNT_SERVER", origin)
            .env("SHUNT_PROJECT", "work/default")
            .args(["issue"])
            .args(args);
        cmd
    };
    let agent_cli = |args: &[&str]| {
        let output = issue_command(args, &agent_env).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let first = agent_cli(&["list", "--limit", "1", "--json"]);
    assert_eq!(first["items"].as_array().unwrap().len(), 1);
    assert_eq!(first["items"][0]["issue_id"], issue);
    let help = issue_command(&["list", "--help"], &agent_env)
        .output()
        .unwrap();
    assert!(help.status.success(), "{help:?}");
    let help = String::from_utf8(help.stdout).unwrap();
    let owner_output = issue_command(&["list", "--limit", "1", "--json"], &[])
        .output()
        .unwrap();
    assert!(owner_output.status.success(), "{owner_output:?}");
    let owner_view_page: Value = serde_json::from_slice(&owner_output.stdout).unwrap();
    for page in [&first, &owner_view_page] {
        for object in [page, &page["items"][0]] {
            for field in object.as_object().unwrap().keys() {
                assert!(help.contains(&format!("{field}:")), "{field}: {help}");
            }
        }
    }
    let cursor = first["next_cursor"].as_str().unwrap();
    assert_eq!(
        agent_cli(&["list", "--cursor", cursor, "--json"])["items"][0]["issue_id"],
        peer
    );
    let text = issue_command(&["list", "--number", "1"], &agent_env)
        .output()
        .unwrap();
    assert!(text.status.success(), "{text:?}");
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(
        text.contains("ISSUE UUID") && text.contains(&issue),
        "{text}"
    );
    assert!(
        agent_cli(&["comments", &peer])["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let observed = agent_cli(&["show", &issue]);
    let run_view = |issue: &str| {
        let from_http: Value = read(origin, issue, key, &scope)
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(agent_cli(&["show", issue]), from_http);
        from_http
    };
    assert_eq!(
        observed,
        json!({
            "issue_id": issue,
            "number": 1,
            "title": "agent observation target",
            "description": null,
            "version": 1,
            "workflow_state": shunt::workflow::WorkflowStateId::IMPLEMENT,
            "state_entry_version": 1,
            "workflow_revision": shunt::workflow::WORKFLOW_REVISION,
            "claimed": false,
        })
    );
    assert_eq!(run_view(&issue), observed);
    let owner_view = instance.issue(&["show", &issue]);
    let number = owner_view["number"].to_string();
    assert_eq!(instance.issue(&["show", &number])["issue_id"], issue);
    let denied_cli =
        |args: &[&str], env: &[(&str, &str)]| issue_command(args, env).output().unwrap();
    let wrong_execution = Uuid::new_v4().to_string();
    for env in [
        &agent_env[..1],
        &agent_env[1..2],
        &agent_env[2..],
        &[(agent_env[0].0, ""), agent_env[1], agent_env[2]][..],
        &[agent_env[0], (agent_env[1].0, "invalid"), agent_env[2]],
        &[
            agent_env[0],
            (agent_env[1].0, &wrong_execution),
            agent_env[2],
        ],
    ] {
        for args in [
            &["show", &issue][..],
            &["list", "--json"],
            &["comments", &issue],
            &["comment", &issue, "--blind", "--body", "denied"],
        ] {
            let output = denied_cli(args, env);
            assert!(!output.status.success());
            assert!(output.stdout.is_empty());
        }
    }
    assert_eq!(agent_cli(&["show", &number]), observed);
    assert_eq!(
        agent_cli(&["comments", &number]),
        agent_cli(&["comments", &issue])
    );
    for args in [
        &["show", "999"][..],
        &["comments", "999"],
        &["comment", "999", "--blind", "--body", "denied"],
        &["show", &issue, "--run", run],
    ] {
        let output = denied_cli(args, &agent_env);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains(if args.contains(&"--run") {
            "does not support --run"
        } else {
            "HTTP 404"
        }));
    }
    assert_eq!(instance.issue(&["show", &issue])["version"], 1);
    let owner_request_id = Uuid::new_v4();
    let owner_first = checked(owner_request_id, 1, "owner observation");
    let owner_receipt = instance.issue(&[
        "comment",
        &peer,
        "--base-version",
        "1",
        "--request-id",
        &owner_request_id.to_string(),
        "--body",
        "owner observation",
    ]);
    assert_eq!(
        append(origin, &peer, key, &scope, &owner_first).status(),
        409
    );
    let stale = append(
        origin,
        &peer,
        key,
        &scope,
        &checked(Uuid::new_v4(), 1, "stale version"),
    );
    assert_eq!(stale.status(), 409);
    let hint = stale.text().unwrap();
    assert!(hint.contains("same run_id and execution_id query parameters"));
    for value in [key, run, &execution.to_string()] {
        assert!(!hint.contains(value));
    }

    let queue = || {
        http()
            .get(format!("{origin}/v1/agents/{run}/queue"))
            .bearer_auth(key)
            .query(&[("execution_id", execution)])
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Vec<Value>>()
            .unwrap()
    };
    let mut observed_candidate = None;
    wait_until(|| {
        observed_candidate = queue()
            .into_iter()
            .find(|candidate| candidate["issue"] == issue);
        observed_candidate.is_some()
    });
    let request_id = request_id.to_string();
    let version = observed["version"].to_string();
    let comment_args = [
        "comment",
        &issue,
        "--base-version",
        &version,
        "--request-id",
        &request_id,
        "--body",
        "agent observation",
    ];
    let mut numbered_comment_args = comment_args;
    numbered_comment_args[1] = &number;
    let receipt = agent_cli(&numbered_comment_args);
    assert_eq!(receipt["issue_version"], 2);
    let auto = "/v1/projects/auto/issues/1/comments";
    let wrong = "/v1/projects/other/issues/1/comments";
    let auto_page = get(origin, auto, key, &scope);
    assert_eq!(auto_page.status(), 200);
    assert_eq!(auto_page.headers()["cache-control"], "no-store");
    assert_eq!(
        auto_page.json::<Value>().unwrap(),
        agent_cli(&["comments", &issue])
    );
    assert_eq!(get(origin, auto, key, &wrong_run).status(), 403);
    assert_eq!(get(origin, wrong, key, &scope).status(), 404);
    assert_eq!(
        post(&format!("{origin}{wrong}{scope}"), key, request.clone()).status(),
        404
    );
    assert_eq!(
        post(&format!("{origin}{auto}{scope}"), key, request.clone())
            .json::<Value>()
            .unwrap(),
        receipt
    );
    for (id, receipt, actor) in [(&issue, &receipt, "run"), (&peer, &owner_receipt, "user")] {
        let events = comment_activity(&instance, id);
        let event = events
            .iter()
            .find(|event| event["sequence"] == receipt["sequence"])
            .unwrap();
        assert_eq!(event["kind"], "comment_added");
        assert_eq!(event["actor"], actor);
        assert!(event["run_id"].is_null());
        assert!(event["claim_id"].is_null());
        assert!(!event.to_string().contains(run));
    }
    assert_eq!(
        post(&named_comments(url, &issue), owner, request.clone()).status(),
        409
    );
    let mut changed = request.clone();
    changed["body"] = json!("changed intent");
    assert_eq!(append(origin, &issue, key, &scope, &changed).status(), 409);
    let stale = post(
        &format!("{origin}/v1/agents/{run}/claims"),
        key,
        json!({"request":Uuid::new_v4(),"execution_id":execution,"candidate":observed_candidate.unwrap()}),
    );
    assert_eq!(stale.status(), 409);

    let claim = claim_fixture(origin, run, key, execution);
    assert_eq!(instance.issue(&["show", &issue])["claim"]["id"], claim);
    let fresh = json!({"request_id":Uuid::new_v4(),"blind":true,"body":"fresh on claimed issue"});
    assert_eq!(append(origin, &issue, key, &scope, &fresh).status(), 409);
    assert_eq!(agent_cli(&comment_args), receipt);
    let claimed = run_view(&issue);
    let mut expected = observed.clone();
    expected["version"] = receipt["issue_version"].clone();
    expected["claimed"] = json!(true);
    assert_eq!(claimed, expected);
    let proposal: Value = post(
        &format!("{origin}/v1/agents/{run}/issues"),
        key,
        json!({
            "execution_id": execution,
            "request_id": Uuid::new_v4(),
            "title": "pending observation",
        }),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    let child = proposal["issue_id"].as_str().unwrap();
    assert_eq!(
        run_view(child),
        json!({
            "issue_id": child,
            "number": 3,
            "title": "pending observation",
            "description": null,
            "version": 1,
            "workflow_state": null,
            "state_entry_version": null,
            "workflow_revision": shunt::workflow::WORKFLOW_REVISION,
            "claimed": false,
        })
    );
    let listed = instance.issue(&["comments", &issue]);
    assert_eq!(listed["items"].as_array().unwrap().len(), 1);
    assert_eq!(listed["items"][0]["body"], "agent observation");
    let run_listed = agent_cli(&["comments", &issue]);
    assert_eq!(
        run_listed,
        json!({"items":[{
        "issue_version": listed["items"][0]["issue_version"],
        "timestamp": listed["items"][0]["timestamp"],
        "body": "agent observation"
    }], "next_after": null})
    );
    assert_eq!(listed["items"][0]["sequence"], receipt["sequence"]);
    for (page, env) in [(&listed, &[][..]), (&run_listed, &agent_env[..])] {
        let output = issue_command(&["comments", "--help"], env)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let help = String::from_utf8(output.stdout).unwrap();
        for object in [page, &page["items"][0]] {
            for field in object.as_object().unwrap().keys() {
                assert!(help.contains(&format!("{field}:")), "{field}: {help}");
            }
        }
        assert_eq!(help.contains("sequence: number"), env.is_empty());
    }
    let output = issue_command(&["show", "--help"], &agent_env)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let help = String::from_utf8(output.stdout).unwrap();
    for field in observed.as_object().unwrap().keys() {
        assert!(help.contains(&format!("{field}:")), "{field}: {help}");
    }
    assert!(help.contains("workflow_state: string | null"));
    assert!(help.contains("state_entry_version: number | null"));
    let response = get(origin, &history, key, &scope);
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(response.json::<Value>().unwrap(), run_listed);
    for page in [
        "wrong=1".to_string(),
        format!("run_id={run}"),
        format!("execution_id={execution}"),
    ] {
        let duplicate_or_unknown = format!("{scope}&{page}");
        for path in ["/v1/issues", history.as_str()] {
            assert_eq!(get(origin, path, key, &duplicate_or_unknown).status(), 422);
        }
    }
    assert_eq!(
        get(origin, "/v1/projects/default/issues", key, &scope).status(),
        403
    );
    for version in 2..34 {
        post(
            &named_comments(url, &peer),
            owner,
            checked(Uuid::new_v4(), version, "another comment"),
        )
        .error_for_status()
        .unwrap();
    }
    let page = agent_cli(&["comments", &peer]);
    let entries = page["items"].as_array().unwrap();
    assert_eq!(entries.len(), 32);
    assert!(
        entries
            .iter()
            .map(|row| row["issue_version"].as_i64().unwrap())
            .eq(2..34)
    );
    assert!(entries.iter().all(|row| row.get("sequence").is_none()));
    assert_eq!(page["next_after"], 33);
    let tail = agent_cli(&["comments", &peer, "--after", "33"]);
    assert_eq!(tail["items"].as_array().unwrap().len(), 1);
    assert_eq!(tail["items"][0]["issue_version"], 34);
    assert!(tail["next_after"].is_null());
    drop(stream);

    stop_server(server);
    let snapshot = named_backup::Snapshot::new(root.path(), &instance).unwrap();
    let restored = root.path().join("restored");
    let database = snapshot.verify_and_restore(&restored);
    let db = Connection::open(database).unwrap();
    let attributed: (String, Option<String>, Option<String>) = db.query_row(
        "SELECT a.actor,a.run_id,a.claim_id FROM activity a JOIN issue_comments c USING(sequence)
         WHERE a.kind='comment_added' AND c.issue_id=? AND a.sequence=?",
        rusqlite::params![issue, receipt["sequence"].as_i64().unwrap()],
        |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
    ).unwrap();
    assert_eq!(attributed, (run.to_owned(), Some(run.to_owned()), None));
    drop(db);

    let (_server, instance) = NamedInstance::open(restored, "work", instance.owner);
    let origin = &instance.origin;
    let url = &instance.url;
    let owner = instance.owner.as_str();
    // Held named restores fence admitted run reads and writes, including retries.
    for blocked in [
        read(origin, &peer, key, &scope),
        append(origin, &peer, key, &scope, &fresh),
        append(origin, &issue, key, &scope, &request),
    ] {
        assert_eq!(blocked.status(), 409);
        assert_eq!(blocked.text().unwrap(), "dispatch held after restore");
    }
    assert_eq!(instance.issue(&["comments", &issue]), listed);
    post(&format!("{url}/v1/agents/{run}/cancel"), owner, Value::Null)
        .error_for_status()
        .unwrap();
    super::quarantine::stop(origin, run, &execution.to_string());
    let hold = success(instance.instance_cli().args(["restore", "status"]));
    success(instance.instance_cli().args([
        "restore",
        "activate",
        hold["restore_id"].as_str().unwrap(),
        "--original-fenced",
    ]));
    for path in ["/v1/issues", history.as_str()] {
        assert_eq!(get(origin, path, key, &scope).status(), 403);
    }
    assert_eq!(read(origin, &issue, key, &scope).status(), 403);
    assert_eq!(append(origin, &issue, key, &scope, &request).status(), 403);
}

fn comment_edit(request_id: Uuid, base: i64, body: &str) -> Value {
    json!({"request_id":request_id,"base_revision":base,"body":body})
}

fn send_edit(url: &str, key: &str, request: &Value) -> reqwest::blocking::Response {
    http()
        .patch(url)
        .bearer_auth(key)
        .json(request)
        .send()
        .unwrap()
}

fn read_history(url: &str, key: &str) -> reqwest::blocking::Response {
    http()
        .get(format!("{url}/history"))
        .bearer_auth(key)
        .send()
        .unwrap()
}

fn comment_json(reply: reqwest::blocking::Response) -> Value {
    reply.error_for_status().unwrap().json().unwrap()
}

#[test]
fn comment_edits_follow_author_across_rotation_and_preserve_history_after_restore() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = instance.owner.as_str();

    let actor = activation::named_actor(&instance, root.path());
    let origin = &instance.origin;
    let issue = create(&instance, "Correction target");
    let unrelated = create(&instance, "Wrong issue");
    let make_key = |file: &str| {
        let path = root.path().join(file);
        let output = command()
            .args(["member", "key", "--key-file"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let json: Value = serde_json::from_slice(&output.stdout).unwrap();
        (
            fs::read_to_string(path).unwrap().trim().to_owned(),
            json["fingerprint"].clone(),
        )
    };
    let member = |name, file| {
        let (key, fingerprint) = make_key(file);
        post(
            &format!("{url}/v1/members"),
            owner,
            json!({"id":name,"fingerprint":fingerprint}),
        )
        .error_for_status()
        .unwrap();
        key
    };
    let author = member("writer", "writer.key");
    let other = member("reader", "reader.key");
    let append = |id: &str, who: &str, body: &str| {
        comment_json(post(
            &named_comments(url, id),
            who,
            checked(Uuid::new_v4(), 1, body),
        ))
    };
    let original = append(&issue, &author, "Original body");
    assert_eq!(original["issue_version"], 2);
    append(&unrelated, &author, "Another issue's comment");
    let edit_url = format!("{url}/v1/projects/default/issues/1/comments/2");
    let initial = comment_edit(Uuid::new_v4(), 1, "First correction");
    for denied in [owner, &other, RUNNER, &actor] {
        assert_eq!(send_edit(&edit_url, denied, &initial).status(), 403);
    }
    for denied in [RUNNER, &actor] {
        assert_eq!(read_history(&edit_url, denied).status(), 403);
    }
    let (rotated, fingerprint) = make_key("writer-rotated.key");
    http()
        .put(format!("{origin}/v1/member-keys/default"))
        .bearer_auth(&author)
        .json(&json!({"generation":1,"fingerprint":fingerprint}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(send_edit(&edit_url, &author, &initial).status(), 403);

    let output = command()
        .env("SHUNT_API_KEY", &rotated)
        .env("SHUNT_SERVER", origin)
        .args([
            "issue",
            "comment-edit",
            "work/default/1",
            "2",
            "--base-revision",
            "1",
            "--request-id",
            initial["request_id"].as_str().unwrap(),
            "--body",
            "First correction",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let first: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(first["revision"], 2);
    assert_eq!(first["issue_version"], 3);
    assert_eq!(
        send_edit(
            &format!("{}/2", named_comments(url, &unrelated)),
            &rotated,
            &initial
        )
        .status(),
        409
    );
    for wrong in [
        format!("{url}/v1/projects/missing/issues/{issue}/comments/2"),
        format!("{url}/v1/projects/default/issues/{issue}/comments/999"),
    ] {
        assert_eq!(send_edit(&wrong, &rotated, &initial).status(), 404);
        assert_eq!(read_history(&wrong, &rotated).status(), 404);
    }
    let contenders = [
        comment_edit(Uuid::new_v4(), 2, "Concurrent first candidate"),
        comment_edit(Uuid::new_v4(), 2, "Concurrent second candidate"),
    ];
    let (a, b) = thread::scope(|scope| {
        let a = scope.spawn(|| send_edit(&edit_url, &rotated, &contenders[0]));
        let b = scope.spawn(|| send_edit(&edit_url, &rotated, &contenders[1]));
        (a.join().unwrap(), b.join().unwrap())
    });
    let (winner, latest, rejected) = match a.status().as_u16() {
        200 => (0, comment_json(a), b),
        409 => (1, comment_json(b), a),
        unexpected => panic!("unexpected edit status {unexpected}: {}", a.text().unwrap()),
    };
    assert_eq!(rejected.status(), 409);
    assert_eq!(rejected.text().unwrap(), "stale comment revision");
    assert_eq!(latest["revision"], 3);
    assert_eq!(latest["issue_version"], 4);
    assert_eq!(
        comment_json(send_edit(&edit_url, &rotated, &initial)),
        first
    );
    assert_eq!(
        send_edit(
            &edit_url,
            &rotated,
            &json!({"request_id":initial["request_id"],"base_revision":1,"body":"Changed replay"})
        )
        .status(),
        409
    );

    let replay_again = |instance: &NamedInstance| {
        let url = &instance.url;
        let path = format!("{url}/v1/projects/default/issues/1/comments/2");
        let history = read_history(&path, &other);
        assert_eq!(history.headers()["cache-control"], "no-store");
        let history = comment_json(history);
        let items = history["items"].as_array().unwrap();
        assert_eq!(items.len(), 3);
        for (index, body) in [
            json!("Original body"),
            json!("First correction"),
            contenders[winner]["body"].clone(),
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(items[index]["revision"], index + 1);
            assert_eq!(items[index]["body"], body);
            assert!(items[index].get("actor").is_none());
        }
        assert_eq!(history, instance.issue(&["comment-history", "1", "2"]));
        let displayed = instance.issue(&["comments", "1"]);
        assert_eq!(displayed["items"].as_array().unwrap().len(), 1);
        assert_eq!(displayed["items"][0]["body"], contenders[winner]["body"]);
        assert_eq!(displayed["items"][0]["revision"], 3);
        assert_eq!(displayed["items"][0]["sequence"], original["sequence"]);
        assert_eq!(displayed["items"][0]["issue_version"], 2);
        assert_eq!(
            comment_json(send_edit(&path, &rotated, &contenders[winner])),
            latest
        );
    };
    let event = comment_activity(&instance, &issue)
        .into_iter()
        .find(|event| event["sequence"] == latest["sequence"])
        .unwrap();
    assert_eq!(event["kind"], "comment_edited");
    assert_eq!(event["actor"], "writer");
    assert_eq!(event["issue_version"], 4);
    assert!(event.get("body").is_none());
    replay_again(&instance);

    for (resource, body) in [
        ("pickup", json!({"base_revision":1,"paused":true})),
        ("archive", json!({"base_revision":1,"archived":true})),
    ] {
        http()
            .put(format!("{url}/v1/projects/default/{resource}"))
            .bearer_auth(owner)
            .json(&body)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
    }
    let fresh = comment_edit(Uuid::new_v4(), 3, "New edit while archived");
    assert_eq!(send_edit(&edit_url, &rotated, &fresh).status(), 409);
    replay_again(&instance);
    stop_server(server);
    let (server, instance) = instance.reopen();
    replay_again(&instance);
    let (server, instance) = restore_named(root.path(), server, instance);
    let database = instance.database();
    stop_server(server);
    let db = Connection::open(database).unwrap();
    let event: (String, String, i64, i64) = db
        .query_row(
            "SELECT kind,actor,issue_version,comment_version FROM activity WHERE sequence=?",
            [latest["sequence"].as_i64().unwrap()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(event, ("comment_edited".into(), "writer".into(), 4, 2));
    drop(db);
    let (_server, instance) = instance.reopen();
    replay_again(&instance);
}

#[test]
fn comment_edits_do_not_move_paged_comments_and_history_has_its_own_cursor() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = instance.owner.as_str();

    let issue = create(&instance, "Paged corrections");
    let path = named_comments(url, &issue);
    for index in 1..=33 {
        post(
            &path,
            owner,
            json!({
                "request_id":Uuid::new_v4(),"blind":true,"body":format!("Comment {index}"),
            }),
        )
        .error_for_status()
        .unwrap();
    }
    let page_before = instance.issue(&["comments", &issue]);
    let tail_before = instance.issue(&["comments", &issue, "--after", "33"]);
    assert_eq!(page_before["next_after"], 33);
    let edit_path = format!("{path}/2");
    for revision in 2..=34 {
        let body = format!("Revision {revision}");
        let receipt = comment_json(send_edit(
            &edit_path,
            owner,
            &comment_edit(Uuid::new_v4(), revision - 1, &body),
        ));
        assert_eq!(receipt["revision"], revision);
    }
    let display = instance.issue(&["comments", &issue]);
    assert_eq!(display["next_after"], 33);
    assert_eq!(display["items"][0]["issue_version"], 2);
    assert_eq!(
        display["items"][0]["sequence"],
        page_before["items"][0]["sequence"]
    );
    assert_eq!(display["items"][0]["body"], "Revision 34");
    assert_eq!(display["items"][0]["revision"], 34);
    assert_eq!(
        instance.issue(&["comments", &issue, "--after", "33"]),
        tail_before
    );
    let first = instance.issue(&["comment-history", &issue, "2"]);
    assert_eq!(first["items"].as_array().unwrap().len(), 32);
    assert_eq!(first["items"][0]["body"], "Comment 1");
    assert_eq!(first["items"][31]["body"], "Revision 32");
    assert_eq!(first["next_after"], 32);
    let tail = instance.issue(&["comment-history", &issue, "2", "--after", "32"]);
    assert_eq!(tail["items"].as_array().unwrap().len(), 2);
    assert_eq!(tail["items"][1]["body"], "Revision 34");
    assert!(tail["next_after"].is_null());
}

#[test]
fn run_comment_reader_sees_current_body_without_edit_or_history_access() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = instance.owner.as_str();

    let issue = create(&instance, "Run comment visibility");
    let path = named_comments(url, &issue);
    comment_json(post(
        &path,
        owner,
        checked(Uuid::new_v4(), 1, "Original direct note"),
    ));
    let edit = format!("{path}/2");
    let correction = comment_edit(Uuid::new_v4(), 1, "Corrected direct note");
    comment_json(send_edit(&edit, owner, &correction));
    instance.configure_fixed_runner();
    let origin = &instance.origin;
    let (_stream, offer) = instance.launch_default_agent();
    let run = offer["run_id"].as_str().unwrap();
    let key = offer["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    post(
        &format!("{origin}/v1/runs/{run}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    let scope = format!("run_id={run}&execution_id={execution}");
    let page = comment_json(
        http()
            .get(format!("{}?{scope}", comments(origin, &issue)))
            .bearer_auth(key)
            .send()
            .unwrap(),
    );
    assert_eq!(page["items"][0]["body"], "Corrected direct note");
    assert_eq!(page["items"][0]["issue_version"], 2);
    assert!(
        page["items"][0].get("revision").is_none() && page["items"][0].get("sequence").is_none()
    );
    assert_eq!(read_history(&edit, key).status(), 403);
    assert_eq!(send_edit(&edit, key, &correction).status(), 403);
}
