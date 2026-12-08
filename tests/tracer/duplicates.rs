use super::blockers::{
    Agent, assert_no_offer, named_activity, named_actor_complete, named_complete, named_new_issue,
    named_routing, set,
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

#[test]
fn duplicate_chain_edits_commit_one_scoped_projection_per_changed_issue() {
    let folder = TempDir::new().unwrap();
    let (server, named) = deployment::NamedInstance::start(folder.path(), "work");
    let url = &named.url;
    let root = named_new_issue(&named, "root");
    let sibling = named_new_issue(&named, "sibling");
    named_duplicate(&named, &["add", &sibling, &root]);
    let new_root = named_new_issue(&named, "new root");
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
    let middle = named.issue(&create)["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let leaf = named.issue(&["create", "--title", "leaf", "--duplicate-of", &middle])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let d = named.issue(&[
        "create",
        "--title",
        "dependent",
        "--blocked-by",
        &leaf,
        "--blocked-by",
        &middle,
    ])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let unrelated = named_new_issue(&named, "untouched");
    let before = named_view(&named, &d);
    let leaf_before = named_view(&named, &leaf);
    // Repoint within one canonical group. Direct targets change but D sees identical blocker rows.
    named_duplicate(&named, &["move", &middle, &root, &sibling]);
    assert_eq!(named_view(&named, &d), before);
    assert_eq!(named_view(&named, &leaf), leaf_before);
    let cursor = named_last_sequence(&named, &middle);
    named_duplicate(&named, &["move", &middle, &sibling, &new_root]);
    let affected = [&middle, &sibling, &new_root, &d];
    let mut sequence = None;
    for id in affected {
        let events = named_activity(&named, id, cursor);
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event["actor"], "user");
        assert_eq!(event["issue_id"], *id);
        assert_eq!(event["issue_version"], named_view(&named, id)["version"]);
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
    let changed = named_view(&named, &d);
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
    assert_eq!(named_view(&named, &leaf), leaf_before);
    let cursor = sequence.unwrap().as_i64().unwrap();
    named_duplicate(&named, &["move", &middle, &sibling, &new_root]);
    named_duplicate(&named, &["remove", &middle, &sibling]);
    assert_eq!(
        edit(
            url,
            &middle,
            json!({"action":"move","from":sibling,"to":root}),
            &named.owner
        ),
        409
    );
    assert_eq!(
        edit(
            url,
            &middle,
            json!({"action":"add","target":root}),
            &named.owner
        ),
        409
    );
    assert_eq!(named.issue(&create)["issue_id"], middle);
    assert!(named_activity(&named, &middle, cursor).is_empty());
    assert_eq!(named_view(&named, &middle)["duplicate_of"], new_root);
    let wrong = http()
        .post(format!("{url}/v1/projects/default/issues"))
        .bearer_auth(&named.owner)
        .json(&json!({"title":"middle","duplicate_of":new_root,"request_id":request}))
        .send()
        .unwrap();
    assert_eq!(wrong.status(), 409);
    let actor = activation::named_actor(&named, folder.path());
    named_routing(&named, 1, &["new root", "middle"]);
    // The alias is outside normal pickup. Its workflow action cannot stand
    // in for completing the canonical blocker.
    let alias = http()
        .get(format!(
            "{url}/v1/projects/default/issues/{middle}/workflow"
        ))
        .bearer_auth(&named.owner)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .unwrap();
    assert!(alias["route_decision"].is_null());
    assert!(alias["available_actions"].as_array().unwrap().is_empty());
    assert_eq!(named_view(&named, &d), changed);
    named_complete(&named, &actor, &new_root);
    let expected_version = changed["version"].as_i64().unwrap() + 1;
    wait_until(|| {
        let current = named_view(&named, &d);
        let blockers = current["blockers"].as_array().unwrap();
        current["version"] == expected_version
            && blockers.len() == 2
            && blockers.iter().all(|blocker| blocker["complete"] == true)
            && current["route"]["kind"] == "agent"
    });
    let done = named_view(&named, &d);
    assert_eq!(done["effective_status"], "ready");
    assert_eq!(done["pickup_hold_reason"], "agent_pair_unavailable");
    let events = named_activity(&named, &d, cursor);
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["kind"], "blocker_completed");
    assert_eq!(
        events[0]["sequence"],
        named_last_sequence(&named, &new_root)
    );
    assert_eq!(events[1]["kind"], "route_entered");
    assert_eq!(events[1]["issue_version"], expected_version);
    assert_eq!(named_view(&named, &unrelated)["version"], 1);
    super::activity::stop_activity_server(server);
    let (_server, named) = named.reopen();
    assert_eq!(named.issue(&create)["issue_id"], middle);
    let restored = named_view(&named, &d);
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

