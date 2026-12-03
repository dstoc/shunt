use super::blockers::{complete, issue_activity, new_issue, run_executor, set};
use super::*;
use reqwest::Method;

fn edit(url: &str, alias: &str, body: Value, key: &str) -> u16 {
    http()
        .post(format!("{url}/v1/issues/{alias}/duplicate"))
        .bearer_auth(key)
        .json(&body)
        .send()
        .unwrap()
        .status()
        .as_u16()
}

pub(super) fn duplicate_cli(url: &str, args: &[&str]) {
    let out = command()
        .env("SHUNT_USER_KEY", USER)
        .args(["--server", url, "issue", "duplicate"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty());
}

fn view(url: &str, id: &str) -> Value {
    cli(url, &["show", id])
}

fn last_sequence(url: &str, id: &str) -> i64 {
    issue_activity(url, id, 0).last().unwrap()["sequence"]
        .as_i64()
        .unwrap()
}

#[test]
fn duplicate_chain_edits_commit_one_scoped_projection_per_changed_issue() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    let root = new_issue(&url, "root");
    let sibling = new_issue(&url, "sibling");
    duplicate_cli(&url, &["add", &sibling, &root]);
    let new_root = new_issue(&url, "new root");
    let request = Uuid::new_v4().to_string();
    let create = [
        "create",
        "--task",
        "middle",
        "--duplicate-of",
        &root,
        "--request-id",
        &request,
    ];
    let middle = cli(&url, &create)["issue_id"].as_str().unwrap().to_owned();
    let leaf = cli(
        &url,
        &["create", "--task", "leaf", "--duplicate-of", &middle],
    )["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let d = cli(
        &url,
        &[
            "create",
            "--task",
            "dependent",
            "--blocked-by",
            &leaf,
            "--blocked-by",
            &middle,
        ],
    )["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let unrelated = new_issue(&url, "untouched");
    let before = view(&url, &d);
    let leaf_before = view(&url, &leaf);
    // Repoint within one canonical group. Direct targets change but D sees identical blocker rows.
    duplicate_cli(&url, &["move", &middle, &root, &sibling]);
    assert_eq!(view(&url, &d), before);
    assert_eq!(view(&url, &leaf), leaf_before);
    let cursor = last_sequence(&url, &middle);
    duplicate_cli(&url, &["move", &middle, &sibling, &new_root]);
    let affected = [&middle, &sibling, &new_root, &d];
    let mut sequence = None;
    for id in affected {
        let events = issue_activity(&url, id, cursor);
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event["actor"], "user");
        assert_eq!(event["issue_id"], *id);
        assert_eq!(event["issue_version"], view(&url, id)["version"]);
        assert_eq!(
            event["kind"],
            if id == &d {
                "blocker_resolution_changed"
            } else {
                "duplicate_changed"
            }
        );
        assert_eq!(
            *sequence.get_or_insert(event["sequence"].clone()),
            event["sequence"]
        );
        for peer in [&leaf, &middle, &sibling, &new_root, &d] {
            if id != peer {
                assert!(!event.to_string().contains(peer));
            }
        }
    }
    let changed = view(&url, &d);
    assert_eq!(
        changed["version"].as_i64().unwrap(),
        before["version"].as_i64().unwrap() + 1
    );
    assert_eq!(
        changed["state_entry_version"],
        before["state_entry_version"]
    );
    for id in [&middle, &leaf] {
        assert!(
            changed["blockers"]
                .as_array()
                .unwrap()
                .contains(&json!({"issue_id":id,"canonical_issue_id":new_root,"complete":false}))
        );
    }
    assert_eq!(view(&url, &leaf), leaf_before);
    let cursor = sequence.unwrap().as_i64().unwrap();
    duplicate_cli(&url, &["move", &middle, &sibling, &new_root]);
    duplicate_cli(&url, &["remove", &middle, &sibling]);
    assert_eq!(
        edit(
            &url,
            &middle,
            json!({"action":"move","from":sibling,"to":root}),
            USER
        ),
        409
    );
    assert_eq!(
        edit(&url, &middle, json!({"action":"add","target":root}), USER),
        409
    );
    assert_eq!(cli(&url, &create)["issue_id"], middle);
    assert!(issue_activity(&url, &middle, cursor).is_empty());
    assert_eq!(view(&url, &middle)["duplicate_of"], new_root);
    let wrong = http()
        .post(format!("{url}/v1/issues"))
        .bearer_auth(USER)
        .json(&json!({"task":"middle","duplicate_of":new_root,"request_id":request}))
        .send()
        .unwrap();
    assert_eq!(wrong.status(), 409);
    complete(&url, &middle);
    assert_eq!(view(&url, &d), changed);
    complete(&url, &new_root);
    let done = view(&url, &d);
    assert_eq!(
        done["version"].as_i64().unwrap(),
        changed["version"].as_i64().unwrap() + 1
    );
    assert_eq!(done["status"], "waiting");
    assert!(
        done["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .all(|b| b["complete"] == true)
    );
    let events = issue_activity(&url, &d, cursor);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["kind"], "blocker_completed");
    assert_eq!(events[0]["sequence"], last_sequence(&url, &new_root));
    assert_eq!(view(&url, &unrelated)["version"], 1);
    drop(server);
    let (_server, url) = f.server("");
    assert_eq!(cli(&url, &create)["issue_id"], middle);
    let restored = view(&url, &d);
    for key in ["blockers", "version", "state_entry_version", "status"] {
        assert_eq!(restored[key], done[key]);
    }
}

