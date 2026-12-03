use super::*;
use reqwest::Method;

pub(super) fn new_issue(url: &str, task: &str) -> String {
    cli(url, &["create", "--task", task])["issue_id"]
        .as_str()
        .unwrap()
        .into()
}

pub(super) fn set(
    url: &str,
    method: Method,
    dependent: &str,
    prerequisite: &str,
    key: &str,
) -> reqwest::StatusCode {
    http()
        .request(
            method,
            format!("{url}/v1/issues/{dependent}/blockers/{prerequisite}"),
        )
        .bearer_auth(key)
        .send()
        .unwrap()
        .status()
}

pub(super) fn set_as_run(
    url: &str,
    method: Method,
    endpoints: (&str, &str),
    run: &str,
    execution: &str,
    key: &str,
) -> reqwest::StatusCode {
    let (dependent, prerequisite) = endpoints;
    http()
        .request(
            method,
            format!("{url}/v1/issues/{dependent}/blockers/{prerequisite}"),
        )
        .query(&[("run_id", run), ("execution_id", execution)])
        .bearer_auth(key)
        .send()
        .unwrap()
        .status()
}

pub(super) fn complete(url: &str, issue: &str) {
    let version = cli(url, &["show", issue])["version"]
        .as_i64()
        .unwrap()
        .to_string();
    let output = command()
        .env("SHUNT_EXTERNAL_KEY", EXTERNAL)
        .args([
            "--server",
            url,
            "workflow",
            "take",
            issue,
            "complete",
            "--base-version",
            &version,
            "--workflow-revision",
            "2",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

pub(super) fn run_executor(
    url: &str,
    assignment: &Value,
    script: &str,
    paths: &[&Path],
) -> Process {
    let mut executor = command();
    executor.args(["--server", url, "execute"]);
    let mut child = Process(
        executor
            .args(["--", "/bin/sh", "-ec", script, "fixture"])
            .args(paths)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    serde_json::to_writer(child.0.stdin.take().unwrap(), assignment).unwrap();
    child
}

#[test]
fn owner_issue_detail_reads_both_directions_of_a_direct_link() {
    let fixture = Fixture::new();
    let (_server, url) = fixture.server("");
    let prerequisite = new_issue(&url, "prerequisite");
    let dependent = new_issue(&url, "dependent");
    let indirect = new_issue(&url, "indirect dependent");
    assert_eq!(set(&url, Method::PUT, &dependent, &prerequisite, USER), 204);
    assert_eq!(set(&url, Method::PUT, &indirect, &dependent, USER), 204);

    let blocker = cli(&url, &["show", "1"]);
    assert_eq!(blocker["blocks"], json!([dependent]));
    assert_eq!(blocker["blocks_truncated"], false);
    assert_eq!(blocker["blockers"], json!([]));
    let blocked = cli(&url, &["show", &dependent]);
    assert_eq!(
        blocked["blockers"],
        json!([{"issue_id":prerequisite,"canonical_issue_id":prerequisite,"complete":false}])
    );
    assert_eq!(blocked["blocks"], json!([indirect]));

    let (_stream, offer) = assignment(&url);
    let run = offer["run_id"].as_str().unwrap();
    assert_eq!(cli(&url, &["show", "1"])["run"]["id"], run);
    let key = offer["run_key"].as_str().unwrap();
    quarantine::post(
        &format!("{url}/v1/runs/{run}/start"),
        key,
        json!({"execution_id":Uuid::new_v4()}),
    )
    .error_for_status()
    .unwrap();
    for key in [EXTERNAL, RUNNER, key] {
        let response = http()
            .get(format!("{url}/v1/issues/{prerequisite}"))
            .bearer_auth(key)
            .send()
            .unwrap();
        assert_eq!(response.status(), 403);
        assert!(!response.text().unwrap().contains(&dependent));
    }

    assert_eq!(
        set(&url, Method::DELETE, &dependent, &prerequisite, USER),
        204
    );
    let blocker = cli(&url, &["show", "1"]);
    assert_eq!(blocker["blocks"], json!([]));
    assert_eq!(blocker["blocks_truncated"], false);
    let blocked = cli(&url, &["show", &dependent]);
    assert_eq!(blocked["blockers"], json!([]));
    assert_eq!(blocked["blocks"], json!([indirect]));
}

#[test]
fn owner_issue_detail_bounds_dependents_in_uuid_order() {
    let fixture = Fixture::new();
    let (_server, url) = fixture.server("");
    let prerequisite = new_issue(&url, "prerequisite");
    let client = http();
    let mut dependents: Vec<_> = (0..33)
        .map(|_| {
            let created: Value = client
                .post(format!("{url}/v1/issues"))
                .bearer_auth(USER)
                .json(&json!({
                    "request_id":Uuid::new_v4(),
                    "task":"dependent",
                    "blocked_by":[prerequisite],
                }))
                .send()
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .unwrap();
            created["issue_id"].as_str().unwrap().to_owned()
        })
        .collect();
    dependents.sort_unstable();
    let truncated = cli(&url, &["show", "1"]);
    assert_eq!(truncated["blocks"], json!(dependents[..32]));
    assert_eq!(truncated["blocks_truncated"], true);

    assert_eq!(
        set(&url, Method::DELETE, &dependents[0], &prerequisite, USER),
        204
    );
    let complete = cli(&url, &["show", &prerequisite]);
    assert_eq!(complete["blocks"], json!(dependents[1..]));
    assert_eq!(complete["blocks_truncated"], false);
}

#[test]
fn blocker_before_admission_revokes_delivered_key_and_retries_after_completion() {
    let fixture = Fixture::new();
    let (server, url) = fixture.server("");
    let dependent = new_issue(&url, "first eligible");
    let (_stream, old) = assignment(&url);
    let prerequisite = cli(
        &url,
        &[
            "create",
            "--task",
            "new prerequisite",
            "--blocks",
            &dependent,
        ],
    )["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let marker = fixture.root.path().join("old-harness");
    let mut process = run_executor(&url, &old, "touch \"$1\"", &[&marker]);
    assert!(!process.wait_for_exit().success());
    assert!(!marker.exists());
    let view = cli(&url, &["show", &dependent]);
    assert_eq!(view["status"], "blocked");
    assert_eq!(view["run"]["recovery"], "blocked_before_start");
    assert_eq!(view["run"]["stop_pending"], false);
    assert_eq!(view["strikes"], 0);
    assert!(view["run"]["result"].is_null());
    let terminal = issue_activity(&url, &dependent, 0)
        .into_iter()
        .find(|event| event["kind"] == "run_blocked_before_start")
        .unwrap();
    assert_eq!(
        usage_export::export(&url, "0", "9223372036854775807", None),
        json!({
            "items":[{"issue_id":dependent,"run_id":old["run_id"],"settled_at":terminal["timestamp"],
                      "outcome":null,"recovery":"blocked_before_start","usage":null}],
            "next_cursor":null
        })
    );
    for key in [RUNNER, EXTERNAL, old["run_key"].as_str().unwrap()] {
        assert_eq!(set(&url, Method::PUT, &dependent, &prerequisite, key), 403);
        assert_eq!(
            set(&url, Method::DELETE, &prerequisite, &dependent, key),
            403
        );
    }
    drop(server);
    let (_server, url) = fixture.server("");
    complete(&url, &prerequisite);
    let completed = cli(&url, &["show", &dependent]);
    assert_eq!(
        completed["blockers"],
        json!([{"issue_id":prerequisite,"canonical_issue_id":prerequisite,"complete":true}])
    );
    assert_eq!(completed["state_entry_version"], 1);
    let (_stream, fresh) = assignment(&url);
    assert_ne!(fresh["run_id"], old["run_id"]);
    let _runner = run_runner(&url, "cat >/dev/null; echo fresh", &[]);
    wait_until(|| {
        let d = cli(&url, &["show", &dependent]);
        d["run"]["id"] == fresh["run_id"]
            && d["run"]["result"]["process"]["code"] == 0
            && d["run"]["stop_pending"] == false
    });
    let d = cli(&url, &["show", &dependent]);
    assert_eq!(d["previous_attempts"].as_array().unwrap().len(), 1);
    assert_eq!(d["previous_attempts"][0]["id"], old["run_id"]);
}

#[test]
fn admitted_blocked_run_keeps_its_result_and_slot_until_its_exact_stop() {
    let fixture = Fixture::new();
    let (_server, url) = fixture.server("");
    let dependent = new_issue(&url, "first");
    let (_stream, assigned) = assignment(&url);
    let started = fixture.root.path().join("started");
    let release = fixture.root.path().join("release");
    let script = "cat >/dev/null; touch \"$1\"; for i in $(seq 1 300); do if test -f \"$2\"; then exit 7; fi; sleep 0.05; done; exit 98";
    let mut child = run_executor(&url, &assigned, script, &[&started, &release]);
    let nonce = child.execution_id();
    wait_until(|| started.exists());
    let prerequisite = new_issue(&url, "prerequisite");
    let queued = new_issue(&url, "eligible after stop");
    let output = command()
        .env("SHUNT_USER_KEY", USER)
        .args([
            "--server",
            &url,
            "issue",
            "block",
            &prerequisite,
            &dependent,
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        set(
            &url,
            Method::PUT,
            &dependent,
            &prerequisite,
            assigned["run_key"].as_str().unwrap()
        ),
        403
    );
    let active = cli(&url, &["show", &dependent]);
    assert_eq!(active["status"], "running");
    assert_eq!(
        active["blockers"],
        json!([{"issue_id":prerequisite,"canonical_issue_id":prerequisite,"complete":false}])
    );
    fs::write(release, "go").unwrap();
    assert!(child.wait_for_exit().success());
    let settled = cli(&url, &["show", &dependent]);
    assert_eq!(settled["status"], "blocked");
    assert_eq!(settled["run"]["result"]["outcome"], "stalled");
    assert_eq!(settled["run"]["result"]["process"]["code"], 7);
    assert_eq!(settled["run"]["stop_pending"], true);
    complete(&url, &prerequisite);
    let endpoint = format!(
        "{url}/v1/runs/{}/ownership",
        assigned["run_id"].as_str().unwrap()
    );
    let stopped = |id: &str| {
        http()
            .post(&endpoint)
            .bearer_auth(RUNNER)
            .json(&json!({"execution_id":id,"observation":"stopped"}))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
    };
    let mut connection = assignments(&url);
    stopped(&Uuid::new_v4().to_string());
    assert_eq!(
        cli(&url, &["show", &dependent])["run"]["stop_pending"],
        true
    );
    assert!(cli(&url, &["show", &queued])["run"].is_null());
    stopped(&nonce);
    let next = frame(&mut connection);
    assert_eq!(cli(&url, &["show", &queued])["run"]["id"], next["run_id"]);
    assert_eq!(
        cli(&url, &["show", &dependent])["run"]["stop_pending"],
        false
    );
}

pub(super) fn issue_activity(url: &str, issue: &str, after: i64) -> Vec<Value> {
    let mut sub = sse_stream(
        &format!("{url}/v1/issues/{issue}/activity?after={after}"),
        EXTERNAL,
        WAIT,
    );
    let open = frame(&mut sub);
    let high = open["high_water"].as_i64().unwrap();
    let mut events = Vec::new();
    if high != after {
        loop {
            let message = frame(&mut sub);
            if message["type"] == "checkpoint" {
                if message["through"] == high {
                    break;
                }
            } else {
                assert_eq!(message["type"], "replay");
                events.push(message["event"].clone());
            }
        }
    }
    events
}

#[test]
fn blocker_projections_share_a_commit_and_advance_only_direct_issues() {
    let fixture = Fixture::new();
    let (_server, url) = fixture.server("");
    let p = new_issue(&url, "P");
    let q = new_issue(&url, "Q");
    let untouched = new_issue(&url, "unrelated");
    let request = Uuid::new_v4().to_string();
    let d = cli(
        &url,
        &[
            "create",
            "--task",
            "D",
            "--request-id",
            &request,
            "--blocked-by",
            &p,
            "--blocked-by",
            &q,
            "--blocked-by",
            &p,
        ],
    )["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let upper = cli(&url, &["create", "--task", "above D", "--blocked-by", &d])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let p_rows = issue_activity(&url, &p, 0);
    let d_rows = issue_activity(&url, &d, 0);
    assert_eq!(p_rows.len(), 2);
    assert_eq!(d_rows.len(), 2);
    assert_eq!(d_rows[0]["sequence"], p_rows[1]["sequence"]);
    assert_eq!(d_rows[0]["issue_version"], 1);
    assert_eq!(p_rows[1]["kind"], "blocking_relations_added");
    assert_eq!(p_rows[1]["issue_version"], 2);
    // Complete P with its admitted run key. Only P's stream can see its run identity.
    let (_stream, a) = assignment(&url);
    let run = a["run_id"].as_str().unwrap();
    let key = a["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    let path = format!("{url}/v1/runs/{run}");
    http()
        .post(format!("{path}/start"))
        .bearer_auth(key)
        .json(&json!({"execution_id":execution}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    let v: Value = http()
        .get(format!("{path}/workflow"))
        .bearer_auth(key)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(v["issue_id"], p);
    http()
        .post(format!("{path}/workflow/complete"))
        .bearer_auth(key)
        .json(&json!({"execution_id":execution,"report":{"workflow_revision":v["workflow_revision"],"base_version":v["version"]}}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    let primary = issue_activity(&url, &p, 0).pop().unwrap();
    let updates = issue_activity(&url, &d, d_rows[1]["sequence"].as_i64().unwrap());
    assert_eq!(updates.len(), 1);
    let related = &updates[0];
    assert_eq!(primary["sequence"], related["sequence"]);
    assert_eq!(primary["run_id"], run);
    assert_eq!(related["kind"], "blocker_completed");
    assert_eq!(related["membership"], "updated");
    assert_eq!(related["issue_id"], d);
    assert_eq!(related["workflow_state"], "implement");
    assert_eq!(related["issue_version"], 3);
    assert_eq!(related["actor"], "run");
    for private in [p.as_str(), q.as_str(), run, key] {
        assert!(!related.to_string().contains(private));
    }
    let view = cli(&url, &["show", &d]);
    assert_eq!(view["status"], "blocked");
    assert_eq!(view["state_entry_version"], 1);
    let list = view["blockers"].as_array().unwrap();
    assert!(list.contains(&json!({"issue_id":p,"canonical_issue_id":p,"complete":true})));
    assert!(list.contains(&json!({"issue_id":q,"canonical_issue_id":q,"complete":false})));
    let cursor = related["sequence"].as_i64().unwrap();
    assert_eq!(set(&url, Method::PUT, &d, &q, USER), 204);
    assert_eq!(set(&url, Method::DELETE, &q, &d, USER), 204);
    assert_eq!(
        set(&url, Method::DELETE, &d, &Uuid::new_v4().to_string(), USER),
        404
    );
    assert!(issue_activity(&url, &d, cursor).is_empty());
    assert_eq!(cli(&url, &["show", &upper])["version"], 1);
    assert_eq!(cli(&url, &["show", &untouched])["version"], 1);
    for op in ["unblock", "block", "unblock"] {
        let out = command()
            .env("SHUNT_USER_KEY", USER)
            .args(["--server", &url, "issue", op, &q, &d])
            .output()
            .unwrap();
        assert!(out.status.success());
        assert!(out.stdout.is_empty());
    }
    let replay = cli(
        &url,
        &[
            "create",
            "--task",
            "D",
            "--request-id",
            &request,
            "--blocked-by",
            &q,
            "--blocked-by",
            &p,
        ],
    );
    assert_eq!(replay["issue_id"], d);
    let final_view = cli(&url, &["show", &d]);
    assert_eq!(
        final_view["blockers"],
        json!([{"issue_id":p,"canonical_issue_id":p,"complete":true}])
    );
    assert_eq!(final_view["version"], 6);
    let mismatch = http()
        .post(format!("{url}/v1/issues"))
        .bearer_auth(USER)
        .json(&json!({"task":"D","request_id":request,"blocked_by":[p]}))
        .send()
        .unwrap();
    assert_eq!(mismatch.status(), 409);
}

#[test]
fn conflicting_graph_writers_and_late_create_failure_leave_no_partial_mutation() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    let a = new_issue(&url, "A");
    let b = new_issue(&url, "B");
    let c = new_issue(&url, "C");
    let d = new_issue(&url, "D");
    assert_eq!(set(&url, Method::PUT, &a, &b, USER), 204);
    assert_eq!(set(&url, Method::PUT, &c, &d, USER), 204);
    let barrier = std::sync::Barrier::new(2);
    let mut outcomes = thread::scope(|scope| {
        let first = scope.spawn(|| {
            barrier.wait();
            set(&url, Method::PUT, &b, &c, USER)
        });
        let second = scope.spawn(|| {
            barrier.wait();
            set(&url, Method::PUT, &d, &a, USER)
        });
        [
            first.join().unwrap().as_u16(),
            second.join().unwrap().as_u16(),
        ]
    });
    outcomes.sort();
    assert_eq!(outcomes, [204, 422]);
    assert_eq!(set(&url, Method::PUT, &a, &a, USER), 422);
    let create_url = format!("{url}/v1/issues");
    let id = Uuid::new_v4();
    let cyclic = http()
        .post(&create_url)
        .bearer_auth(USER)
        .json(&json!({"task":"atomic","request_id":id,"blocks":[b],"blocked_by":[a]}))
        .send()
        .unwrap();
    assert_eq!(cyclic.status(), 422);
    drop(server);
    let db = Connection::open(&f.db).unwrap();
    let totals = |db: &Connection| {
        db.query_row("SELECT (SELECT count(*) FROM issues),(SELECT sum(version) FROM issues),
            (SELECT count(*) FROM issue_blockers),(SELECT count(*) FROM activity),(SELECT count(*) FROM activity_related)",
            [],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?,r.get::<_,i64>(3)?,r.get::<_,i64>(4)?))).unwrap()
    };
    let before = totals(&db);
    assert_eq!(before, (4, 10, 3, 7, 3));
    db.execute_batch(
        "CREATE TRIGGER fail_related BEFORE INSERT ON activity_related
        BEGIN SELECT RAISE(ABORT,'fixture late projection failure'); END;",
    )
    .unwrap();
    drop(db);
    let (server, url) = f.server("");
    let body = json!({"task":"atomic","request_id":id,"blocked_by":[a]});
    let r = http()
        .post(format!("{url}/v1/issues"))
        .bearer_auth(USER)
        .json(&body)
        .send()
        .unwrap();
    assert_eq!(r.status(), 500);
    let old = cli(&url, &["show", &b]);
    let failed_completion = http()
        .post(format!("{url}/v1/issues/{b}/workflow/complete"))
        .bearer_auth(EXTERNAL)
        .json(&json!({"workflow_revision":old["workflow_revision"],"base_version":old["version"]}))
        .send()
        .unwrap();
    assert_eq!(failed_completion.status(), 500);
    assert_eq!(cli(&url, &["show", &b]), old);
    drop(server);
    let db = Connection::open(&f.db).unwrap();
    assert_eq!(totals(&db), before);
    db.execute_batch("DROP TRIGGER fail_related").unwrap();
    drop(db);
    let (_server, url) = f.server("");
    assert!(
        http()
            .post(format!("{url}/v1/issues"))
            .bearer_auth(USER)
            .json(&body)
            .send()
            .unwrap()
            .status()
            .is_success()
    );
}

#[test]
fn admitted_run_edits_declared_endpoints_and_keeps_activity_scoped() {
    use super::quarantine::{post, run_cli, stop};

    let f = Fixture::new();
    let (server, url) = f.server("");
    let source = new_issue(&url, "assigned issue");
    let (mut stream, first) = assignment(&url);
    let body = |execution: &str| json!({"execution_id":execution});
    let run_path = |run: &str, op: &str| format!("{url}/v1/runs/{run}/{op}");
    let first_run = first["run_id"].as_str().unwrap();
    let first_key = first["run_key"].as_str().unwrap();
    let first_owner = Uuid::new_v4().to_string();
    let new_child = |run: &str, key: &str, owner: &str, blocks: bool| {
        let mut args = vec!["propose", run, "--execution-id", owner, "--task", "child"];
        if blocks {
            args.push("--blocks-parent");
        }
        run_cli(&url, key, &args)["issue_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let finish = |run: &str, key: &str, owner: &str| {
        post(
            &run_path(run, "finish"),
            key,
            json!({"execution_id":owner,"report":{"process":{"status":"exited","code":0,"revision":f.revision}}}),
        )
        .error_for_status()
        .unwrap();
    };
    post(&run_path(first_run, "start"), first_key, body(&first_owner))
        .error_for_status()
        .unwrap();
    let old_child = new_child(first_run, first_key, &first_owner, true);
    let parent_version = cli(&url, &["show", &source])["version"].clone();
    post(
        &run_path(first_run, "handoff"),
        first_key,
        json!({"execution_id":first_owner,"base_version":parent_version}),
    )
    .error_for_status()
    .unwrap();
    finish(first_run, first_key, &first_owner);
    stop(&url, first_run, &first_owner);
    assert_eq!(set(&url, Method::DELETE, &source, &old_child, USER), 204);

    let assigned = frame(&mut stream);
    let run = assigned["run_id"].as_str().unwrap();
    let key = assigned["run_key"].as_str().unwrap();
    assert_eq!(
        cli(&url, &["show", &source])["run"]["id"],
        assigned["run_id"]
    );
    let peer = new_issue(&url, "peer");
    let other = new_issue(&url, "other peer");
    let owner = Uuid::new_v4().to_string();
    let wrong = Uuid::new_v4().to_string();
    let edit = |method, dependent: &str, prerequisite: &str| {
        set_as_run(&url, method, (dependent, prerequisite), run, &owner, key).as_u16()
    };
    assert_ne!(run, first_run);
    assert_eq!(edit(Method::DELETE, &source, &peer), 409);
    post(&run_path(run, "start"), key, body(&owner))
        .error_for_status()
        .unwrap();
    assert_eq!(
        set_as_run(&url, Method::DELETE, (&source, &peer), run, &wrong, key),
        403
    );
    assert_eq!(
        set_as_run(
            &url,
            Method::DELETE,
            (&source, &peer),
            first_run,
            &owner,
            key
        ),
        403
    );
    assert_eq!(
        set_as_run(
            &url,
            Method::DELETE,
            (&source, &peer),
            first_run,
            &first_owner,
            first_key
        ),
        403
    );
    assert_eq!(edit(Method::DELETE, &peer, &other), 403);
    assert_eq!(edit(Method::PUT, &old_child, &peer), 403);
    assert_eq!(set(&url, Method::PUT, &source, &peer, key), 403);
    assert_eq!(
        http()
            .put(format!("{url}/v1/issues/{source}/blockers/{peer}"))
            .query(&[("run_id", run)])
            .bearer_auth(USER)
            .send()
            .unwrap()
            .status(),
        422
    );
    let alias = cli(
        &url,
        &["create", "--task", "alias", "--duplicate-of", &source],
    );
    assert_eq!(
        edit(Method::PUT, alias["issue_id"].as_str().unwrap(), &peer),
        403
    );
    let child = new_child(run, key, &owner, false);
    let assert_pair = |first: &str, second: &str, first_actor: &str, second_actor: &str| {
        let a = issue_activity(&url, first, 0).pop().unwrap();
        let b = issue_activity(&url, second, 0).pop().unwrap();
        assert_eq!(a["sequence"], b["sequence"]);
        for (event, issue, actor) in [(&a, first, first_actor), (&b, second, second_actor)] {
            assert_eq!(event["kind"], "blocking_relations_added");
            assert_eq!(event["actor"], actor);
            assert_eq!(
                event["issue_version"],
                cli(&url, &["show", issue])["version"]
            );
            assert_eq!(
                event["run_id"],
                if actor == run {
                    json!(run)
                } else {
                    Value::Null
                }
            );
        }
    };
    let run_command = |verb: &str| {
        let requested = command()
            .env("SHUNT_RUN_KEY", key)
            .args([
                "--server",
                &url,
                "issue",
                verb,
                &peer,
                &source,
                "--run-id",
                run,
                "--execution-id",
                &owner,
            ])
            .output()
            .unwrap();
        assert!(
            requested.status.success() && requested.stdout.is_empty(),
            "{requested:?}"
        );
    };
    run_command("block");
    assert_pair(&source, &peer, run, "run");
    let blocked = cli(&url, &["show", &source]);
    let before_events = issue_activity(&url, &source, 0);
    assert_eq!(blocked["status"], "running");
    assert_eq!(blocked["blockers"][0]["issue_id"], peer);
    assert_eq!(edit(Method::PUT, &source, &peer), 204);
    assert_eq!(edit(Method::PUT, &peer, &source), 422);
    assert_eq!(cli(&url, &["show", &source]), blocked);
    assert_eq!(issue_activity(&url, &source, 0), before_events);
    run_command("unblock");
    assert_eq!(cli(&url, &["show", &source])["blockers"], json!([]));
    let after_removal = issue_activity(&url, &source, 0);
    assert_eq!(edit(Method::DELETE, &source, &peer), 204);
    assert_eq!(issue_activity(&url, &source, 0), after_removal);
    assert_eq!(edit(Method::PUT, &peer, &source), 204);
    assert_pair(&peer, &source, "run", run);
    assert_eq!(edit(Method::PUT, &child, &other), 204);
    assert_pair(&child, &other, "run", "run");
    assert_eq!(edit(Method::DELETE, &child, &other), 204);
    assert_eq!(edit(Method::PUT, &other, &child), 204);
    assert_pair(&other, &child, "run", "run");

    // The terminal entry change revokes writes before the executor settles.
    complete(&url, &source);
    assert_eq!(edit(Method::PUT, &peer, &source), 409);
    assert_eq!(edit(Method::DELETE, &other, &child), 409);
    assert_eq!(cli(&url, &["show", &peer])["blockers"][0]["complete"], true);
    finish(run, key, &owner);
    assert_eq!(edit(Method::DELETE, &other, &child), 403);
    stop(&url, run, &wrong);
    assert_eq!(cli(&url, &["show", &source])["run"]["stop_pending"], true);
    assert!(cli(&url, &["show", &peer])["run"].is_null());
    stop(&url, run, &owner);
    let next = frame(&mut stream);
    assert_ne!(next["run_id"], assigned["run_id"]);
    assert_eq!(cli(&url, &["show", &peer])["run"]["id"], next["run_id"]);
    drop(server);
}

#[test]
fn late_relation_projection_failure_rolls_back_run_edit() {
    use super::quarantine::post;

    let f = Fixture::new();
    let (server, url) = f.server("");
    let source = new_issue(&url, "author");
    let peer = new_issue(&url, "adjacent");
    let (_stream, offer) = assignment(&url);
    let run = offer["run_id"].as_str().unwrap();
    let key = offer["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4().to_string();
    post(
        &format!("{url}/v1/runs/{run}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    let view = |url: &str, issue: &str| (cli(url, &["show", issue]), issue_activity(url, issue, 0));
    let source_before = view(&url, &source);
    let peer_before = view(&url, &peer);
    drop(server);
    let db = Connection::open(&f.db).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_related BEFORE INSERT ON activity_related
        BEGIN SELECT RAISE(ABORT,'fixture late projection failure'); END;",
    )
    .unwrap();
    drop(db);
    let (_server, url) = f.server("");
    assert_eq!(
        set_as_run(&url, Method::PUT, (&source, &peer), run, &execution, key),
        500
    );
    assert_eq!(view(&url, &source), source_before);
    assert_eq!(view(&url, &peer), peer_before);
}