fn named_duplicate(named: &deployment::NamedInstance, args: &[&str]) {
    let output = named
        .cli()
        .env("SHUNT_PROJECT", "work/default")
        .args(["issue", "duplicate"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success() && output.stdout.is_empty(),
        "{output:?}"
    );
}

fn named_view(named: &deployment::NamedInstance, id: &str) -> Value {
    named.issue(&["show", id])
}

fn named_last_sequence(named: &deployment::NamedInstance, id: &str) -> i64 {
    named_activity(named, id, 0).last().unwrap()["sequence"]
        .as_i64()
        .unwrap()
}

#[test]
fn duplicate_mixed_cycles_and_racing_edits_roll_back_the_entire_write() {
    let folder = TempDir::new().unwrap();
    let (_server, named) = deployment::NamedInstance::start(folder.path(), "work");
    let url = &named.url;
    let (a, b, x, y, t) = (
        named_new_issue(&named, "A"),
        named_new_issue(&named, "B"),
        named_new_issue(&named, "X"),
        named_new_issue(&named, "Y"),
        named_new_issue(&named, "T"),
    );
    named_duplicate(&named, &["add", &a, &x]);
    named_duplicate(&named, &["add", &b, &y]);
    assert_eq!(set(url, Method::PUT, &a, &b, &named.owner), 204);
    let before = named_view(&named, &x)["version"].clone();
    // X and Y are neither endpoint of the blocking relation A -> B.
    assert_eq!(
        edit(url, &x, json!({"action":"add","target":y}), &named.owner),
        422
    );
    assert_eq!(
        edit(url, &y, json!({"action":"add","target":a}), &named.owner),
        422
    );
    assert_eq!(
        edit(url, &x, json!({"action":"add","target":x}), &named.owner),
        422
    );
    assert_eq!(named_view(&named, &x)["version"], before);
    assert!(named_view(&named, &x)["duplicate_of"].is_null());
    let id = Uuid::new_v4();
    let create = |blocker: &str| {
        http().post(format!("{url}/v1/projects/default/issues")).bearer_auth(&named.owner)
        .json(&json!({"request_id":id,"title":"atomic create","duplicate_of":x,"blocked_by":[blocker]})).send().unwrap()
    };
    assert_eq!(create(&a).status(), 422);
    assert_eq!(named_view(&named, &x)["version"], before);
    assert!(named_view(&named, &x)["duplicate_of"].is_null());
    assert!(create(&t).status().is_success());

    let cursor = named_last_sequence(&named, &b);
    let barrier = std::sync::Barrier::new(2);
    let r = named_new_issue(&named, "R");
    let mv = |to: &str| {
        barrier.wait();
        edit(
            url,
            &b,
            json!({"action":"move","from":y,"to":to}),
            &named.owner,
        )
    };
    let mut results = thread::scope(|s| {
        let one = s.spawn(|| mv(&r));
        let two = s.spawn(|| mv(&t));
        [one.join().unwrap(), two.join().unwrap()]
    });
    results.sort();
    assert_eq!(results, [204, 409]);
    assert_eq!(named_activity(&named, &b, cursor).len(), 1);
    let (u, v) = (named_new_issue(&named, "U"), named_new_issue(&named, "V"));
    let mut opposing = thread::scope(|s| {
        let one = s.spawn(|| {
            barrier.wait();
            edit(url, &u, json!({"action":"add","target":v}), &named.owner)
        });
        let two = s.spawn(|| {
            barrier.wait();
            set(url, Method::PUT, &v, &u, &named.owner).as_u16()
        });
        [one.join().unwrap(), two.join().unwrap()]
    });
    opposing.sort();
    assert_eq!(opposing, [204, 422]);
}

#[test]
fn duplicate_and_retarget_fence_observed_candidates_until_canonical_blockers_clear() {
    let folder = TempDir::new().unwrap();
    let (_server, named) = deployment::NamedInstance::start(folder.path(), "work");
    let url = &named.url;
    named.configure_fixed_runner();
    let origin = &named.origin;
    let actor = activation::named_actor(&named, folder.path());
    named_routing(&named, 2, &["closed root", "open root"]);
    let a = named_new_issue(&named, "oldest");
    let done = named_new_issue(&named, "closed root");
    named_complete(&named, &actor, &done);
    let open = named_new_issue(&named, "open root");
    let agent = Agent::admit(origin, named.launch_default_agent());
    let old = agent.request(agent.candidate(origin, &a));
    for key in [actor.as_str(), RUNNER, agent.key()] {
        assert_eq!(
            edit(url, &a, json!({"action":"add","target":done}), key),
            403
        );
    }
    let cursor = named_last_sequence(&named, &a);
    named_duplicate(&named, &["add", &a, &done]);
    let alias = named_view(&named, &a);
    assert_eq!(alias["status"], "duplicate");
    assert_eq!(alias["strikes"], 0);
    assert!(alias["claim"].is_null());
    assert_eq!(agent.pickup(origin, old.clone()).status(), 409);
    let rows = named_activity(&named, &a, cursor);
    let changed = rows
        .iter()
        .find(|row| row["kind"] == "duplicate_changed")
        .unwrap();
    assert!(changed["run_id"].is_null());

    let dependent = named.issue(&[
        "create",
        "--title",
        "consumer",
        "--blocked-by",
        &a,
        "--blocks",
        &open,
    ])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        set(url, Method::DELETE, &open, &dependent, &named.owner),
        204
    );
    let offered = agent.candidate(origin, &dependent);
    let request = agent.request(offered.clone());
    let cursor = named_last_sequence(&named, &dependent);
    named_duplicate(&named, &["move", &a, &done, &open]);
    let held = named_view(&named, &dependent);
    assert_eq!(held["status"], "blocked");
    assert_eq!(held["strikes"], 0);
    assert!(held["claim"].is_null());
    assert_eq!(held["blockers"][0]["canonical_issue_id"], open);
    assert_eq!(agent.pickup(origin, request.clone()).status(), 409);
    let related = named_activity(&named, &dependent, cursor)
        .into_iter()
        .find(|row| row["kind"] == "blocker_resolution_changed")
        .unwrap();
    assert_eq!(related["sequence"], named_last_sequence(&named, &a));
    assert!(related["run_id"].is_null());

    named_duplicate(&named, &["move", &a, &open, &done]);
    named_complete(&named, &actor, &open);
    let fresh = agent.candidate(origin, &dependent);
    assert_ne!(fresh["version"], offered["version"]);
    assert_eq!(agent.pickup(origin, request).status(), 409);
    named_duplicate(&named, &["remove", &a, &done]);
    assert_eq!(agent.pickup(origin, agent.request(fresh)).status(), 409);
    assert_eq!(named_view(&named, &dependent)["status"], "blocked");
    assert_eq!(agent.pickup(origin, old).status(), 409);
    agent.claim(origin, &a);
}