#[test]
fn duplicate_mixed_cycles_and_racing_edits_roll_back_the_entire_write() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let (a, b, x, y, t) = (
        new_issue(&url, "A"),
        new_issue(&url, "B"),
        new_issue(&url, "X"),
        new_issue(&url, "Y"),
        new_issue(&url, "T"),
    );
    duplicate_cli(&url, &["add", &a, &x]);
    duplicate_cli(&url, &["add", &b, &y]);
    assert_eq!(set(&url, Method::PUT, &a, &b, USER), 204);
    let before = view(&url, &x)["version"].clone();
    // X and Y are neither endpoint of the blocking relation A -> B.
    assert_eq!(
        edit(&url, &x, json!({"action":"add","target":y}), USER),
        422
    );
    assert_eq!(
        edit(&url, &y, json!({"action":"add","target":a}), USER),
        422
    );
    assert_eq!(
        edit(&url, &x, json!({"action":"add","target":x}), USER),
        422
    );
    assert_eq!(view(&url, &x)["version"], before);
    assert!(view(&url, &x)["duplicate_of"].is_null());
    let id = Uuid::new_v4();
    let create = |blocker: &str| {
        http().post(format!("{url}/v1/issues")).bearer_auth(USER)
        .json(&json!({"request_id":id,"task":"atomic create","duplicate_of":x,"blocked_by":[blocker]})).send().unwrap()
    };
    assert_eq!(create(&a).status(), 422);
    assert_eq!(view(&url, &x)["version"], before);
    assert!(view(&url, &x)["duplicate_of"].is_null());
    assert!(create(&t).status().is_success());

    let cursor = last_sequence(&url, &b);
    let barrier = std::sync::Barrier::new(2);
    let r = new_issue(&url, "R");
    let mv = |to: &str| {
        barrier.wait();
        edit(&url, &b, json!({"action":"move","from":y,"to":to}), USER)
    };
    let mut results = thread::scope(|s| {
        let one = s.spawn(|| mv(&r));
        let two = s.spawn(|| mv(&t));
        [one.join().unwrap(), two.join().unwrap()]
    });
    results.sort();
    assert_eq!(results, [204, 409]);
    assert_eq!(issue_activity(&url, &b, cursor).len(), 1);
    let (u, v) = (new_issue(&url, "U"), new_issue(&url, "V"));
    let mut opposing = thread::scope(|s| {
        let one = s.spawn(|| {
            barrier.wait();
            edit(&url, &u, json!({"action":"add","target":v}), USER)
        });
        let two = s.spawn(|| {
            barrier.wait();
            set(&url, Method::PUT, &v, &u, USER).as_u16()
        });
        [one.join().unwrap(), two.join().unwrap()]
    });
    opposing.sort();
    assert_eq!(opposing, [204, 422]);
}

