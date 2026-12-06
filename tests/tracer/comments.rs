use super::activation::imported;
use super::activity::{QUEUE_INITIAL, queue_workflow};
use super::blockers::{issue_activity, new_issue};
use super::declarations::{agent_history, claim_fixture, install_agent_policy, launch_fixture};
use super::quarantine::post;
use super::restore::restore_copy;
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

fn comment_command(url: &str, id: &str) -> Command {
    let mut cmd = command();
    cmd.env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", url)
        .args(["issue", "comment", id]);
    cmd
}

#[test]
fn comment_stdin_and_literal_arguments_round_trip_exactly() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let id = new_issue(&url, "comment input");
    let number = cli(&url, &["show", &id])["number"].to_string();
    let request = Uuid::new_v4().to_string();
    let body = format!("{}\n\n", "é".repeat(2047));
    let path = f.root.path().join("note.txt");
    std::fs::write(&path, &body).unwrap();
    let output = comment_command(&url, &number)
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
        cli(
            &url,
            &[
                "comment",
                &id,
                "--base-version",
                "1",
                "--request-id",
                &request,
                "--body",
                &body,
            ]
        ),
        first
    );

    let mut pipe = Process(
        comment_command(&url, &id)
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

    let at_literal = comment_command(&url, &id)
        .current_dir(f.root.path())
        .args(["--blind", "--body", "@note.txt"])
        .output()
        .unwrap();
    assert!(at_literal.status.success(), "{:?}", at_literal);
    cli(&url, &["comment", &id, "--body=--blind", "--blind"]);
    assert_eq!(
        post(&comments(&url, &id), USER, checked(Uuid::new_v4(), 5, "-")).status(),
        200
    );
    let page = cli(&url, &["comments", &id]);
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
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let id = new_issue(&url, "rejected comment input");
    let before = issue_activity(&url, &id, 0);
    let oversized = format!("{}x", "é".repeat(2048));
    for (body, error) in [
        (b"".as_slice(), "expected nonblank comment text"),
        (b" \n\t", "expected nonblank comment text"),
        (b"text\0", "without NUL"),
        (b"\xff", "must be valid UTF-8"),
        (oversized.as_bytes(), "exceeds 4096 bytes"),
    ] {
        let mut child = Process(
            comment_command(&url, &id)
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
    assert_eq!(cli(&url, &["show", &id])["version"], 1);
    assert_eq!(cli(&url, &["comments", &id])["items"], json!([]));
    assert_eq!(issue_activity(&url, &id, 0), before);
}

#[test]
fn abandoned_response_replays_original_comment_after_later_write_and_restart() {
    let f = Fixture::new();
    let definition = queue_workflow(&f);
    let (server, url) = f.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    select_fixture_definition(&url, &definition);
    let issue = imported(&url, "commented issue");
    select_fixture_workflow(&url, "default", "66978f1f-b3c7-4f83-8af8-a5a69c2b8b0d");
    let other = new_issue(&url, "unrelated issue");
    super::activity::install_policy(
        &url,
        &format!(
            r#"package shunt.routing
destination := {{"kind":"external_actor","actor":"tracer"}} if input.state.id == "{QUEUE_INITIAL}"
"#
        ),
    );
    wait_until(|| {
        let view: Value = http()
            .get(format!("{url}/v1/issues/{issue}/workflow"))
            .bearer_auth(EXTERNAL)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        view["route_decision"].is_string()
    });
    let request = Uuid::new_v4();
    let marker = "First note\nwith private text";
    let body = checked(request, 1, marker).to_string();
    let address = url.strip_prefix("http://").unwrap();
    let mut connection = TcpStream::connect(address).unwrap();
    connection.set_write_timeout(Some(WAIT)).unwrap();
    write!(connection,
        "POST /v1/issues/{issue}/comments HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {USER}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len(),
    ).unwrap();
    // Observe the commit using another connection. The original caller never reads its response.
    wait_until(|| {
        cli(&url, &["comments", &issue])["items"]
            .as_array()
            .unwrap()
            .len()
            == 1
    });
    drop(connection);
    let first = cli(&url, &["comments", &issue])["items"][0].clone();
    assert_eq!(first["body"], marker);
    assert_eq!(first["issue_version"], 2);
    let blind = cli(
        &url,
        &["comment", &issue, "--blind", "--body", "Later note"],
    );
    assert_eq!(blind["issue_version"], 3);
    drop(server);

    let (_server, url) = f.server("");
    let receipt = cli(
        &url,
        &[
            "comment",
            &issue,
            "--base-version",
            "1",
            "--body",
            marker,
            "--request-id",
            &request.to_string(),
        ],
    );
    assert_eq!(
        receipt,
        json!({"issue_version":2,"sequence":first["sequence"]})
    );
    let route = comments(&url, &issue);
    for changed in [
        checked(request, 1, "different text"),
        checked(request, 2, marker),
        json!({"request_id":request,"blind":true,"body":marker}),
    ] {
        assert_eq!(post(&route, USER, changed).status(), 409);
    }
    assert_eq!(
        post(&comments(&url, &other), USER, checked(request, 1, marker)).status(),
        409
    );
    assert_eq!(cli(&url, &["show", &issue])["version"], 3);
    assert_eq!(cli(&url, &["show", &issue])["state_entry_version"], 1);
    assert_eq!(cli(&url, &["show", &other])["version"], 1);
    assert_eq!(
        cli(&url, &["comments", &other]),
        json!({"items":[],"next_after":null})
    );
    let page = cli(&url, &["comments", &issue]);
    assert_eq!(page["items"].as_array().unwrap().len(), 2);
    assert_eq!(page["items"][0], first);
    let events: Vec<_> = issue_activity(&url, &issue, 0)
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
        EXTERNAL,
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
    assert!(cli(&url, &["show", &issue]).get("comments").is_none());
}

#[test]
fn checked_comment_race_and_failed_insert_keep_one_write_per_version() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    let issue = new_issue(&url, "race fixture");
    let route = comments(&url, &issue);
    let barrier = std::sync::Barrier::new(2);
    let outcomes = thread::scope(|scope| {
        let write = |body| {
            barrier.wait();
            post(&route, USER, checked(Uuid::new_v4(), 1, body))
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
            .contains(&format!("GET /v1/issues/{issue}"))
    );
    assert_eq!(cli(&url, &["show", &issue])["version"], 2);
    drop(server);

    Connection::open(&f.db)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_comment BEFORE INSERT ON issue_comments
         BEGIN SELECT RAISE(ABORT, 'fixture comment failure'); END;",
        )
        .unwrap();
    let (server, url) = f.server("");
    let request = checked(Uuid::new_v4(), 2, "atomic attempt");
    let before = issue_activity(&url, &issue, 0);
    assert_eq!(
        post(&comments(&url, &issue), USER, request.clone()).status(),
        500
    );
    assert_eq!(cli(&url, &["show", &issue])["version"], 2);
    assert_eq!(issue_activity(&url, &issue, 0), before);
    assert_eq!(
        cli(&url, &["comments", &issue])["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    drop(server);
    Connection::open(&f.db)
        .unwrap()
        .execute_batch("DROP TRIGGER fail_comment")
        .unwrap();
    let (_server, url) = f.server("");
    let receipt: Value = post(&comments(&url, &issue), USER, request)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(receipt["issue_version"], 3);
    assert_eq!(issue_activity(&url, &issue, 0).len(), before.len() + 1);
}

#[test]
fn comment_bounds_and_pagination_use_issue_version_order() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let id = new_issue(&url, "bounded fixture");
    let route = comments(&url, &id);
    let number = cli(&url, &["show", &id])["number"].as_i64().unwrap();
    assert_eq!(
        http()
            .get(comments(&url, &number.to_string()))
            .bearer_auth(USER)
            .send()
            .unwrap()
            .status(),
        400
    );
    let request = Uuid::new_v4();
    for bad in [" ", "NUL\0byte", &"é".repeat(2049)] {
        assert_eq!(post(&route, USER, checked(request, 1, bad)).status(), 422);
    }
    for bad in [
        json!({"request_id":request,"body":"missing mode"}),
        json!({"request_id":request,"base_version":1,"blind":true,"body":"two modes"}),
        checked(request, 0, "zero version"),
        checked(request, 1, &"x".repeat(32768)),
    ] {
        assert_eq!(post(&route, USER, bad).status(), 422);
    }
    for args in [&[][..], &["--base-version", "1", "--blind"]] {
        let output = command()
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", &url)
            .args(["issue", "comment", &id, "--body", "fixture"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
    }
    assert_eq!(cli(&url, &["show", &id])["version"], 1);
    let largest = "é".repeat(2048);
    assert_eq!(
        post(&route, USER, checked(request, 1, &largest)).status(),
        200
    );
    for n in 0..32 {
        assert_eq!(
            post(
                &route,
                USER,
                json!({"request_id":Uuid::new_v4(),"blind":true,"body":format!("comment {n}")})
            )
            .status(),
            200
        );
    }
    let first = cli(&url, &["comments", &id]);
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
    let tail = cli(&url, &["comments", &id, "--after", "33"]);
    assert_eq!(tail["items"].as_array().unwrap().len(), 1);
    assert_eq!(tail["items"][0]["body"], "comment 31");
    assert_eq!(tail["items"][0]["issue_version"], 34);
    assert!(tail["next_after"].is_null());
    assert_eq!(
        http()
            .get(format!("{route}?after=-1"))
            .bearer_auth(USER)
            .send()
            .unwrap()
            .status(),
        422
    );
}

#[test]
fn owner_comments_select_the_exact_project_and_keep_existing_write_fences() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let local = new_issue(&url, "local issue");
    let configured: Value = http()
        .get(format!("{url}/v1/projects/default/pickup"))
        .bearer_auth(USER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let name = "Ops / Night";
    post(
        &format!("{url}/v1/projects"),
        USER,
        json!({"id":"ops","name":name,"workflow_id":configured["default_workflow_id"],
               "workflow_revision":shunt::workflow::WORKFLOW_REVISION}),
    )
    .error_for_status()
    .unwrap();
    let sibling = issue_cli(&url, Some("ops"), &["create", "--title", "sibling issue"]);
    let sibling = sibling["issue_id"].as_str().unwrap();
    let reference = "ops/1";
    assert_eq!(cli(&url, &["show", reference])["issue_id"], sibling);
    assert_eq!(default_issue_cli(&url, &["show", "1"])["issue_id"], local);

    let default_receipt = cli(&url, &["comment", &local, "--blind", "--body", "local"]);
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
    let receipt = default_issue_cli(&url, &args);
    assert_eq!(receipt["issue_version"], 2);
    args[1] = "1";
    assert_eq!(issue_cli(&url, Some("ops"), &args), receipt);

    let sibling_page = issue_cli(&url, Some("ops"), &["comments", "1"]);
    assert_eq!(
        sibling_page,
        default_issue_cli(&url, &["comments", reference])
    );
    assert_eq!(sibling_page["items"].as_array().unwrap().len(), 1);
    assert_eq!(sibling_page["items"][0]["body"], note);
    assert_eq!(sibling_page["items"][0]["sequence"], receipt["sequence"]);
    assert_eq!(
        issue_cli(&url, Some("ops"), &["comments", "1", "--after", "2"])["items"],
        json!([])
    );
    let local_page = cli(&url, &["comments", &local]);
    assert_eq!(local_page, default_issue_cli(&url, &["comments", "1"]));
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
        comments(&url, sibling),
        format!("{url}/v1/projects/default/issues/{sibling}/comments"),
        format!("{url}/v1/projects/ops/issues/{local}/comments"),
        format!("{url}/v1/projects/auto/issues/1/comments"),
        format!("{url}/v1/projects/ops/issues/999/comments"),
    ] {
        assert_eq!(read(&path, USER).status(), 404);
        assert_eq!(post(&path, USER, retry.clone()).status(), 404);
    }
    for key in [RUNNER, EXTERNAL] {
        assert_eq!(read(&scoped, key).status(), 403);
        assert_eq!(post(&scoped, key, retry.clone()).status(), 403);
    }
    let before = cli(&url, &["show", reference]);
    let stale = post(&scoped, USER, checked(Uuid::new_v4(), 1, "stale"));
    assert_eq!(stale.status(), 409);
    let hint = stale.text().unwrap();
    let recovery = hint
        .strip_prefix("stale issue version. Fetch the current issue with GET ")
        .unwrap();
    assert_eq!(recovery, format!("/v1/projects/ops/issues/{sibling}"));
    let recovered: Value = read(&format!("{url}{recovery}"), USER)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(recovered["issue_id"], sibling);
    assert_eq!(recovered["version"], receipt["issue_version"]);
    assert_eq!(recovered, before);

    let stale_cli = comment_command(&url, reference)
        .args(["--base-version", "1", "--body", "stale CLI"])
        .output()
        .unwrap();
    assert!(!stale_cli.status.success() && stale_cli.stdout.is_empty());
    assert!(String::from_utf8_lossy(&stale_cli.stderr).contains("GET /v1/projects/ops/issues/1"));
    assert_eq!(cli(&url, &["show", reference]), before);
    assert_eq!(cli(&url, &["comments", reference]), sibling_page);

    let edited = command()
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", &url)
        .args([
            "--project",
            "ops",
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
    let history = issue_cli(&url, Some("ops"), &["comment-history", sibling, "2"]);
    assert_eq!(history["items"][0]["body"], note);
    assert_eq!(history["items"][1]["body"], "Corrected sibling note");
    let sibling_page = issue_cli(&url, Some("ops"), &["comments", "1"]);
    assert_eq!(sibling_page["items"][0]["body"], "Corrected sibling note");
    http()
        .put(format!("{url}/v1/projects/ops/pickup"))
        .bearer_auth(USER)
        .json(&json!({"base_revision":1,"paused":true}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    http()
        .put(format!("{url}/v1/projects/ops/archive"))
        .bearer_auth(USER)
        .json(&json!({"base_revision":1,"archived":true}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(post(&scoped, USER, retry).json::<Value>().unwrap(), receipt);
    assert_eq!(
        post(&scoped, USER, checked(Uuid::new_v4(), 2, "archived")).status(),
        409
    );
    let archived = read(&scoped, USER);
    assert_eq!(archived.headers()["cache-control"], "no-store");
    assert_eq!(archived.json::<Value>().unwrap(), sibling_page);
    assert_eq!(cli(&url, &["comments", &local]), local_page);
}

#[test]
fn owner_comments_remain_available_under_restore_hold() {
    let mut f = Fixture::new();
    let (server, url) = f.server("");
    let issue = new_issue(&url, "restore fixture");
    install_agent_policy(&url);
    let (stream, offer) = launch_fixture(&url);
    let key = offer["run_key"].as_str().unwrap();
    let run = offer["run_id"].as_str().unwrap();
    let execution = Uuid::new_v4();
    post(
        &format!("{url}/v1/runs/{run}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    let claim = claim_fixture(&url, run, key, execution);
    let request = json!({"request_id":Uuid::new_v4(),"blind":true,"body":"private restored note"});
    let route = comments(&url, &issue);
    let first: Value = post(&route, USER, request.clone())
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    for role in [key, RUNNER, EXTERNAL] {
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
    let read = http().get(&route).bearer_auth(USER).send().unwrap();
    assert_eq!(read.headers()["cache-control"], "no-store");
    let expected: Value = read.json().unwrap();
    drop(stream);

    f.db = restore_copy(&f, server).join("shunt.sqlite");
    let (_server, url) = f.server("");
    let restore = || {
        http()
            .get(format!("{url}/v1/restore"))
            .bearer_auth(USER)
            .send()
            .unwrap()
            .json::<Value>()
            .unwrap()
    };
    let hold = restore();
    assert!(hold["restore_id"].is_string());
    assert_eq!(cli(&url, &["comments", &issue]), expected);
    let qualified = format!("{url}/v1/projects/default/issues/{issue}/comments");
    assert_eq!(default_issue_cli(&url, &["comments", "1"]), expected);
    let replay: Value = post(&qualified, USER, request)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(replay, first);
    let next = default_issue_cli(
        &url,
        &[
            "comment",
            "1",
            "--blind",
            "--body",
            "observation while held",
        ],
    );
    assert_eq!(
        next["issue_version"].as_i64().unwrap(),
        first["issue_version"].as_i64().unwrap() + 1
    );
    assert_eq!(restore(), hold);
    let historical = agent_history(&url, run);
    assert_eq!(historical["claims"][0]["issue_id"], issue);
    assert_eq!(historical["claims"][0]["id"], claim);
}

#[test]
fn admitted_agent_reads_and_comments_with_exact_authority() {
    let mut f = Fixture::new();
    let (server, url) = f.server("");
    let issue = new_issue(&url, "agent observation target");
    let peer = new_issue(&url, "unclaimed while held");
    install_agent_policy(&url);
    let (stream, offer) = launch_fixture(&url);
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
    assert_eq!(read(&url, &issue, key, &scope).status(), 403);
    assert_eq!(append(&url, &issue, key, &scope, &request).status(), 403);
    for path in ["/v1/issues", history.as_str()] {
        assert_eq!(get(&url, path, key, &scope).status(), 403);
    }
    post(
        &format!("{url}/v1/runs/{run}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();

    let qualified = format!("/v1/projects/default/issues/{issue}/comments");
    assert_eq!(get(&url, &qualified, key, "").status(), 403);
    assert_eq!(
        post(&format!("{url}{qualified}"), key, request.clone()).status(),
        403
    );
    assert_eq!(get(&url, &qualified, USER, &scope).status(), 422);
    assert_eq!(
        post(&format!("{url}{qualified}{scope}"), USER, request.clone()).status(),
        422
    );

    let wrong_run = format!("?run_id={}&execution_id={execution}", Uuid::new_v4());
    let wrong_execution = format!("?run_id={run}&execution_id={}", Uuid::new_v4());
    for (key, scope) in [
        (key, ""),
        (key, wrong_run.as_str()),
        (key, wrong_execution.as_str()),
        (USER, scope.as_str()),
        (RUNNER, scope.as_str()),
        (EXTERNAL, scope.as_str()),
    ] {
        for path in ["/v1/issues", history.as_str()] {
            assert_eq!(get(&url, path, key, scope).status(), 403);
        }
        assert_eq!(read(&url, &issue, key, scope).status(), 403);
        assert_eq!(append(&url, &issue, key, scope, &request).status(), 403);
    }
    for malformed in [
        format!("?run_id={run}"),
        format!("?execution_id={execution}"),
        format!("?run_id=invalid&execution_id={execution}"),
    ] {
        for path in ["/v1/issues", history.as_str()] {
            assert_eq!(get(&url, path, USER, &malformed).status(), 422);
        }
        assert_eq!(read(&url, &issue, USER, &malformed).status(), 422);
        assert_eq!(
            append(&url, &issue, USER, &malformed, &request).status(),
            422
        );
    }
    let missing = Uuid::new_v4().to_string();
    assert_eq!(read(&url, &missing, key, &scope).status(), 404);
    assert_eq!(append(&url, &missing, key, &scope, &request).status(), 404);
    let execution_arg = execution.to_string();
    let agent_env = [
        ("SHUNT_AGENT_RUN", run),
        ("SHUNT_AGENT_EXECUTION", execution_arg.as_str()),
        ("SHUNT_API_KEY", key),
    ];
    let issue_command = |args: &[&str], env: &[(&str, &str)]| {
        let mut cmd = command();
        cmd.env("SHUNT_API_KEY", USER)
            .envs(env.iter().copied())
            .env("SHUNT_SERVER", &url)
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
    let owner = issue_command(&["list", "--limit", "1", "--json"], &[])
        .output()
        .unwrap();
    assert!(owner.status.success(), "{owner:?}");
    let owner: Value = serde_json::from_slice(&owner.stdout).unwrap();
    for page in [&first, &owner] {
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
        let from_http: Value = read(&url, issue, key, &scope)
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
    let owner_view = cli(&url, &["show", &issue]);
    let number = owner_view["number"].to_string();
    assert_eq!(cli(&url, &["show", &number])["issue_id"], issue);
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
    assert_eq!(cli(&url, &["show", &issue])["version"], 1);
    let owner_request_id = Uuid::new_v4();
    let owner_first = checked(owner_request_id, 1, "owner observation");
    let owner_receipt = cli(
        &url,
        &[
            "comment",
            &peer,
            "--base-version",
            "1",
            "--request-id",
            &owner_request_id.to_string(),
            "--body",
            "owner observation",
        ],
    );
    assert_eq!(append(&url, &peer, key, &scope, &owner_first).status(), 409);
    let stale = append(
        &url,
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
            .get(format!("{url}/v1/agents/{run}/queue"))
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
    let auto_page = get(&url, auto, key, &scope);
    assert_eq!(auto_page.status(), 200);
    assert_eq!(auto_page.headers()["cache-control"], "no-store");
    assert_eq!(
        auto_page.json::<Value>().unwrap(),
        agent_cli(&["comments", &issue])
    );
    assert_eq!(get(&url, auto, key, &wrong_run).status(), 403);
    assert_eq!(get(&url, wrong, key, &scope).status(), 404);
    assert_eq!(
        post(&format!("{url}{wrong}{scope}"), key, request.clone()).status(),
        404
    );
    assert_eq!(
        post(&format!("{url}{auto}{scope}"), key, request.clone())
            .json::<Value>()
            .unwrap(),
        receipt
    );
    for (id, receipt, actor) in [(&issue, &receipt, "run"), (&peer, &owner_receipt, "user")] {
        let events = issue_activity(&url, id, 0);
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
    assert_eq!(append(&url, &issue, USER, "", &request).status(), 409);
    let mut changed = request.clone();
    changed["body"] = json!("changed intent");
    assert_eq!(append(&url, &issue, key, &scope, &changed).status(), 409);
    let stale = post(
        &format!("{url}/v1/agents/{run}/claims"),
        key,
        json!({"request":Uuid::new_v4(),"execution_id":execution,"candidate":observed_candidate.unwrap()}),
    );
    assert_eq!(stale.status(), 409);

    let claim = claim_fixture(&url, run, key, execution);
    assert_eq!(cli(&url, &["show", &issue])["claim"]["id"], claim);
    let fresh = json!({"request_id":Uuid::new_v4(),"blind":true,"body":"fresh on claimed issue"});
    assert_eq!(append(&url, &issue, key, &scope, &fresh).status(), 409);
    assert_eq!(agent_cli(&comment_args), receipt);
    let claimed = run_view(&issue);
    let mut expected = observed.clone();
    expected["version"] = receipt["issue_version"].clone();
    expected["claimed"] = json!(true);
    assert_eq!(claimed, expected);
    let proposal: Value = post(
        &format!("{url}/v1/agents/{run}/issues"),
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
    let listed = cli(&url, &["comments", &issue]);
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
    let response = get(&url, &history, key, &scope);
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(response.json::<Value>().unwrap(), run_listed);
    for page in [
        "wrong=1".to_string(),
        format!("run_id={run}"),
        format!("execution_id={execution}"),
    ] {
        let duplicate_or_unknown = format!("{scope}&{page}");
        for path in ["/v1/issues", history.as_str()] {
            assert_eq!(get(&url, path, key, &duplicate_or_unknown).status(), 422);
        }
    }
    assert_eq!(
        get(&url, "/v1/projects/default/issues", key, &scope).status(),
        403
    );
    for version in 2..34 {
        append(
            &url,
            &peer,
            USER,
            "",
            &checked(Uuid::new_v4(), version, "another comment"),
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

    let restored = restore_copy(&f, server);
    let bundle = f.root.path().join("bundle");
    assert!(
        command()
            .args(["backup", "verify"])
            .arg(bundle)
            .status()
            .unwrap()
            .success()
    );
    f.db = restored.join("shunt.sqlite");
    let db = Connection::open(&f.db).unwrap();
    let attributed: (String, Option<String>, Option<String>) = db.query_row(
        "SELECT a.actor,a.run_id,a.claim_id FROM activity a JOIN issue_comments c USING(sequence)
         WHERE a.kind='comment_added' AND c.issue_id=? AND a.sequence=?",
        rusqlite::params![issue, receipt["sequence"].as_i64().unwrap()],
        |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
    ).unwrap();
    assert_eq!(attributed, (run.to_owned(), Some(run.to_owned()), None));
    drop(db);

    let (_server, url) = f.server("");
    assert_eq!(read(&url, &peer, key, &scope).status(), 200);
    assert_eq!(
        append(&url, &peer, key, &scope, &fresh).text().unwrap(),
        "dispatch held after restore"
    );
    assert_eq!(
        append(&url, &issue, key, &scope, &request)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        receipt
    );
    assert_eq!(cli(&url, &["comments", &issue]), listed);
    post(&format!("{url}/v1/agents/{run}/cancel"), USER, Value::Null)
        .error_for_status()
        .unwrap();
    for path in ["/v1/issues", history.as_str()] {
        assert_eq!(get(&url, path, key, &scope).status(), 403);
    }
    assert_eq!(read(&url, &issue, key, &scope).status(), 403);
    assert_eq!(append(&url, &issue, key, &scope, &request).status(), 403);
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
    let mut fixture = Fixture::new();
    let (server, url) = fixture.server("");
    let issue = new_issue(&url, "Correction target");
    let unrelated = new_issue(&url, "Wrong issue");
    let make_key = |file: &str| {
        let path = fixture.root.path().join(file);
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
            USER,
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
            &comments(&url, id),
            who,
            checked(Uuid::new_v4(), 1, body),
        ))
    };
    let original = append(&issue, &author, "Original body");
    assert_eq!(original["issue_version"], 2);
    append(&unrelated, &author, "Another issue's comment");
    let edit_url = format!("{url}/v1/projects/default/issues/1/comments/2");
    let initial = comment_edit(Uuid::new_v4(), 1, "First correction");
    for denied in [USER, &other, RUNNER, EXTERNAL] {
        assert_eq!(send_edit(&edit_url, denied, &initial).status(), 403);
    }
    for denied in [RUNNER, EXTERNAL] {
        assert_eq!(read_history(&edit_url, denied).status(), 403);
    }
    let (rotated, fingerprint) = make_key("writer-rotated.key");
    http()
        .put(format!("{url}/v1/member-keys/default"))
        .bearer_auth(&author)
        .json(&json!({"generation":1,"fingerprint":fingerprint}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(send_edit(&edit_url, &author, &initial).status(), 403);

    let output = command()
        .env("SHUNT_API_KEY", &rotated)
        .env("SHUNT_SERVER", &url)
        .args([
            "issue",
            "comment-edit",
            "default/1",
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
            &format!("{}/2", comments(&url, &unrelated)),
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

    let replay_again = |url: &str| {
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
        assert_eq!(history, cli(url, &["comment-history", "1", "2"]));
        let displayed = cli(url, &["comments", "1"]);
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
    let event = issue_activity(&url, &issue, 0)
        .into_iter()
        .find(|event| event["sequence"] == latest["sequence"])
        .unwrap();
    assert_eq!(event["kind"], "comment_edited");
    assert_eq!(event["actor"], "writer");
    assert_eq!(event["issue_version"], 4);
    assert!(event.get("body").is_none());
    replay_again(&url);

    for (resource, body) in [
        ("pickup", json!({"base_revision":1,"paused":true})),
        ("archive", json!({"base_revision":1,"archived":true})),
    ] {
        http()
            .put(format!("{url}/v1/projects/default/{resource}"))
            .bearer_auth(USER)
            .json(&body)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
    }
    let fresh = comment_edit(Uuid::new_v4(), 3, "New edit while archived");
    assert_eq!(send_edit(&edit_url, &rotated, &fresh).status(), 409);
    replay_again(&url);
    restore::stop_server(server);
    let (server, url) = fixture.server("");
    replay_again(&url);
    fixture.db = restore_copy(&fixture, server).join("shunt.sqlite");
    let db = Connection::open(&fixture.db).unwrap();
    let event: (String, String, i64, i64) = db
        .query_row(
            "SELECT kind,actor,issue_version,comment_version FROM activity WHERE sequence=?",
            [latest["sequence"].as_i64().unwrap()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(event, ("comment_edited".into(), "writer".into(), 4, 2));
    drop(db);
    let (_server, url) = fixture.server("");
    replay_again(&url);
}

#[test]
fn comment_edits_do_not_move_paged_comments_and_history_has_its_own_cursor() {
    let fixture = Fixture::new();
    let (_server, url) = fixture.server("");
    let issue = new_issue(&url, "Paged corrections");
    let path = comments(&url, &issue);
    for index in 1..=33 {
        post(
            &path,
            USER,
            json!({
                "request_id":Uuid::new_v4(),"blind":true,"body":format!("Comment {index}"),
            }),
        )
        .error_for_status()
        .unwrap();
    }
    let page_before = cli(&url, &["comments", &issue]);
    let tail_before = cli(&url, &["comments", &issue, "--after", "33"]);
    assert_eq!(page_before["next_after"], 33);
    let edit_path = format!("{path}/2");
    for revision in 2..=34 {
        let body = format!("Revision {revision}");
        let receipt = comment_json(send_edit(
            &edit_path,
            USER,
            &comment_edit(Uuid::new_v4(), revision - 1, &body),
        ));
        assert_eq!(receipt["revision"], revision);
    }
    let display = cli(&url, &["comments", &issue]);
    assert_eq!(display["next_after"], 33);
    assert_eq!(display["items"][0]["issue_version"], 2);
    assert_eq!(
        display["items"][0]["sequence"],
        page_before["items"][0]["sequence"]
    );
    assert_eq!(display["items"][0]["body"], "Revision 34");
    assert_eq!(display["items"][0]["revision"], 34);
    assert_eq!(
        cli(&url, &["comments", &issue, "--after", "33"]),
        tail_before
    );
    let first = cli(&url, &["comment-history", &issue, "2"]);
    assert_eq!(first["items"].as_array().unwrap().len(), 32);
    assert_eq!(first["items"][0]["body"], "Comment 1");
    assert_eq!(first["items"][31]["body"], "Revision 32");
    assert_eq!(first["next_after"], 32);
    let tail = cli(&url, &["comment-history", &issue, "2", "--after", "32"]);
    assert_eq!(tail["items"].as_array().unwrap().len(), 2);
    assert_eq!(tail["items"][1]["body"], "Revision 34");
    assert!(tail["next_after"].is_null());
}

#[test]
fn run_comment_reader_sees_current_body_without_edit_or_history_access() {
    let fixture = Fixture::new();
    let (_server, url) = fixture.server("");
    let issue = new_issue(&url, "Run comment visibility");
    let path = comments(&url, &issue);
    comment_json(post(
        &path,
        USER,
        checked(Uuid::new_v4(), 1, "Original direct note"),
    ));
    let edit = format!("{path}/2");
    let correction = comment_edit(Uuid::new_v4(), 1, "Corrected direct note");
    comment_json(send_edit(&edit, USER, &correction));
    install_agent_policy(&url);
    let (_stream, offer) = launch_fixture(&url);
    let run = offer["run_id"].as_str().unwrap();
    let key = offer["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    post(
        &format!("{url}/v1/runs/{run}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    let scope = format!("run_id={run}&execution_id={execution}");
    let page = comment_json(
        http()
            .get(format!("{path}?{scope}"))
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