#[test]
fn admitted_alias_keeps_its_report_and_exact_stop_barrier_through_retarget_and_removal() {
    let folder = TempDir::new().unwrap();
    let (server, named) = deployment::NamedInstance::start(folder.path(), "work");
    named.configure_fixed_runner();
    let origin = &named.origin;
    let a = named_new_issue(&named, "admitted");
    let agent = Agent::admit(origin, named.launch_default_agent());
    let claim = agent.claim(origin, &a);
    let b = named_new_issue(&named, "target");
    let c = named_new_issue(&named, "replacement");
    named_duplicate(&named, &["add", &a, &b]);
    named_duplicate(&named, &["move", &a, &b, &c]);
    assert_eq!(named_view(&named, &a)["claim"]["id"], claim);
    assert_eq!(named_view(&named, &a)["claim"]["run_id"], agent.id());
    let report = agent.finish(origin, 7);
    assert_eq!(report["outcome"], "stalled");
    assert_eq!(report["process"]["code"], 7);
    assert_eq!(named_view(&named, &a)["status"], "duplicate");
    let settled = named.history(agent.id());
    assert_eq!(settled["claims"][0]["outcome"], "stalled");
    assert_eq!(settled["stop_pending"], true);
    named_duplicate(&named, &["remove", &a, &c]);
    super::activity::stop_activity_server(server);
    let (_server, named) = named.reopen_on_same_origin();
    let origin = &named.origin;
    assert_eq!(named.history(agent.id()), settled);
    assert_eq!(agent.finish(origin, 7), report);
    quarantine::stop(origin, agent.id(), &Uuid::new_v4().to_string());
    assert_eq!(named.history(agent.id())["stop_pending"], true);
    assert_no_offer(named.availability(RUNNER, Duration::from_millis(250)));
    assert!(named_view(&named, &b)["claim"].is_null());
    agent.stop(origin);
    let next = Agent::admit(origin, named.launch_default_agent());
    next.claim(origin, &b);
    assert_eq!(named.history(agent.id())["stop_pending"], false);
    assert_eq!(named.history(agent.id())["settlement"], report);
}