#[test]
fn duplicate_before_start_fences_delivered_key_and_retarget_can_fence_a_dependent() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    let a = new_issue(&url, "oldest");
    let (_stream, old) = assignment(&url);
    let done = new_issue(&url, "done");
    complete(&url, &done);
    let open = new_issue(&url, "open root");
    for key in [EXTERNAL, RUNNER, old["run_key"].as_str().unwrap()] {
        assert_eq!(
            edit(&url, &a, json!({"action":"add","target":done}), key),
            403
        );
    }
    let cursor = last_sequence(&url, &a);
    duplicate_cli(&url, &["add", &a, &done]);
    let cancelled = view(&url, &a);
    assert_eq!(cancelled["run"]["recovery"], "duplicate_before_start");
    assert_eq!(cancelled["status"], "duplicate");
    assert_eq!(cancelled["strikes"], 0);
    assert!(cancelled["run"]["result"].is_null());
    let rows = issue_activity(&url, &a, cursor);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["run_id"], old["run_id"]);
    let marker = f.root.path().join("unexpected");
    let mut old_executor = run_executor(&url, &old, "touch \"$1\"", &[&marker]);
    assert!(!old_executor.wait_for_exit().success());
    assert!(!marker.exists());
    // Hold the open root on D so D can reserve first. Release before retargeting to avoid a cycle.
    let dependent = cli(
        &url,
        &[
            "create",
            "--task",
            "consumer",
            "--blocked-by",
            &a,
            "--blocks",
            &open,
        ],
    )["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_stream, d_run) = assignment(&url);
    assert_eq!(view(&url, &dependent)["run"]["id"], d_run["run_id"]);
    assert_eq!(set(&url, Method::DELETE, &open, &dependent, USER), 204);
    let cursor = last_sequence(&url, &dependent);
    duplicate_cli(&url, &["move", &a, &done, &open]);
    let held = view(&url, &dependent);
    assert_eq!(held["status"], "blocked");
    assert_eq!(held["strikes"], 0);
    assert_eq!(held["run"]["recovery"], "blocked_before_start");
    assert!(held["run"]["result"].is_null());
    let rows = issue_activity(&url, &dependent, cursor);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["run_id"], d_run["run_id"]);
    assert_eq!(rows[0]["sequence"], last_sequence(&url, &a));
    let mut old_executor = run_executor(&url, &d_run, "touch \"$1\"", &[&marker]);
    assert!(!old_executor.wait_for_exit().success());
    assert!(!marker.exists());
    drop(server);
    let (_server, url) = f.server("");
    assert_eq!(view(&url, &dependent), held);
    duplicate_cli(&url, &["move", &a, &open, &done]);
    complete(&url, &open);
    let (_stream, fresh) = assignment(&url);
    assert_eq!(view(&url, &dependent)["run"]["id"], fresh["run_id"]);
    assert_ne!(fresh["run_id"], d_run["run_id"]);
    // Removing A's pointer reopens the direct blocker before D's fresh attempt starts.
    duplicate_cli(&url, &["remove", &a, &done]);
    assert_eq!(
        view(&url, &dependent)["run"]["recovery"],
        "blocked_before_start"
    );
    let (_stream, again) = assignment(&url);
    assert_eq!(view(&url, &a)["run"]["id"], again["run_id"]);
    assert_ne!(again["run_id"], old["run_id"]);
}

