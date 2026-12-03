use super::activation::{imported, installed};
use super::blockers::{complete, issue_activity, new_issue};
use super::duplicates::duplicate_cli;
use super::quarantine::{post, stop};
use super::restore::restore_copy;
use super::*;
use rusqlite::params;

pub(super) fn export(url: &str, since: &str, until: &str, cursor: Option<&str>) -> Value {
    let mut command = command();
    command.env("SHUNT_USER_KEY", USER).args([
        "--server", url, "usage", "export", "--since", since, "--until", until,
    ]);
    if let Some(cursor) = cursor {
        command.args(["--cursor", cursor]);
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn accepted(url: &str, task: &str, usage: Value) -> (String, String, String, Value) {
    let issue = new_issue(url, task);
    let (_stream, offer) = assignment(url);
    let run = offer["run_id"].as_str().unwrap().to_owned();
    let key = offer["run_key"].as_str().unwrap().to_owned();
    let execution = Uuid::new_v4().to_string();
    post(
        &format!("{url}/v1/runs/{run}/start"),
        &key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    assert_eq!(
        http()
            .get(format!("{url}/v1/runs/usage?since=0&until=1"))
            .bearer_auth(&key)
            .send()
            .unwrap()
            .status(),
        403
    );
    let body = json!({"execution_id":execution,"report":{
        "process":{"status":"exited","code":7,"revision":"fixture"},
        "usage":usage
    }});
    let route = format!("{url}/v1/runs/{run}/finish");
    let reply = post(&route, &key, body.clone())
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .unwrap();
    assert_eq!(
        post(&route, &key, body)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        reply
    );
    stop(url, &run, &execution);
    (issue, run, key, reply)
}

fn timestamp(db: &Connection, run: &str, when: i64) {
    assert_eq!(
        db.execute(
            "UPDATE activity SET timestamp=? WHERE run_id=?
         AND kind IN ('run_finished','run_cancelled_before_start','run_blocked_before_start')",
            params![when, run],
        )
        .unwrap(),
        1,
        "exactly one terminal event even after replay"
    );
    assert_eq!(
        db.execute(
            "UPDATE runs SET settlement_timestamp=? WHERE id=? AND settlement_sequence IS NOT NULL",
            params![when, run],
        )
        .unwrap(),
        1,
    );
}

#[test]
fn owner_exports_settlement_windows_and_resumes_through_timestamp_ties() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    let empty = json!({"items":[], "next_cursor":null});
    assert_eq!(export(&url, "100", "110", None), empty);
    let seed = new_issue(&url, "settled seed issue");
    complete(&url, &seed);
    drop(server);
    let db = Connection::open(&f.db).unwrap();
    db.execute(
        "WITH RECURSIVE numbers(n) AS (
             SELECT 1 UNION ALL SELECT n+1 FROM numbers WHERE n<100000
         )
         INSERT INTO activity(timestamp,kind,actor,issue_id,workflow_state)
         SELECT CASE WHEN n<=50000 THEN 90 ELSE 100 END,
             'artifact_published','user',?,'done' FROM numbers",
        [&seed],
    )
    .unwrap();
    drop(db);

    let (server, url) = f.server("");
    assert_eq!(export(&url, "100", "110", None), empty);
    let (first, first_run, first_key, first_receipt) = accepted(
        &url,
        "failed command with usage",
        json!({"input_tokens":11,"output_tokens":0,"cache_write_tokens":-1,"scope":"per_attempt"}),
    );
    let cancelled = new_issue(&url, "complete before start");
    let (_stream, offer) = assignment(&url);
    let cancelled_run = offer["run_id"].as_str().unwrap();
    complete(&url, &cancelled);
    let ties: Vec<_> = (0..31)
        .map(|n| {
            let (issue, run, _, _) = accepted(&url, &format!("timestamp tie {n}"), Value::Null);
            (issue, run)
        })
        .collect();
    let (_, outside, _, _) = accepted(&url, "at exclusive end", Value::Null);
    drop(server);
    let db = Connection::open(&f.db).unwrap();
    for (run, when) in [(&*first_run, 105), (cancelled_run, 100), (&*outside, 110)] {
        timestamp(&db, run, when);
    }
    for (_, run) in &ties {
        timestamp(&db, run, 100);
    }
    drop(db);

    let (server, url) = f.server("");
    let endpoint = format!("{url}/v1/runs/usage");
    for key in [None, Some(RUNNER), Some(EXTERNAL), Some(&first_key)] {
        let request = http()
            .get(&endpoint)
            .query(&[("since", "100"), ("until", "110")]);
        let response = match key {
            Some(key) => request.bearer_auth(key),
            None => request,
        }
        .send()
        .unwrap();
        assert_eq!(response.status(), 403);
    }
    let first_page = export(&url, "100", "110", None);
    let items = first_page["items"].as_array().unwrap();
    assert_eq!(items.len(), 32);
    assert_eq!(
        items[0],
        json!({"issue_id":cancelled,"run_id":cancelled_run,
        "settled_at":100,"outcome":null,"recovery":"cancelled_before_start","usage":null})
    );
    for (row, (issue, run)) in items[1..].iter().zip(&ties) {
        assert_eq!(row["issue_id"], *issue);
        assert_eq!(row["run_id"], *run);
        assert_eq!(row["settled_at"], 100);
        assert!(row["usage"].is_null());
    }
    let cursor = first_page["next_cursor"].as_str().unwrap();
    let page: Value = http()
        .get(&endpoint)
        .bearer_auth(USER)
        .query(&[("since", "100"), ("until", "110")])
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(page, first_page);
    assert_eq!(export(&url, "106", "110", None), empty);
    let continued = export(&url, "100", "110", Some(cursor));
    assert_eq!(
        continued,
        json!({"items":[
        {"issue_id":first,"run_id":first_run,"settled_at":105,
         "outcome":"stalled","recovery":null,"usage":first_receipt["usage"]}
    ],"next_cursor":null})
    );
    let per_run = cli(&url, &["usage", &first, "--run", &first_run]);
    assert_eq!(per_run["usage"], continued["items"][0]["usage"]);
    for query in [
        vec![("since", "100"), ("until", "111"), ("cursor", cursor)],
        vec![("since", "110"), ("until", "110")],
        vec![("since", "100"), ("until", "110"), ("cursor", "malformed")],
    ] {
        assert_eq!(
            http()
                .get(&endpoint)
                .bearer_auth(USER)
                .query(&query)
                .send()
                .unwrap()
                .status(),
            422
        );
    }

    let (late, late_run, _, _) = accepted(&url, "settles after the snapshot", Value::Null);
    drop(server);
    let db = Connection::open(&f.db).unwrap();
    timestamp(&db, &late_run, 100);
    drop(db);
    let (_server, url) = f.server("");
    assert_eq!(export(&url, "100", "110", Some(cursor)), continued);
    let fresh = export(&url, "100", "110", None);
    assert_eq!(fresh["items"], first_page["items"]);
    let tail = export(&url, "100", "110", fresh["next_cursor"].as_str());
    assert_eq!(
        tail,
        json!({"items":[
        {"issue_id":late,"run_id":late_run,"settled_at":100,
         "outcome":"stalled","recovery":null,"usage":null},
        continued["items"][0],
    ],"next_cursor":null})
    );
}

#[test]
fn duplicate_fences_export_at_their_exact_events_and_survive_restore() {
    let mut f = Fixture::new();
    let (server, url) = installed(&f);
    let done = new_issue(&url, "completed canonical target");
    complete(&url, &done);
    let pending = imported(&url, "target awaiting external activation");
    let alias = new_issue(&url, "primary fence");
    let (_stream, primary) = assignment(&url);
    duplicate_cli(&url, &["add", &alias, &done]);

    let dependent = cli(
        &url,
        &["create", "--task", "related fence", "--blocked-by", &alias],
    );
    let dependent = dependent["issue_id"].as_str().unwrap();
    let (_stream, retargeted) = assignment(&url);
    duplicate_cli(&url, &["move", &alias, &done, &pending]);
    duplicate_cli(&url, &["move", &alias, &pending, &done]);

    let (_stream, new_link) = assignment(&url);
    let created = cli(
        &url,
        &[
            "create",
            "--task",
            "create with related fence",
            "--duplicate-of",
            &pending,
            "--blocks",
            dependent,
        ],
    );
    let created = created["issue_id"].as_str().unwrap();
    let cases = [
        (
            &*alias,
            &primary["run_id"],
            "duplicate_changed",
            "duplicate_before_start",
        ),
        (
            dependent,
            &retargeted["run_id"],
            "blocker_resolution_changed",
            "blocked_before_start",
        ),
        (
            dependent,
            &new_link["run_id"],
            "blocking_relations_added",
            "blocked_before_start",
        ),
    ];
    let expected: Vec<_> = cases
        .iter()
        .map(|(issue, run, kind, recovery)| {
            let event = issue_activity(&url, issue, 0)
                .into_iter()
                .find(|event| event["kind"] == *kind && event["run_id"] == **run)
                .expect("exact terminal projection");
            if *kind == "blocking_relations_added" {
                assert_eq!(
                    issue_activity(&url, created, 0)[0]["sequence"],
                    event["sequence"]
                );
            }
            (
                event["sequence"].as_i64().unwrap(),
                json!({
                    "issue_id":issue,"run_id":run,"settled_at":event["timestamp"],
                    "outcome":null,"recovery":recovery,"usage":null
                }),
            )
        })
        .collect();
    let active_issue = new_issue(&url, "run-authored relation");
    let (_stream, active) = assignment(&url);
    let run = active["run_id"].as_str().unwrap();
    let key = active["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    let path = format!("{url}/v1/runs/{run}");
    post(
        &format!("{path}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    post(
        &format!("{path}/proposals"),
        key,
        json!({
            "execution_id":execution,"request_id":Uuid::new_v4(),
            "task":"proposed child","blocks_parent":true
        }),
    )
    .error_for_status()
    .unwrap();
    let mut expected = expected;
    let page = |url, expected: &[(i64, Value)]| {
        let mut ordered = expected.to_vec();
        ordered.sort_by_key(|(sequence, row)| (row["settled_at"].as_i64().unwrap(), *sequence));
        let items: Vec<_> = ordered.into_iter().map(|(_, row)| row).collect();
        assert_eq!(
            export(url, "0", "9223372036854775807", None),
            json!({"items":items,"next_cursor":null})
        );
    };
    page(&url, &expected);
    let proposal = issue_activity(&url, &active_issue, 0)
        .into_iter()
        .find(|event| event["kind"] == "blocking_relations_added" && event["run_id"] == run)
        .expect("nonterminal related author reference");
    post(
        &format!("{path}/finish"),
        key,
        json!({"execution_id":execution,"report":{
            "process":{"status":"exited","code":7,"revision":"fixture"}
        }}),
    )
    .error_for_status()
    .unwrap();
    let finished = issue_activity(&url, &active_issue, proposal["sequence"].as_i64().unwrap())
        .into_iter()
        .find(|event| event["kind"] == "run_finished")
        .unwrap();
    expected.push((
        finished["sequence"].as_i64().unwrap(),
        json!({
            "issue_id":active_issue,"run_id":run,"settled_at":finished["timestamp"],
            "outcome":"stalled","recovery":null,"usage":null
        }),
    ));
    stop(&url, run, &execution.to_string());
    page(&url, &expected);
    f.db = restore_copy(&f, server).join("shunt.sqlite");
    let (_server, url) = f.server("");
    page(&url, &expected);
}
