use super::*;
use reqwest::blocking::Response;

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

fn stream(route: &str) -> BufReader<Response> {
    BufReader::new(read(route, EXTERNAL).error_for_status().unwrap())
}

fn frame(input: &mut BufReader<Response>) -> Value {
    for line in input.lines() {
        if let Some(data) = line.unwrap().strip_prefix("data:") {
            return serde_json::from_str(data).unwrap();
        }
    }
    panic!("stream ended before expected frame")
}

fn checkpoint(phase: &str, through: i64) -> Value {
    json!({"type":"checkpoint","phase":phase,"through":through})
}

fn create(url: &str, task: &str) -> String {
    cli(url, &["create", "--task", task])["issue_id"]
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

#[test]
fn scoped_subscriber_resumes_after_restart_and_completes_the_version_it_inspects() {
    let f = Fixture::new();
    let (server, url) = f.server("private launch guidance");
    let a = create(&url, "private task A");
    let route = format!("{url}/v1/issues/{a}/activity");
    let mut sub = stream(&format!("{route}?state=implement&snapshot=true"));
    let snapshot = frame(&mut sub);
    assert_eq!(snapshot["type"], "snapshot");
    assert_eq!(snapshot["issue"]["version"], 1);
    assert_eq!(snapshot["high_water"], 1);
    let assignment = assignment(&url);
    let assigned = event(&mut sub, "tail", 2, "run_assigned", "updated");
    assert_eq!(assigned["issue_version"], 2);
    assert_eq!(frame(&mut sub), checkpoint("tail", 2));
    drop(sub);
    let b = create(&url, "private unrelated task B");
    let run = assignment["run_id"].as_str().unwrap();
    let key = assignment["run_key"].as_str().unwrap();
    let run_url = format!("{url}/v1/runs/{run}");
    write(
        &format!("{run_url}/start"),
        key,
        json!({"execution_id":Uuid::new_v4()}),
    )
    .error_for_status()
    .unwrap();
    write(
        &format!("{run_url}/logs"),
        key,
        json!({"sequence":1,"stream":"stdout","text":"private log text","truncated":false}),
    )
    .error_for_status()
    .unwrap();
    write(
        &format!("{url}/v1/issues/{b}/workflow/complete"),
        EXTERNAL,
        json!({"base_version":1}),
    )
    .error_for_status()
    .unwrap();
    for rejected in [USER, RUNNER, key] {
        assert_eq!(read(&route, rejected).status(), 403);
    }
    let stale = write(
        &format!("{url}/v1/issues/{a}/workflow/complete"),
        EXTERNAL,
        json!({"base_version":assigned["issue_version"]}),
    );
    assert_eq!(stale.status(), 409);
    drop(server);

    let (_server, url) = f.server("");
    let workflow = format!("{url}/v1/issues/{a}/workflow");
    let route = format!("{url}/v1/issues/{a}/activity");
    let resume = format!("{route}?snapshot=true&state=implement&after=2");
    let mut sub = stream(&resume);
    let snapshot = frame(&mut sub);
    assert_eq!(snapshot["high_water"], 6);
    assert_eq!(snapshot["issue"]["version"], 3);
    let first = event(&mut sub, "replay", 4, "run_started", "updated");
    drop(sub); // loss before acknowledging a page may redeliver the first event
    let mut sub = stream(&resume);
    assert_eq!(frame(&mut sub), snapshot);
    assert_eq!(
        event(&mut sub, "replay", 4, "run_started", "updated"),
        first
    );
    let logged = event(&mut sub, "replay", 5, "log_appended", "updated");
    assert_eq!(first["issue_version"], logged["issue_version"]);
    assert_eq!(frame(&mut sub), checkpoint("replay", 6));
    let view: Value = read(&workflow, EXTERNAL).json().unwrap();
    let result: Value = write(
        &format!("{workflow}/complete"),
        EXTERNAL,
        json!({"base_version":view["version"]}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    let exit = event(&mut sub, "tail", 7, "issue_transitioned", "exited");
    assert_eq!(exit["actor"], "external:tracer");
    assert!(exit["run_id"].is_null());
    assert_eq!(exit["action"], "complete");
    assert_eq!(exit["from_state"], "implement");
    assert_eq!(exit["workflow_state"], "done");
    assert_eq!(exit["issue_version"], result["version"]);
    assert_eq!(frame(&mut sub), checkpoint("tail", 7));
    for packet in [&snapshot, &assigned, &first, &logged, &exit] {
        let text = packet.to_string();
        for private in [
            b.as_str(),
            key,
            USER,
            RUNNER,
            EXTERNAL,
            SEED,
            "private task",
            "private launch",
            "private log",
        ] {
            assert!(!text.contains(private), "out-of-scope value in activity");
        }
    }
    let mut filtered = stream(&format!(
        "{route}?snapshot=true&after=0&state=implement&kind=run_assigned"
    ));
    assert_eq!(
        frame(&mut filtered),
        json!({"type":"snapshot","high_water":7,"issue":null})
    );
    event(&mut filtered, "replay", 1, "issue_created", "entered");
    event(&mut filtered, "replay", 2, "run_assigned", "updated");
    event(&mut filtered, "replay", 7, "issue_transitioned", "exited");
    assert_eq!(frame(&mut filtered), checkpoint("replay", 7));

    assert_eq!(read(&format!("{route}?after=8"), EXTERNAL).status(), 409);
    assert_eq!(read(&format!("{route}?after=-1"), EXTERNAL).status(), 422);
    assert_eq!(
        read(&format!("{route}?history_through=8"), EXTERNAL).status(),
        409
    );
    assert_eq!(read(&format!("{route}?scope=all"), EXTERNAL).status(), 400);
    assert_eq!(
        read(&format!("{route}?since=20&until=20"), EXTERNAL).status(),
        422
    );
    assert_eq!(
        read(
            &format!("{url}/v1/issues/{}/activity", Uuid::new_v4()),
            EXTERNAL
        )
        .status(),
        404
    );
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
    for id in std::iter::repeat_n(&b, 64).chain([&a, &a]) {
        db.execute(
            "INSERT INTO activity(timestamp,kind,actor,issue_id,workflow_state)
            VALUES(20,'log_appended','fixture',?,'implement')",
            [id],
        )
        .unwrap();
    }
    db.execute("UPDATE activity SET timestamp=19 WHERE sequence=68", [])
        .unwrap();
    drop(db);
    let (_server, url) = f.server("");
    let route = format!("{url}/v1/issues/{a}/activity");
    let mut sub = stream(&format!(
        "{route}?snapshot=true&after=1&since=19&until=20&kind=log_appended"
    ));
    let opened = frame(&mut sub);
    assert_eq!(opened["high_water"], 68);
    assert_eq!(opened["issue"]["issue_id"], a);
    assert_eq!(frame(&mut sub), checkpoint("replay", 65));
    let historical = event(&mut sub, "replay", 68, "log_appended", "updated");
    assert!(historical["issue_version"].is_null());
    assert_eq!(frame(&mut sub), checkpoint("replay", 68));
    drop(sub);
    let mut sub = stream(&format!(
        "{route}?since=19&until=20&after=65&history_through=68"
    ));
    assert_eq!(frame(&mut sub)["high_water"], 68);
    assert_eq!(
        event(&mut sub, "replay", 68, "log_appended", "updated"),
        historical
    );
    assert_eq!(frame(&mut sub), checkpoint("replay", 68));
    write(
        &format!("{url}/v1/issues/{a}/workflow/complete"),
        EXTERNAL,
        json!({"base_version":1}),
    )
    .error_for_status()
    .unwrap();
    event(&mut sub, "tail", 69, "issue_transitioned", "updated");
    assert_eq!(frame(&mut sub), checkpoint("tail", 69));
    drop(sub);
    let mut resume = stream(&format!(
        "{route}?since=19&until=20&after=65&history_through=68"
    ));
    assert_eq!(frame(&mut resume)["high_water"], 69);
    event(&mut resume, "replay", 68, "log_appended", "updated");
    assert_eq!(frame(&mut resume), checkpoint("replay", 68));
    event(&mut resume, "replay", 69, "issue_transitioned", "updated");
    assert_eq!(frame(&mut resume), checkpoint("replay", 69));
}