#[test]
fn admitted_alias_keeps_its_report_and_exact_stop_barrier_through_retarget_and_removal() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    let a = new_issue(&url, "admitted");
    let (_stream, assigned) = assignment(&url);
    let started = f.root.path().join("started");
    let release = f.root.path().join("release");
    let script = "cat >/dev/null; touch \"$1\"; for i in $(seq 1 300); do if test -f \"$2\"; then exit 7; fi; sleep 0.05; done; exit 98";
    let mut child = run_executor(&url, &assigned, script, &[&started, &release]);
    let nonce = child.execution_id();
    wait_until(|| started.exists());
    let b = new_issue(&url, "target");
    let c = new_issue(&url, "replacement");
    duplicate_cli(&url, &["add", &a, &b]);
    duplicate_cli(&url, &["move", &a, &b, &c]);
    assert_eq!(view(&url, &a)["status"], "running");
    assert_eq!(view(&url, &a)["run"]["id"], assigned["run_id"]);
    fs::write(release, "go").unwrap();
    assert!(child.wait_for_exit().success());
    let settled = view(&url, &a);
    assert_eq!(settled["status"], "duplicate");
    assert_eq!(settled["run"]["result"]["outcome"], "stalled");
    assert_eq!(settled["run"]["result"]["process"]["code"], 7);
    assert_eq!(settled["run"]["stop_pending"], true);
    duplicate_cli(&url, &["remove", &a, &c]);
    drop(server);
    let (_server, url) = f.server("");
    assert_eq!(view(&url, &a)["run"], settled["run"]);
    let mut stream = assignments(&url);
    let stop = |owner: &str| {
        http()
            .post(format!(
                "{url}/v1/runs/{}/ownership",
                assigned["run_id"].as_str().unwrap()
            ))
            .bearer_auth(RUNNER)
            .json(&json!({"execution_id":owner,"observation":"stopped"}))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
    };
    stop(&Uuid::new_v4().to_string());
    assert_eq!(view(&url, &a)["run"]["stop_pending"], true);
    assert!(view(&url, &b)["run"].is_null());
    stop(&nonce);
    let next = frame(&mut stream);
    assert_eq!(view(&url, &b)["run"]["id"], next["run_id"]);
    assert_eq!(view(&url, &a)["run"]["stop_pending"], false);
    assert_eq!(view(&url, &a)["run"]["result"], settled["run"]["result"]);
}

