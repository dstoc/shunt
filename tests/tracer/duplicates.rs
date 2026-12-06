use super::blockers::{
    Agent, actor_complete, actor_observation, assert_no_available_work, complete, issue_activity,
    new_issue, routing, set,
};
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
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", url)
        .args(["issue", "duplicate"])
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
        "--title",
        "middle",
        "--duplicate-of",
        &root,
        "--request-id",
        &request,
    ];
    let middle = cli(&url, &create)["issue_id"].as_str().unwrap().to_owned();
    let leaf = cli(
        &url,
        &["create", "--title", "leaf", "--duplicate-of", &middle],
    )["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let d = cli(
        &url,
        &[
            "create",
            "--title",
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
        .json(&json!({"title":"middle","duplicate_of":new_root,"request_id":request}))
        .send()
        .unwrap();
    assert_eq!(wrong.status(), 409);
    routing(&url, &["new root", "middle"]);
    // The alias is outside normal pickup. Its workflow action cannot stand
    // in for completing the canonical blocker.
    let alias = http()
        .get(format!("{url}/v1/issues/{middle}/workflow"))
        .bearer_auth(EXTERNAL)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .unwrap();
    assert!(alias["route_decision"].is_null());
    assert!(alias["available_actions"].as_array().unwrap().is_empty());
    assert_eq!(view(&url, &d), changed);
    complete(&url, &new_root);
    let expected_version = changed["version"].as_i64().unwrap() + 1;
    wait_until(|| {
        let current = view(&url, &d);
        let blockers = current["blockers"].as_array().unwrap();
        current["version"] == expected_version
            && blockers.len() == 2
            && blockers.iter().all(|blocker| blocker["complete"] == true)
            && current["hold_reason"].is_null()
    });
    let done = view(&url, &d);
    assert_eq!(done["status"], "waiting");
    let events = issue_activity(&url, &d, cursor);
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["kind"], "blocker_completed");
    assert_eq!(events[0]["sequence"], last_sequence(&url, &new_root));
    assert_eq!(events[1]["kind"], "route_entered");
    assert_eq!(events[1]["issue_version"], expected_version);
    assert_eq!(view(&url, &unrelated)["version"], 1);
    super::activity::stop_activity_server(server);
    let (_server, url) = f.server("");
    assert_eq!(cli(&url, &create)["issue_id"], middle);
    let restored = view(&url, &d);
    for key in [
        "blockers",
        "version",
        "state_entry_version",
        "status",
        "hold_reason",
    ] {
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
        .json(&json!({"request_id":id,"title":"atomic create","duplicate_of":x,"blocked_by":[blocker]})).send().unwrap()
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
fn duplicate_and_retarget_fence_observed_candidates_until_canonical_blockers_clear() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    routing(&url, &["closed root", "open root"]);
    let a = new_issue(&url, "oldest");
    let done = new_issue(&url, "closed root");
    complete(&url, &done);
    let open = new_issue(&url, "open root");
    let agent = Agent::start(&url);
    let old = agent.request(agent.candidate(&url, &a));
    for key in [EXTERNAL, RUNNER, agent.key()] {
        assert_eq!(
            edit(&url, &a, json!({"action":"add","target":done}), key),
            403
        );
    }
    let cursor = last_sequence(&url, &a);
    duplicate_cli(&url, &["add", &a, &done]);
    let alias = view(&url, &a);
    assert_eq!(alias["status"], "duplicate");
    assert_eq!(alias["strikes"], 0);
    assert!(alias["claim"].is_null());
    assert_eq!(agent.pickup(&url, old.clone()).status(), 409);
    let rows = issue_activity(&url, &a, cursor);
    let changed = rows
        .iter()
        .find(|row| row["kind"] == "duplicate_changed")
        .unwrap();
    assert!(changed["run_id"].is_null());

    let dependent = cli(
        &url,
        &[
            "create",
            "--title",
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
    assert_eq!(set(&url, Method::DELETE, &open, &dependent, USER), 204);
    let offered = agent.candidate(&url, &dependent);
    let request = agent.request(offered.clone());
    let cursor = last_sequence(&url, &dependent);
    duplicate_cli(&url, &["move", &a, &done, &open]);
    let held = view(&url, &dependent);
    assert_eq!(held["status"], "blocked");
    assert_eq!(held["strikes"], 0);
    assert!(held["claim"].is_null());
    assert_eq!(held["blockers"][0]["canonical_issue_id"], open);
    assert_eq!(agent.pickup(&url, request.clone()).status(), 409);
    let related = issue_activity(&url, &dependent, cursor)
        .into_iter()
        .find(|row| row["kind"] == "blocker_resolution_changed")
        .unwrap();
    assert_eq!(related["sequence"], last_sequence(&url, &a));
    assert!(related["run_id"].is_null());

    duplicate_cli(&url, &["move", &a, &open, &done]);
    complete(&url, &open);
    let fresh = agent.candidate(&url, &dependent);
    assert_ne!(fresh["version"], offered["version"]);
    assert_eq!(agent.pickup(&url, request).status(), 409);
    duplicate_cli(&url, &["remove", &a, &done]);
    assert_eq!(agent.pickup(&url, agent.request(fresh)).status(), 409);
    assert_eq!(view(&url, &dependent)["status"], "blocked");
    assert_eq!(agent.pickup(&url, old).status(), 409);
    agent.claim(&url, &a);
}

#[test]
fn admitted_alias_keeps_its_report_and_exact_stop_barrier_through_retarget_and_removal() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    routing(&url, &[]);
    let a = new_issue(&url, "admitted");
    let agent = Agent::start(&url);
    let claim = agent.claim(&url, &a);
    let b = new_issue(&url, "target");
    let c = new_issue(&url, "replacement");
    duplicate_cli(&url, &["add", &a, &b]);
    duplicate_cli(&url, &["move", &a, &b, &c]);
    assert_eq!(view(&url, &a)["claim"]["id"], claim);
    assert_eq!(view(&url, &a)["claim"]["run_id"], agent.id());
    let report = agent.finish(&url, 7);
    assert_eq!(report["outcome"], "stalled");
    assert_eq!(report["process"]["code"], 7);
    assert_eq!(view(&url, &a)["status"], "duplicate");
    let settled = agent.history(&url);
    assert_eq!(settled["claims"][0]["outcome"], "stalled");
    assert_eq!(settled["stop_pending"], true);
    duplicate_cli(&url, &["remove", &a, &c]);
    super::activity::stop_activity_server(server);
    let (_server, url) = f.server("");
    assert_eq!(agent.history(&url), settled);
    assert_eq!(agent.finish(&url, 7), report);
    quarantine::stop(&url, agent.id(), &Uuid::new_v4().to_string());
    assert_eq!(agent.history(&url)["stop_pending"], true);
    assert_no_available_work(&url);
    assert!(view(&url, &b)["claim"].is_null());
    agent.stop(&url);
    let next = Agent::start(&url);
    next.claim(&url, &b);
    assert_eq!(agent.history(&url)["stop_pending"], false);
    assert_eq!(agent.history(&url)["settlement"], report);
}

#[test]
fn retarget_and_unblock_orders_preserve_live_claims_and_fence_stale_pickup() {
    for retarget_first in [false, true] {
        let f = Fixture::new();
        let (_server, url) = f.server("");
        routing(&url, &["original root", "replacement root"]);
        let done = new_issue(&url, "original root");
        complete(&url, &done);
        let alias = cli(
            &url,
            &["create", "--title", "alias", "--duplicate-of", &done],
        )["issue_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let d = cli(
            &url,
            &["create", "--title", "dependent", "--blocked-by", &alias],
        )["issue_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let agent = Agent::start(&url);
        let offered = agent.candidate(&url, &d);
        let request = agent.request(offered.clone());
        let open = new_issue(&url, "replacement root");
        let observed = actor_observation(&url, &open);
        let retarget = || duplicate_cli(&url, &["move", &alias, &done, &open]);
        let claim = if retarget_first {
            retarget();
            assert_eq!(view(&url, &d)["status"], "blocked");
            assert_eq!(agent.pickup(&url, request.clone()).status(), 409);
            assert_eq!(actor_complete(&url, &open, &observed).status(), 409);
            complete(&url, &open);
            assert_eq!(agent.pickup(&url, request).status(), 409);
            let fresh = agent.candidate(&url, &d);
            assert_ne!(fresh["version"], offered["version"]);
            agent.claim(&url, &d)
        } else {
            let claim: String = agent
                .pickup(&url, request.clone())
                .error_for_status()
                .unwrap()
                .json()
                .unwrap();
            actor_complete(&url, &open, &observed)
                .error_for_status()
                .unwrap();
            retarget();
            assert_eq!(agent.pickup(&url, request).json::<String>().unwrap(), claim);
            assert!(agent.history(&url)["claims"][0]["outcome"].is_null());
            claim
        };
        let view = view(&url, &d);
        assert_eq!(view["claim"]["id"], claim);
        assert_eq!(
            view["blockers"],
            json!([{"issue_id":alias,"canonical_issue_id":open,"complete":true}])
        );
        assert_eq!(view["strikes"], 0);
    }
}

#[test]
fn initial_alias_and_blockers_share_a_receipt_and_keep_the_canonical_claim_independent() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    routing(&url, &[]);
    let dependent = new_issue(&url, "ready dependent");
    let agent = Agent::start(&url);
    let initial = agent.request(agent.candidate(&url, &dependent));
    let root = new_issue(&url, "canonical issue");
    let prerequisite = new_issue(&url, "alias prerequisite");
    agent.candidate(&url, &root);
    agent.candidate(&url, &prerequisite);
    let cursor = last_sequence(&url, &prerequisite);
    let request = Uuid::new_v4().to_string();
    let args = [
        "create",
        "--title",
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
        let related: Vec<_> = rows
            .iter()
            .filter(|row| row["sequence"] == primary[0]["sequence"])
            .collect();
        assert_eq!(related.len(), 1);
        assert!(related[0]["run_id"].is_null());
    }
    let held = view(&url, &alias);
    assert_eq!(held["status"], "duplicate");
    assert_eq!(held["hold_reason"], format!("duplicate of {root}"));
    assert_eq!(held["blockers"][0]["canonical_issue_id"], prerequisite);
    assert_eq!(view(&url, &dependent)["status"], "blocked");
    assert_eq!(agent.pickup(&url, initial).status(), 409);
    assert_eq!(cli(&url, &args)["issue_id"], alias);
    assert_eq!(issue_activity(&url, &alias, cursor), primary);
    let claim = agent.claim(&url, &root);
    assert_eq!(view(&url, &root)["claim"]["id"], claim);
    assert!(view(&url, &alias)["claim"].is_null());
    assert!(
        agent
            .queue(&url)
            .iter()
            .all(|row| row["issue"] != alias && row["issue"] != dependent)
    );
}

#[test]
fn sse_deadline_expires_while_keepalives_arrive_without_data() {
    assert_stream_deadline(|url, deadline| sse_stream(url, RUNNER, deadline));
    assert_stream_deadline(|url, deadline| {
        let d = declarations::declaration(1, "local", &[("local-command", "fixed")]);
        BufReader::new(declarations::connect_work(url, RUNNER, &d, deadline))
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

#[test]
fn run_duplicate_edits_require_claims_for_each_changed_edge() {
    let fixture = Fixture::new();
    let (server, url) = fixture.server("");
    routing(&url, &[]);
    let old = new_issue(&url, "claimed old target");
    let new = new_issue(&url, "new target");
    let unclaimed = new_issue(&url, "unclaimed old target");
    let alias = new_issue(&url, "unclaimed alias");
    let other_alias = new_issue(&url, "another unclaimed alias");
    let claimed_alias = new_issue(&url, "claimed alias");
    let add = json!({"action": "add", "target": unclaimed});
    let qualified = |project: &str| {
        http()
            .post(format!(
                "{url}/v1/projects/{project}/issues/{other_alias}/duplicate"
            ))
            .bearer_auth(USER)
            .json(&add)
            .send()
            .unwrap()
            .status()
    };
    let before = view(&url, &other_alias);
    for (path, target) in [
        ("/v1/issues/5/duplicate".to_owned(), json!(unclaimed)),
        (format!("/v1/issues/{other_alias}/duplicate"), json!("3")),
        (
            format!("/v1/projects/default/issues/{other_alias}/duplicate"),
            json!("default/3"),
        ),
    ] {
        let response = http()
            .post(format!("{url}{path}"))
            .bearer_auth(USER)
            .json(&json!({"action":"add","target":target}))
            .send()
            .unwrap();
        assert_eq!(response.status(), 422);
        assert_eq!(view(&url, &other_alias), before);
    }
    assert_eq!(qualified("default"), 204);
    let after = view(&url, &other_alias);
    assert_eq!(after["duplicate_of"], unclaimed);
    assert_eq!(
        after["version"].as_i64(),
        before["version"].as_i64().map(|v| v + 1)
    );
    assert_eq!(qualified("default"), 204);
    assert_eq!(view(&url, &other_alias), after);

    let owner = |args: &[&str]| {
        let output = command()
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", &url)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let project = owner(&["project", "show"]);
    owner(&[
        "project",
        "create",
        "ops",
        "--name",
        "Ops",
        "--workflow-id",
        project["default_workflow_id"].as_str().unwrap(),
        "--workflow-revision",
        &shunt::workflow::WORKFLOW_REVISION.to_string(),
    ]);
    let sibling = owner(&["--project", "ops", "issue", "create", "--title", "sibling"]);
    let sibling = sibling["issue_id"].as_str().unwrap();
    assert_eq!(qualified("ops"), 404);
    assert_eq!(view(&url, &other_alias), after);

    let agent = Agent::start(&url);
    let old_claim = agent.claim(&url, &old);
    let alias_claim = agent.claim(&url, &claimed_alias);
    let run_cli = |args: &[&str], status: Option<u16>| {
        let output = command()
            .env("SHUNT_API_KEY", agent.key())
            .env("SHUNT_AGENT_RUN", agent.id())
            .env("SHUNT_AGENT_EXECUTION", agent.execution.to_string())
            .env("SHUNT_SERVER", &url)
            .args(["issue", "duplicate"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.stdout.is_empty());
        if let Some(status) = status {
            assert!(!output.status.success());
            assert!(
                String::from_utf8_lossy(&output.stderr).contains(&format!("HTTP {status}")),
                "{output:?}"
            );
        } else {
            assert!(output.status.success(), "{output:?}");
        }
    };

    let before = view(&url, &alias);
    assert_eq!(
        http()
            .post(format!("{url}/v1/projects/ops/issues/{alias}/duplicate"))
            .bearer_auth(agent.key())
            .query(&[
                ("run_id", agent.id()),
                ("execution_id", &agent.execution.to_string())
            ])
            .json(&json!({"action":"add", "target":old}))
            .send()
            .unwrap()
            .status(),
        404
    );
    for (key, execution, expected) in [(USER, None, 422), (agent.key(), Some(Uuid::new_v4()), 403)]
    {
        let request = http()
            .post(format!("{url}/v1/issues/{alias}/duplicate"))
            .bearer_auth(key)
            .query(&[("run_id", agent.id())])
            .json(&json!({"action":"add", "target":old}));
        let request = match execution {
            Some(id) => request.query(&[("execution_id", id)]),
            None => request,
        };
        assert_eq!(request.send().unwrap().status(), expected);
    }
    let scoped = |path: &str, target: &str| {
        http()
            .post(format!("{url}{path}"))
            .bearer_auth(agent.key())
            .query(&[
                ("run_id", agent.id()),
                ("execution_id", &agent.execution.to_string()),
            ])
            .json(&json!({"action":"add", "target":target}))
            .send()
            .unwrap()
            .status()
    };
    for (path, target) in [
        ("/v1/issues/4/duplicate".to_owned(), old.as_str()),
        (format!("/v1/issues/{alias}/duplicate"), "1"),
        (
            "/v1/projects/default/issues/default%2F4/duplicate".to_owned(),
            old.as_str(),
        ),
    ] {
        assert_eq!(scoped(&path, target), 422);
        assert_eq!(view(&url, &alias), before);
    }
    assert_eq!(view(&url, &alias), before);
    run_cli(&["add", "4", "default/1"], None);
    let after_scoped = view(&url, &alias);
    assert_eq!(scoped(&format!("/v1/issues/{alias}/duplicate"), &old), 204);
    assert_eq!(view(&url, &alias), after_scoped);
    assert_eq!(view(&url, &alias)["duplicate_of"], old);
    let duplicate_event = |issue| {
        issue_activity(&url, issue, 0)
            .into_iter()
            .rfind(|event| event["kind"] == "duplicate_changed")
            .unwrap()
    };
    let alias_event = duplicate_event(&alias);
    assert_eq!(alias_event["actor"], "run");
    assert!(alias_event["run_id"].is_null());
    let target_event = duplicate_event(&old);
    assert_eq!(target_event["sequence"], alias_event["sequence"]);
    assert_eq!(target_event["run_id"], agent.id());
    let before = view(&url, &alias);
    let sequence = last_sequence(&url, &alias);
    run_cli(&["add", &alias, &old], None);
    run_cli(&["move", "default/4", &old, "2"], Some(403));
    run_cli(&["move", &alias, &old, sibling], Some(404));
    run_cli(&["move", &alias, &old, "ops/1"], Some(404));
    assert_eq!(view(&url, &alias), before);
    assert_eq!(last_sequence(&url, &alias), sequence);

    let new_claim = agent.claim(&url, &new);
    let other_before = view(&url, &other_alias);
    let other_sequence = last_sequence(&url, &other_alias);
    run_cli(&["move", &other_alias, &unclaimed, &new], Some(403));
    assert_eq!(view(&url, &other_alias), other_before);
    assert_eq!(last_sequence(&url, &other_alias), other_sequence);
    run_cli(&["move", &alias, "1", "default/2"], None);
    assert_eq!(view(&url, &alias)["duplicate_of"], new);
    run_cli(&["remove", "default/4", "2"], None);
    assert!(view(&url, &alias)["duplicate_of"].is_null());

    run_cli(&["add", &claimed_alias, &unclaimed], None);
    run_cli(&["move", &claimed_alias, &unclaimed, &alias], None);
    assert_eq!(view(&url, &claimed_alias)["duplicate_of"], alias);
    run_cli(&["remove", &claimed_alias, &alias], None);
    assert_eq!(view(&url, &claimed_alias)["claim"]["id"], alias_claim);
    assert_eq!(view(&url, &old)["claim"]["id"], old_claim);
    let authored = duplicate_event(&claimed_alias);
    assert_eq!(authored["run_id"], agent.id());
    assert_eq!(authored["claim_id"], alias_claim);

    duplicate_cli(&url, &["remove", &other_alias, &unclaimed]);
    assert!(view(&url, &other_alias)["duplicate_of"].is_null());

    // The old target can be claimed again by the same run in the same entry.
    let revoke = |issue: &str, claim: &str| {
        let output = command()
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", &url)
            .args(["issue", "revoke", issue, "--claim", claim])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    revoke(&old, &old_claim);
    revoke(&new, &new_claim);
    let replacement_claim = agent.claim(&url, &old);
    assert_ne!(replacement_claim, old_claim);
    run_cli(&["add", &alias, &old], None);
    let replacement_event = duplicate_event(&alias);
    revoke(&old, &replacement_claim);
    super::activity::stop_activity_server(server);
    let bundle = fixture.root.path().join("duplicate-backup");
    let backup = |action, paths: &[&Path]| {
        command()
            .args(["backup", action])
            .args(paths)
            .output()
            .unwrap()
    };
    let output = backup("create", &[&fixture.db, &bundle]);
    assert!(output.status.success(), "{output:?}");
    let output = backup("verify", &[&bundle]);
    assert!(output.status.success(), "{output:?}");

    let restored = fixture.root.path().join("restored-duplicate-backup");
    let output = backup("restore", &[&bundle, &restored]);
    assert!(output.status.success(), "{output:?}");

    let rejected = |name, sql, parameters: &[&dyn rusqlite::ToSql], error: &str| {
        let source = fixture.root.path().join(format!("{name}.sqlite"));
        fs::copy(&fixture.db, &source).unwrap();
        let db = rusqlite::Connection::open(&source).unwrap();
        assert_eq!(db.execute(sql, parameters).unwrap(), 1);
        drop(db);
        let invalid = fixture.root.path().join(format!("{name}-backup"));
        let output = backup("create", &[&source, &invalid]);
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(error),
            "{output:?}"
        );
        assert!(!invalid.exists());
    };
    let original_sequence = alias_event["sequence"].as_i64().unwrap();
    let replacement_sequence = replacement_event["sequence"].as_i64().unwrap();
    let replace_witness = "UPDATE activity SET claim_id=? WHERE sequence=?";
    rejected(
        "wrong-issue",
        replace_witness,
        &[&alias_claim, &original_sequence],
        "inconsistent claim activity",
    );
    rejected(
        "missing-second-authorization",
        "DELETE FROM activity WHERE kind='issue_claimed' AND claim_id=?",
        &[&new_claim],
        "inconsistent duplicate claim lifetime",
    );
    rejected(
        "future-witness",
        replace_witness,
        &[&replacement_claim, &original_sequence],
        "inconsistent duplicate claim lifetime",
    );
    rejected(
        "ended-witness",
        replace_witness,
        &[&old_claim, &replacement_sequence],
        "inconsistent duplicate claim lifetime",
    );
}
