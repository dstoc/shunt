use super::*;

const BY_TASK: &str = include_str!("../fixtures/routing/dispatch-by-task.rego");

#[test]
fn replace_policy_routes_each_ready_issue_and_preserves_the_claim_through_restart() {
    let f = Fixture::new();
    let (server, url) = f.server("frozen guidance");
    let api = http();
    let route = format!("{url}/v1/policy");
    let get = |key| api.get(&route).bearer_auth(key).send().unwrap();
    let put = |key, revision, source| {
        api.put(&route)
            .bearer_auth(key)
            .json(&json!({"base_revision":revision, "source":source}))
            .send()
            .unwrap()
    };
    let original: Value = get(USER).error_for_status().unwrap().json().unwrap();
    assert_eq!(original["revision"], 1);
    for key in [RUNNER, EXTERNAL] {
        assert_eq!(get(key).status(), 403);
        assert_eq!(put(key, 1, BY_TASK).status(), 403);
    }
    for rejected in [
        "not rego",
        "package route\nchoices := time.now_ns() if { false }",
    ] {
        assert_eq!(put(USER, 1, rejected).status(), 422);
        assert_eq!(get(USER).json::<Value>().unwrap(), original);
    }
    let installed = put(USER, 1, BY_TASK)
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .unwrap();
    assert_eq!(installed, json!({"revision":2, "source":BY_TASK}));
    assert_eq!(put(USER, 1, BY_TASK).status(), 409);
    let create = |task| {
        cli(&url, &["create", "--task", task])["issue_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let error = create("empty result");
    let waiting = create("wait for capacity");
    let eligible = create("eligible");
    // No runner has connected. An invalid result is observable independently of demand.
    wait_until(|| cli(&url, &["show", &error])["status"] == "routing_error");
    wait_until(|| cli(&url, &["show", &waiting])["hold_reason"] == "no eligible runner capacity");
    let (_stream, frozen) = assignment(&url);
    assert_eq!(get(frozen["run_key"].as_str().unwrap()).status(), 403);
    assert_eq!(
        put(frozen["run_key"].as_str().unwrap(), 2, BY_TASK).status(),
        403
    );
    let launch = cli(&url, &["show", &eligible])["run"]["launch"].clone();
    assert_eq!(launch["policy_revision"], 2);
    assert_eq!(launch["task"], "eligible");
    assert_eq!(launch["model"], frozen["model"]);
    assert_eq!(launch["effort"], frozen["effort"]);

    // Pause after claim and before start. A valid source can return invalid rows at runtime.
    let malformed = "package route\nchoices := [{\"model\":\"local-command\"}]";
    let replacement = put(USER, 2, malformed)
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .unwrap();
    wait_until(|| cli(&url, &["show", &waiting])["status"] == "routing_error");
    assert_eq!(cli(&url, &["show", &eligible])["run"]["launch"], launch);
    drop(server);
    let (server, url) = f.server("changed guidance");
    assert_eq!(
        api.get(format!("{url}/v1/policy"))
            .bearer_auth(USER)
            .send()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        replacement
    );
    let (_replay_stream, replay) = assignment(&url);
    assert!(replay == frozen);
    let runner = run_runner(&url, "cat >/dev/null; echo policy-frozen", &[], None);
    wait_until(|| cli(&url, &["show", &eligible])["run"]["phase"] == "settled");
    let view = cli(&url, &["show", &eligible]);
    assert_eq!(view["run"]["launch"], launch);
    assert_eq!(view["run"]["logs"][0]["text"], "policy-frozen\n");
    drop(runner);
    drop(server);
    let db = Connection::open(&f.db).unwrap();
    let unrelated: i64 = db.query_row("SELECT count(*) FROM activity WHERE kind NOT IN
        ('issue_created','run_assigned','run_started','log_appended','run_finished','local_stop_verified')",[],|r|r.get(0)).unwrap();
    assert_eq!(unrelated, 0);
}