#[test]
fn retarget_and_unblock_orders_preserve_or_cancel_the_original_claim() {
    for retarget_first in [false, true] {
        let f = Fixture::new();
        let (_server, url) = f.server("");
        let done = new_issue(&url, "original root");
        complete(&url, &done);
        let alias = cli(
            &url,
            &["create", "--task", "alias", "--duplicate-of", &done],
        )["issue_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let d = cli(
            &url,
            &["create", "--task", "dependent", "--blocked-by", &alias],
        )["issue_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let (_stream, run) = assignment(&url);
        let open = new_issue(&url, "replacement root");
        let observed = view(&url, &open)["version"].as_i64().unwrap();
        let transition = || {
            http()
                .post(format!("{url}/v1/issues/{open}/workflow/complete"))
                .bearer_auth(EXTERNAL)
                .json(&json!({"base_version":observed}))
                .send()
                .unwrap()
                .status()
        };
        let retarget = || duplicate_cli(&url, &["move", &alias, &done, &open]);
        if retarget_first {
            retarget();
            assert_eq!(view(&url, &d)["run"]["recovery"], "blocked_before_start");
            assert_eq!(transition(), 409);
            complete(&url, &open);
            let (_stream, next) = assignment(&url);
            assert_ne!(next["run_id"], run["run_id"]);
            assert_eq!(view(&url, &d)["run"]["id"], next["run_id"]);
        } else {
            assert!(transition().is_success());
            retarget();
            assert_eq!(assignment(&url).1, run);
            assert!(view(&url, &d)["run"]["recovery"].is_null());
        }
        let view = view(&url, &d);
        assert_eq!(
            view["blockers"],
            json!([{"issue_id":alias,"canonical_issue_id":open,"complete":true}])
        );
        assert_eq!(view["strikes"], 0);
    }
}

#[test]
fn initial_alias_and_blockers_share_a_receipt_and_keep_the_canonical_run_independent() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let dependent = new_issue(&url, "reserved dependent");
    let (stream, initial) = assignment(&url);
    // Inspect the create transaction before the released slot claims the canonical issue.
    let generation = declarations::generation(stream.get_ref());
    let paused = declarations::declaration(2, "local", &[]);
    assert_eq!(
        declarations::replace(&url, RUNNER, generation, &paused),
        204
    );
    let root = new_issue(&url, "canonical issue");
    let prerequisite = new_issue(&url, "alias prerequisite");
    let cursor = last_sequence(&url, &prerequisite);
    let request = Uuid::new_v4().to_string();
    let args = [
        "create",
        "--task",
        "alias",
        "--request-id",
        &request,
        "--duplicate-of",
        &root,
        "--blocked-by",
        &prerequisite,
        "--blocks",
        &dependent,
    ];
    let alias = cli(&url, &args)["issue_id"].as_str().unwrap().to_owned();
    let primary = issue_activity(&url, &alias, cursor);
    assert_eq!(primary.len(), 1);
    for id in [&root, &prerequisite, &dependent] {
        let rows = issue_activity(&url, id, cursor);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["sequence"], primary[0]["sequence"]);
        if id == &dependent {
            assert_eq!(rows[0]["run_id"], initial["run_id"]);
        } else {
            assert!(rows[0]["run_id"].is_null());
        }
    }
    let held = view(&url, &alias);
    assert_eq!(held["status"], "duplicate");
    assert_eq!(held["hold_reason"], format!("duplicate of {root}"));
    assert_eq!(held["blockers"][0]["canonical_issue_id"], prerequisite);
    assert_eq!(
        view(&url, &dependent)["run"]["recovery"],
        "blocked_before_start"
    );
    assert_eq!(cli(&url, &args)["issue_id"], alias);
    let (_stream, next) = assignment(&url);
    assert_eq!(view(&url, &root)["run"]["id"], next["run_id"]);
    assert!(view(&url, &alias)["run"].is_null());
}

