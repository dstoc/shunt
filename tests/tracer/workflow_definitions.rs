use super::activity::{actor_queue, queue_frame, stop_activity_server};
use super::quarantine::post;
use super::*;

fn definition() -> Value {
    json!({
        "initial":"wait",
        "states":{"wait":"external_wait","work":"work","done":"terminal"},
        "actions":[{"id":"activate","from":"wait","to":"work","actors":["external:tracer"]},
                   {"id":"finish","from":"work","to":"done","actors":["run"]}]
    })
}

fn owner_read(url: &str, workflow: &str) -> reqwest::blocking::Response {
    http()
        .get(format!("{url}/v1/workflows/{workflow}"))
        .bearer_auth(USER)
        .send()
        .unwrap()
}

#[test]
fn owner_create_is_bounded_and_replays_the_same_published_revision() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    let route = format!("{url}/v1/workflows/review");
    for key in [EXTERNAL, RUNNER] {
        assert_eq!(post(&route, key, definition()).status(), 403);
        assert_eq!(
            http().get(&route).bearer_auth(key).send().unwrap().status(),
            403
        );
    }
    assert_eq!(owner_read(&url, "review").status(), 404);
    assert_eq!(
        post(
            &format!("{url}/v1/workflows/workflow-100"),
            USER,
            definition()
        )
        .status(),
        422
    );
    let mut invalid = definition();
    invalid["initial"] = json!("missing");
    assert_eq!(post(&route, USER, invalid).status(), 422);
    let mut oversized = definition();
    oversized["initial"] = json!("w".repeat(9000));
    assert_eq!(post(&route, USER, oversized).status(), 413);

    let created: Value = post(&route, USER, definition())
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(created["workflow_id"], "review");
    assert_eq!(created["definition"]["revision"], 3);
    let mut replay = definition();
    replay["actions"].as_array_mut().unwrap().reverse();
    assert_eq!(
        post(&route, USER, replay)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        created
    );
    let mut different = definition();
    different["initial"] = json!("work");
    assert_eq!(post(&route, USER, different).status(), 409);
    stop_activity_server(server);

    let db = Connection::open(&f.db).unwrap();
    let events: (i64, String, Option<String>, i64) = db
        .query_row(
            "SELECT count(*),actor,issue_id,definition_revision FROM activity
         WHERE kind='workflow_definition_published'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(events, (1, "user".into(), None, 3));
    drop(db);
    let (_server, url) = f.server("");
    assert_eq!(owner_read(&url, "review").json::<Value>().unwrap(), created);
}

#[test]
fn publication_failure_rolls_back_the_definition_and_activity() {
    let f = Fixture::new();
    let (server, _) = f.server("");
    stop_activity_server(server);
    fail_activity(&f.db, "workflow_definition_published");
    let (server, url) = f.server("");
    assert_eq!(
        post(&format!("{url}/v1/workflows/review"), USER, definition()).status(),
        500
    );
    assert_eq!(owner_read(&url, "review").status(), 404);
    stop_activity_server(server);
    let db = Connection::open(&f.db).unwrap();
    let counts: (i64, i64) = db
        .query_row(
            "SELECT (SELECT count(*) FROM workflow_definitions), (SELECT count(*) FROM activity)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(counts, (1, 0));
    db.execute_batch("DROP TRIGGER injected_failure").unwrap();
    drop(db);
    let (_server, url) = f.server("");
    let created: Value = post(&format!("{url}/v1/workflows/review"), USER, definition())
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(created["definition"]["revision"], 3);
}

#[test]
fn issue_feeds_checkpoint_across_workflow_publications_without_exposing_them() {
    let mut f = Fixture::new();
    let (server, url) = f.server("");
    let route = format!("{url}/v1/workflows");
    let first: Value = post(&format!("{route}/review"), USER, definition())
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let issue = cli(
        &url,
        &[
            "create",
            "--task",
            "review this",
            "--workflow-revision",
            "3",
        ],
    );
    let issue = issue["issue_id"].as_str().unwrap();
    let issue_route = format!("{url}/v1/issues/{issue}/activity");
    let mut issue_feed = activity::stream(&format!("{issue_route}?after=2"));
    let (queue, frames) = actor_queue(&url, &["--state", "wait", "--after", "2"]);
    let opened = json!({"type":"opened","high_water":2});
    assert_eq!(frame(&mut issue_feed), opened);
    assert_eq!(queue_frame(&frames), opened);
    post(&format!("{route}/other"), USER, definition())
        .error_for_status()
        .unwrap();
    let checkpoint = json!({"type":"checkpoint","phase":"tail","through":3});
    assert_eq!(frame(&mut issue_feed), checkpoint);
    assert_eq!(queue_frame(&frames), checkpoint);
    drop(issue_feed);
    drop(queue);

    assert_eq!(
        http()
            .patch(format!("{url}/v1/issues/{issue}"))
            .bearer_auth(USER)
            .json(&json!({"base_version":1,"task":"review this again"}))
            .send()
            .unwrap()
            .status(),
        204
    );
    let mut issue_feed = activity::stream(&format!("{issue_route}?after=3"));
    let (queue, frames) = actor_queue(&url, &["--state", "wait", "--after", "3"]);
    assert_eq!(frame(&mut issue_feed)["high_water"], 4);
    assert_eq!(queue_frame(&frames)["high_water"], 4);
    for packet in [frame(&mut issue_feed), queue_frame(&frames)] {
        assert_eq!(packet["event"]["kind"], "issue_edited");
        assert_eq!(packet["event"]["sequence"], 4);
    }
    drop(issue_feed);
    drop(queue);
    stop_activity_server(server);

    let bundle = f.root.path().join("bundle");
    let restore = f.root.path().join("restored");
    for (verb, sources) in [
        ("create", [&f.db, &bundle]),
        ("restore", [&bundle, &restore]),
    ] {
        let output = command()
            .args(["backup", verb])
            .args(sources)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    f.db = restore.join("shunt.sqlite");
    let (_server, url) = f.server("");
    assert_eq!(owner_read(&url, "review").json::<Value>().unwrap(), first);
    let (queue, frames) = actor_queue(&url, &["--state", "wait", "--snapshot", "--after", "3"]);
    let snapshot = queue_frame(&frames);
    assert_eq!(snapshot["high_water"], 4);
    assert_eq!(snapshot["issues"][0]["issue_id"], issue);
    assert_eq!(queue_frame(&frames)["event"]["sequence"], 4);
    drop(queue);
}