#[test]
fn retarget_and_unblock_orders_preserve_live_claims_and_fence_stale_pickup() {
    for retarget_first in [false, true] {
        let folder = TempDir::new().unwrap();
        let (_server, named) = deployment::NamedInstance::start(folder.path(), "work");
        named.configure_fixed_runner();
        let origin = &named.origin;
        let actor = activation::named_actor(&named, folder.path());
        named_routing(&named, 2, &["original root", "replacement root"]);
        let done = named_new_issue(&named, "original root");
        named_complete(&named, &actor, &done);
        let alias =
            named.issue(&["create", "--title", "alias", "--duplicate-of", &done])["issue_id"]
                .as_str()
                .unwrap()
                .to_owned();
        let d =
            named.issue(&["create", "--title", "dependent", "--blocked-by", &alias])["issue_id"]
                .as_str()
                .unwrap()
                .to_owned();
        let agent = Agent::admit(origin, named.launch_default_agent());
        let offered = agent.candidate(origin, &d);
        let request = agent.request(offered.clone());
        let open = named_new_issue(&named, "replacement root");
        let observed = activation::named_observation(&named, &actor, &open);
        let retarget = || named_duplicate(&named, &["move", &alias, &done, &open]);
        let claim = if retarget_first {
            retarget();
            assert_eq!(named_view(&named, &d)["status"], "blocked");
            assert_eq!(agent.pickup(origin, request.clone()).status(), 409);
            assert_eq!(
                named_actor_complete(&named, &actor, &open, &observed).status(),
                409
            );
            named_complete(&named, &actor, &open);
            assert_eq!(agent.pickup(origin, request).status(), 409);
            let fresh = agent.candidate(origin, &d);
            assert_ne!(fresh["version"], offered["version"]);
            agent.claim(origin, &d)
        } else {
            let claim: String = agent
                .pickup(origin, request.clone())
                .error_for_status()
                .unwrap()
                .json()
                .unwrap();
            named_actor_complete(&named, &actor, &open, &observed)
                .error_for_status()
                .unwrap();
            retarget();
            assert_eq!(
                agent.pickup(origin, request).json::<String>().unwrap(),
                claim
            );
            assert!(named.history(agent.id())["claims"][0]["outcome"].is_null());
            claim
        };
        let view = named_view(&named, &d);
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
    let folder = TempDir::new().unwrap();
    let (_server, named) = deployment::NamedInstance::start(folder.path(), "work");
    named.configure_fixed_runner();
    let origin = &named.origin;
    let dependent = named_new_issue(&named, "ready dependent");
    let agent = Agent::admit(origin, named.launch_default_agent());
    let initial = agent.request(agent.candidate(origin, &dependent));
    let root = named_new_issue(&named, "canonical issue");
    let prerequisite = named_new_issue(&named, "alias prerequisite");
    agent.candidate(origin, &root);
    agent.candidate(origin, &prerequisite);
    let cursor = named_last_sequence(&named, &prerequisite);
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
    let alias = named.issue(&args)["issue_id"].as_str().unwrap().to_owned();
    let primary = named_activity(&named, &alias, cursor);
    assert_eq!(primary.len(), 1);
    for id in [&root, &prerequisite, &dependent] {
        let rows = named_activity(&named, id, cursor);
        let related: Vec<_> = rows
            .iter()
            .filter(|row| row["sequence"] == primary[0]["sequence"])
            .collect();
        assert_eq!(related.len(), 1);
        assert!(related[0]["run_id"].is_null());
    }
    let held = named_view(&named, &alias);
    assert_eq!(held["status"], "duplicate");
    assert_eq!(held["hold_reason"], format!("duplicate of {root}"));
    assert_eq!(held["blockers"][0]["canonical_issue_id"], prerequisite);
    assert_eq!(named_view(&named, &dependent)["status"], "blocked");
    assert_eq!(agent.pickup(origin, initial).status(), 409);
    assert_eq!(named.issue(&args)["issue_id"], alias);
    assert_eq!(named_activity(&named, &alias, cursor), primary);
    let claim = agent.claim(origin, &root);
    assert_eq!(named_view(&named, &root)["claim"]["id"], claim);
    assert!(named_view(&named, &alias)["claim"].is_null());
    assert!(
        agent
            .queue(origin)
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
    let folder = TempDir::new().unwrap();
    let (server, named) = deployment::NamedInstance::start(folder.path(), "work");
    let url = &named.url;
    let origin = &named.origin;
    named.configure_fixed_runner();
    let old = named_new_issue(&named, "claimed old target");
    let new = named_new_issue(&named, "new target");
    let unclaimed = named_new_issue(&named, "unclaimed old target");
    let alias = named_new_issue(&named, "unclaimed alias");
    let other_alias = named_new_issue(&named, "another unclaimed alias");
    let claimed_alias = named_new_issue(&named, "claimed alias");
    let add = json!({"action": "add", "target": unclaimed});
    let qualified = |project: &str| {
        http()
            .post(format!(
                "{url}/v1/projects/{project}/issues/{other_alias}/duplicate"
            ))
            .bearer_auth(&named.owner)
            .json(&add)
            .send()
            .unwrap()
            .status()
    };
    let before = named_view(&named, &other_alias);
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
            .bearer_auth(&named.owner)
            .json(&json!({"action":"add","target":target}))
            .send()
            .unwrap();
        assert_eq!(response.status(), 422);
        assert_eq!(named_view(&named, &other_alias), before);
    }
    assert_eq!(qualified("default"), 204);
    let after = named_view(&named, &other_alias);
    assert_eq!(after["duplicate_of"], unclaimed);
    assert_eq!(
        after["version"].as_i64(),
        before["version"].as_i64().map(|v| v + 1)
    );
    assert_eq!(qualified("default"), 204);
    assert_eq!(named_view(&named, &other_alias), after);

    let owner = |args: &[&str]| {
        let output = named
            .cli()
            .env("SHUNT_PROJECT", "work/default")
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
        "work/ops",
        "--name",
        "Ops",
        "--workflow-id",
        project["default_workflow_id"].as_str().unwrap(),
        "--workflow-revision",
        &shunt::workflow::WORKFLOW_REVISION.to_string(),
    ]);
    let sibling = owner(&[
        "--project",
        "work/ops",
        "issue",
        "create",
        "--title",
        "sibling",
    ]);
    let sibling = sibling["issue_id"].as_str().unwrap();
    assert_eq!(qualified("ops"), 404);
    assert_eq!(named_view(&named, &other_alias), after);

    let agent = Agent::admit(origin, named.launch_default_agent());
    let old_claim = agent.claim(origin, &old);
    let alias_claim = agent.claim(origin, &claimed_alias);
    let run_cli = |args: &[&str], status: Option<u16>| {
        let output = command()
            .env("SHUNT_API_KEY", agent.key())
            .env("SHUNT_AGENT_RUN", agent.id())
            .env("SHUNT_AGENT_EXECUTION", agent.execution.to_string())
            .env("SHUNT_SERVER", origin)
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

    let before = named_view(&named, &alias);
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
    for (key, execution, expected) in [
        (named.owner.as_str(), None, 422),
        (agent.key(), Some(Uuid::new_v4()), 403),
    ] {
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
        assert_eq!(named_view(&named, &alias), before);
    }
    assert_eq!(named_view(&named, &alias), before);
    run_cli(&["add", "4", "work/default/1"], None);
    let after_scoped = named_view(&named, &alias);
    assert_eq!(scoped(&format!("/v1/issues/{alias}/duplicate"), &old), 204);
    assert_eq!(named_view(&named, &alias), after_scoped);
    assert_eq!(named_view(&named, &alias)["duplicate_of"], old);
    let duplicate_event = |issue| {
        named_activity(&named, issue, 0)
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
    let before = named_view(&named, &alias);
    let sequence = named_last_sequence(&named, &alias);
    run_cli(&["add", &alias, &old], None);
    run_cli(&["move", "work/default/4", &old, "2"], Some(403));
    run_cli(&["move", &alias, &old, sibling], Some(404));
    run_cli(&["move", &alias, &old, "work/ops/1"], Some(404));
    assert_eq!(named_view(&named, &alias), before);
    assert_eq!(named_last_sequence(&named, &alias), sequence);

    let new_claim = agent.claim(origin, &new);
    let other_before = named_view(&named, &other_alias);
    let other_sequence = named_last_sequence(&named, &other_alias);
    run_cli(&["move", &other_alias, &unclaimed, &new], Some(403));
    assert_eq!(named_view(&named, &other_alias), other_before);
    assert_eq!(named_last_sequence(&named, &other_alias), other_sequence);
    run_cli(&["move", &alias, "1", "work/default/2"], None);
    assert_eq!(named_view(&named, &alias)["duplicate_of"], new);
    run_cli(&["remove", "work/default/4", "2"], None);
    assert!(named_view(&named, &alias)["duplicate_of"].is_null());

    run_cli(&["add", &claimed_alias, &unclaimed], None);
    run_cli(&["move", &claimed_alias, &unclaimed, &alias], None);
    assert_eq!(named_view(&named, &claimed_alias)["duplicate_of"], alias);
    run_cli(&["remove", &claimed_alias, &alias], None);
    assert_eq!(
        named_view(&named, &claimed_alias)["claim"]["id"],
        alias_claim
    );
    assert_eq!(named_view(&named, &old)["claim"]["id"], old_claim);
    let authored = duplicate_event(&claimed_alias);
    assert_eq!(authored["run_id"], agent.id());
    assert_eq!(authored["claim_id"], alias_claim);

    named_duplicate(&named, &["remove", &other_alias, &unclaimed]);
    assert!(named_view(&named, &other_alias)["duplicate_of"].is_null());

    // The old target can be claimed again by the same run in the same entry.
    let revoke = |issue: &str, claim: &str| {
        let output = named
            .cli()
            .env("SHUNT_PROJECT", "work/default")
            .args(["issue", "revoke", issue, "--claim", claim])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    revoke(&old, &old_claim);
    revoke(&new, &new_claim);
    let replacement_claim = agent.claim(origin, &old);
    assert_ne!(replacement_claim, old_claim);
    run_cli(&["add", &alias, &old], None);
    let replacement_event = duplicate_event(&alias);
    revoke(&old, &replacement_claim);
    super::activity::stop_activity_server(server);
    let snapshot = named_backup::Snapshot::new(folder.path(), &named).unwrap();
    snapshot.verify_and_restore(&folder.path().join("restored-duplicate-backup"));
    let rejected = |name, sql, parameters: &[&dyn rusqlite::ToSql], error: &str| {
        snapshot
            .reject_with(sql, parameters, error, &folder.path().join(name))
            .unwrap();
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