#[test]
fn version_five_create_receipt_and_activity_remain_replayable_after_upgrade() {
    let f = Fixture::new();
    let db = Connection::open(&f.db).unwrap();
    for migration in [
        include_str!("../../src/schema.sql"),
        include_str!("../../src/recovery-schema.sql"),
        include_str!("../../src/workflow-schema.sql"),
        "CREATE TABLE routing_policy (
            singleton INTEGER PRIMARY KEY CHECK(singleton=1),revision INTEGER NOT NULL CHECK(revision>0),
            source TEXT NOT NULL) STRICT; PRAGMA user_version=4;",
        include_str!("../../src/blockers-schema.sql"),
    ] {
        db.execute_batch(migration).unwrap();
    }
    db.execute(
        "INSERT INTO routing_policy VALUES(1,1,?)",
        [include_str!("../../src/default-policy.rego")],
    )
    .unwrap();
    let p = Uuid::new_v4().to_string();
    let d = Uuid::new_v4().to_string();
    let request = Uuid::new_v4().to_string();
    db.execute(
        "INSERT INTO issues(id,request_id,task,version) VALUES(?,?,'P',2)",
        [&p, &Uuid::new_v4().to_string()],
    )
    .unwrap();
    db.execute(
        "INSERT INTO issues(id,request_id,task,initial_links) VALUES(?,?,'D',?)",
        [&d, &request, &json!([[p], []]).to_string()],
    )
    .unwrap();
    db.execute("INSERT INTO issue_blockers VALUES(?,?)", [&d, &p])
        .unwrap();
    db.execute("INSERT INTO activity(sequence,kind,actor,issue_id,workflow_state,issue_version)
        VALUES(1,'issue_created','user',?,'implement',1),(2,'issue_created','user',?,'implement',1)",[&p,&d]).unwrap();
    db.execute(
        "INSERT INTO activity_related VALUES(2,?,'blocking_relations_added','implement',2)",
        [&p],
    )
    .unwrap();
    drop(db);

    let (server, url) = f.server("");
    assert_eq!(
        cli(
            &url,
            &[
                "create",
                "--task",
                "D",
                "--blocked-by",
                &p,
                "--request-id",
                &request
            ]
        )["issue_id"],
        d
    );
    let current = view(&url, &d);
    assert_eq!(
        current["blockers"],
        json!([{"issue_id":p,"canonical_issue_id":p,"complete":false}])
    );
    assert!(current["duplicate_of"].is_null());
    let prior = issue_activity(&url, &p, 1);
    assert_eq!(prior.len(), 1);
    assert_eq!(prior[0]["kind"], "blocking_relations_added");
    assert_eq!(prior[0]["sequence"], 2);
    assert!(prior[0]["run_id"].is_null());
    let target = new_issue(&url, "canonical");
    duplicate_cli(&url, &["add", &p, &target]);
    let after = issue_activity(&url, &d, 2);
    assert_eq!(after.len(), 1);
    assert_eq!(after[0]["sequence"], last_sequence(&url, &p));
    assert_eq!(view(&url, &d)["blockers"][0]["canonical_issue_id"], target);
    drop(server);
    let db = Connection::open(&f.db).unwrap();
    assert_eq!(
        db.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
            .unwrap(),
        19
    );
    assert!(
        db.prepare("PRAGMA foreign_key_check")
            .unwrap()
            .query([])
            .unwrap()
            .next()
            .unwrap()
            .is_none()
    );
}

#[test]
fn sse_deadline_expires_while_keepalives_arrive_without_data() {
    assert_stream_deadline(|url, deadline| sse_stream(url, RUNNER, deadline));
    assert_stream_deadline(|url, deadline| {
        let d = declarations::declaration(1, "local", &[("local-command", "fixed")]);
        BufReader::new(declarations::connect_with_deadline(
            url, RUNNER, &d, deadline,
        ))
    });
}

fn assert_stream_deadline(
    open: impl FnOnce(&str, Duration) -> BufReader<reqwest::blocking::Response>,
) {
    use std::io::{ErrorKind, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    thread::scope(|scope| {
        scope.spawn(|| {
            let end = Instant::now() + Duration::from_secs(4);
            let mut socket = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(error) if error.kind() == ErrorKind::WouldBlock && Instant::now() < end => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("fixture accept: {error}"),
                }
            };
            socket.set_write_timeout(Some(Duration::from_secs(1))).unwrap();
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").unwrap();
            while Instant::now() < end && socket.write_all(b": keepalive\n\n").is_ok() {
                thread::sleep(Duration::from_millis(20));
            }
        });
        let start = Instant::now();
        let stream = open(&url, Duration::from_millis(500));
        let mut comments = 0;
        let error = stream
            .lines()
            .find_map(|line| match line {
                Ok(text) => {
                    assert!(!text.starts_with("data:"));
                    comments += usize::from(text.starts_with(':'));
                    None
                }
                Err(error) => Some(error),
            })
            .expect("stream ended before the request deadline fired");
        assert!(comments >= 2);
        assert!(
            error
                .get_ref()
                .and_then(|e| e.downcast_ref::<reqwest::Error>())
                .is_some_and(|e| e.is_timeout()),
            "{error}"
        );
        assert!(start.elapsed() < Duration::from_secs(3));
    });
}
