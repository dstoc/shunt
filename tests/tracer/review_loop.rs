use super::*;
use reqwest::blocking::Response;

const REVIEWER: &str = "review_synthetic";
const DEFINITION: &str = r#"{
    "revision":13,"initial_external_wait":"queue",
    "activate":{"actor":"external:tracer","to_work":"work"},
    "complete":{"to_terminal":"accepted"},
    "review":{"state":"review","reviewer":"external:reviewer","evidence":{"kind":"file","name":"proof"}}
}"#;

fn ok(response: Response) -> Value {
    response.error_for_status().unwrap().json().unwrap()
}

fn post(route: &str, key: &str, body: Value) -> Response {
    http()
        .post(route)
        .bearer_auth(key)
        .json(&body)
        .send()
        .unwrap()
}

fn get(route: &str, key: &str) -> Response {
    http().get(route).bearer_auth(key).send().unwrap()
}

fn setup(f: &Fixture) -> (Process, String) {
    let definition = f.root.path().join("review.json");
    fs::write(&definition, DEFINITION).unwrap();
    f.server_with_roles("", "127.0.0.1:0", Some(&definition), Some(REVIEWER))
}

fn issue(url: &str, args: &[&str]) -> String {
    cli(
        url,
        &[&["create", "--task", "review loop fixture"], args].concat(),
    )["issue_id"]
        .as_str()
        .unwrap()
        .into()
}

fn version(url: &str, id: &str) -> i64 {
    cli(url, &["show", id])["version"].as_i64().unwrap()
}

fn action(url: &str, issue: &str, action: &str, key: &str, version: i64) -> Response {
    post(
        &format!("{url}/v1/issues/{issue}/workflow/{action}"),
        key,
        json!({"base_version":version}),
    )
}

struct Attempt {
    path: String,
    id: String,
    key: String,
    owner: Uuid,
}

impl Attempt {
    fn new(url: &str, assignment: Value) -> Self {
        let id = assignment["run_id"].as_str().unwrap().to_owned();
        assert_eq!(assignment.as_object().unwrap().len(), 4);
        Self {
            path: format!("{url}/v1/runs/{id}"),
            id,
            key: assignment["run_key"].as_str().unwrap().to_owned(),
            owner: Uuid::new_v4(),
        }
    }

    fn start(&self) -> Response {
        post(
            &format!("{}/start", self.path),
            &self.key,
            json!({"execution_id":self.owner}),
        )
    }

    fn submit(&self, execution: Uuid, base: i64) -> Response {
        post(
            &format!("{}/workflow/submit_for_review", self.path),
            &self.key,
            json!({"execution_id":execution,"report":{"base_version":base}}),
        )
    }

    fn finish(&self) -> Value {
        ok(post(
            &format!("{}/finish", self.path),
            &self.key,
            json!({"execution_id":self.owner,"report":{"process":{"status":"exited","code":0,"revision":"fixture"}}}),
        ))
    }

    fn stop(&self, execution: Uuid) {
        post(
            &format!("{}/ownership", self.path),
            RUNNER,
            json!({"execution_id":execution,"observation":"stopped"}),
        )
        .error_for_status()
        .unwrap();
    }
}

#[test]
fn exact_roles_and_work_entries_control_review_and_reopen() {
    let f = Fixture::new();
    let (server, url) = setup(&f);
    let unrelated = issue(&url, &[]);
    ok(action(&url, &unrelated, "complete", EXTERNAL, 1));
    assert_eq!(
        action(&url, &unrelated, "accept", REVIEWER, 2).status(),
        403
    );
    let id = issue(&url, &["--workflow-revision", "13"]);
    let route = format!("{url}/v1/issues/{id}/workflow");
    assert_eq!(get(&route, REVIEWER).status(), 403);
    ok(action(&url, &id, "activate", EXTERNAL, 1));
    let (stream, assignment) = assignment(&url);
    let first = Attempt::new(&url, assignment);
    let assigned = version(&url, &id);
    assert_eq!(first.submit(first.owner, assigned).status(), 409);
    assert_eq!(first.start().status(), 204);
    let running = version(&url, &id);
    assert_eq!(first.submit(Uuid::new_v4(), running).status(), 403);
    assert_eq!(first.submit(first.owner, assigned).status(), 409);
    assert_eq!(
        ok(get(&format!("{}/workflow", first.path), &first.key))["available_actions"],
        json!(["submit_for_review"])
    );
    assert_eq!(
        ok(first.submit(first.owner, running))["workflow_state"],
        "review"
    );
    let selected = publish_proof(&url, &id);
    let review = version(&url, &id);
    assert_eq!(ok(get(&route, EXTERNAL))["available_actions"], json!([]));
    assert_eq!(
        ok(get(&route, REVIEWER))["available_actions"],
        json!(["accept"])
    );
    for wrong in [EXTERNAL, USER, RUNNER, &first.key] {
        assert_eq!(action(&url, &id, "accept", wrong, review).status(), 403);
    }
    assert_eq!(action(&url, &id, "accept", REVIEWER, running).status(), 409);
    assert_eq!(version(&url, &id), review);
    assert_eq!(
        ok(accept_proof(&url, &id, review, &selected))["workflow_state"],
        "accepted"
    );
    let accepted = version(&url, &id);
    assert_eq!(
        ok(get(&route, USER))["available_actions"],
        json!(["reopen"])
    );
    assert_eq!(
        action(&url, &id, "reopen", REVIEWER, accepted).status(),
        403
    );
    let reopened = ok(action(&url, &id, "reopen", USER, accepted));
    assert_eq!(reopened["workflow_state"], "work");
    assert_eq!(reopened["state_entry_version"], accepted + 1);
    let new_entry = version(&url, &id);
    assert_eq!(first.submit(first.owner, new_entry).status(), 409);
    assert_eq!(
        ok(get(&format!("{}/workflow", first.path), &first.key))["available_actions"],
        json!([])
    );
    let result = first.finish();
    assert_eq!(result["outcome"], "progress");
    assert_eq!(first.finish(), result);
    first.stop(Uuid::new_v4());
    let held = cli(&url, &["show", &id]);
    assert_eq!(held["run"]["id"], first.id);
    assert_eq!(held["run"]["stop_pending"], true);
    assert_eq!(held["status"], "waiting");
    drop(stream);
    drop(server);

    let (_server, url) = f.server_with_roles("", "127.0.0.1:0", None, Some(REVIEWER));
    let mut stream = assignments(&url);
    let first = Attempt {
        path: format!("{url}/v1/runs/{}", first.id),
        ..first
    };
    assert_eq!(first.finish(), result);
    first.stop(first.owner);
    let next = Attempt::new(&url, frame(&mut stream));
    assert_ne!(next.id, first.id);
    assert_eq!(next.start().status(), 204);
    let launch = ok(get(&format!("{}/launch", next.path), &next.key));
    assert_eq!(launch["issue_id"], id);
    assert_eq!(launch["state_entry_version"], new_entry);
    let second_review = ok(next.submit(next.owner, version(&url, &id)));
    assert_eq!(second_review["workflow_state"], "review");
    assert!(second_review["state_entry_version"].as_i64().unwrap() > review);
}

fn reopen_dependent(admitted: bool) {
    let f = Fixture::new();
    let (server, url) = setup(&f);
    let root = issue(&url, &["--workflow-revision", "13"]);
    let alias = issue(&url, &["--duplicate-of", &root]);
    let dependent = issue(&url, &["--blocked-by", &root, "--blocked-by", &alias]);
    let unrelated = issue(&url, &[]);
    ok(action(&url, &unrelated, "complete", EXTERNAL, 1));
    let unrelated_version = version(&url, &unrelated);
    ok(action(
        &url,
        &root,
        "activate",
        EXTERNAL,
        version(&url, &root),
    ));
    let (mut stream, assignment) = assignment(&url);
    let first = Attempt::new(&url, assignment);
    assert_eq!(first.start().status(), 204);
    ok(first.submit(first.owner, version(&url, &root)));
    assert_eq!(first.finish()["outcome"], "progress");
    assert_eq!(cli(&url, &["show", &root])["status"], "external_wait");
    let selected = publish_proof(&url, &root);
    ok(accept_proof(&url, &root, version(&url, &root), &selected));
    first.stop(first.owner);
    let dependent_run = Attempt::new(&url, frame(&mut stream));
    assert_eq!(
        cli(&url, &["show", &dependent])["run"]["id"],
        dependent_run.id
    );
    if admitted {
        assert_eq!(dependent_run.start().status(), 204);
    }
    let dependent_version = version(&url, &dependent);
    let reopen = ok(action(&url, &root, "reopen", USER, version(&url, &root)));
    let changed = cli(&url, &["show", &dependent]);
    assert_eq!(changed["version"], dependent_version + 1);
    assert_eq!(
        changed["status"],
        if admitted { "running" } else { "blocked" }
    );
    let blockers = changed["blockers"].as_array().unwrap();
    assert_eq!(blockers.len(), 2);
    for blocker in blockers {
        assert_eq!(blocker["canonical_issue_id"], root);
        assert_eq!(blocker["complete"], false);
    }
    assert_eq!(version(&url, &unrelated), unrelated_version);
    if admitted {
        let result = dependent_run.finish();
        assert_eq!(dependent_run.finish(), result);
        dependent_run.stop(Uuid::new_v4());
        assert_eq!(cli(&url, &["show", &root])["run"]["id"], first.id);
        assert_eq!(
            cli(&url, &["show", &dependent])["run"]["stop_pending"],
            true
        );
        dependent_run.stop(dependent_run.owner);
    } else {
        assert_eq!(dependent_run.start().status(), 403);
    }
    let next = Attempt::new(&url, frame(&mut stream));
    assert_eq!(cli(&url, &["show", &root])["run"]["id"], next.id);
    assert_eq!(next.start().status(), 204);
    let launch = ok(get(&format!("{}/launch", next.path), &next.key));
    assert_eq!(launch["state_entry_version"], reopen["state_entry_version"]);
    drop(stream);
    drop(server);
    let connection = Connection::open(&f.db).unwrap();
    let event: (i64, Option<String>) = connection
        .query_row(
            "SELECT count(*),r.run_id FROM activity a JOIN activity_related r USING(sequence)
         WHERE a.issue_id=? AND a.action='reopen' AND r.issue_id=? AND r.kind='blocker_reopened'",
            [&root, &dependent],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(event, (1, (!admitted).then_some(dependent_run.id)));
}

#[test]
fn reopening_fences_an_unadmitted_dependent_once_through_direct_and_alias_links() {
    reopen_dependent(false);
}

#[test]
fn reopening_retains_an_admitted_dependents_exact_finish_and_stop_hold() {
    reopen_dependent(true);
}

fn evidence_setup(f: &Fixture) -> (Process, String) {
    setup(f)
}

fn publish_proof(url: &str, id: &str) -> Value {
    let receipt = ok(publish(
        url,
        id,
        "proof",
        version(url, id),
        Uuid::new_v4(),
        "verified",
    ));
    json!({"version_id":receipt["version_id"],"submission_version":receipt["issue_version"]})
}
fn accept_proof(url: &str, id: &str, base: i64, proof: &Value) -> Response {
    post(
        &format!("{url}/v1/issues/{id}/workflow/accept"),
        REVIEWER,
        json!({"base_version":base,"submission":proof}),
    )
}
fn publish(
    url: &str,
    issue: &str,
    name: &str,
    base: i64,
    request: Uuid,
    content: &str,
) -> Response {
    let hash = hex::encode(ring::digest::digest(
        &ring::digest::SHA256,
        content.as_bytes(),
    ));
    http()
        .post(format!("{url}/v1/issues/{issue}/artifacts"))
        .bearer_auth(USER)
        .query(&[
            ("name", name.to_owned()),
            ("base_version", base.to_string()),
            ("request_id", request.to_string()),
            ("sha256", hash),
        ])
        .body(content.to_owned())
        .send()
        .unwrap()
}

fn stop_server(mut server: Process) {
    rustix::process::kill_process(
        rustix::process::Pid::from_child(&server.0),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(server.wait_for_exit().success());
}

fn read_submission(url: &str, issue: &str, key: &str, selected: &Value) -> Response {
    get(
        &format!(
            "{url}/v1/issues/{issue}/review-evidence/submissions/{}/{}",
            selected["submission_version"].as_i64().unwrap(),
            selected["version_id"].as_str().unwrap()
        ),
        key,
    )
}

#[test]
fn review_file_evidence_selects_on_upload_reaffirms_on_reentry_and_pins_acceptance() {
    let f = Fixture::new();
    let (server, url) = evidence_setup(&f);
    let id = issue(&url, &["--workflow-revision", "13"]);
    let workflow = format!("{url}/v1/issues/{id}/workflow");
    let evidence = format!("{url}/v1/issues/{id}/review-evidence");
    let pre_request = Uuid::new_v4();
    let pre = ok(publish(&url, &id, "proof", 1, pre_request, "before Review"));
    ok(action(&url, &id, "activate", EXTERNAL, version(&url, &id)));
    let (mut stream, assignment) = assignment(&url);
    let first = Attempt::new(&url, assignment);
    assert_eq!(first.start().status(), 204);
    let entry = ok(first.submit(first.owner, version(&url, &id)))["state_entry_version"]
        .as_i64()
        .unwrap();
    assert_eq!(first.finish()["outcome"], "progress");
    first.stop(first.owner);
    let review_view = ok(get(&workflow, REVIEWER));
    assert_eq!(
        review_view["review_evidence"],
        json!({"name":"proof","kind":"file","selected":null})
    );
    assert_eq!(review_view["available_actions"], json!([]));
    assert_eq!(
        ok(publish(&url, &id, "proof", 1, pre_request, "before Review")),
        pre
    );
    assert_eq!(ok(get(&workflow, REVIEWER)), review_view);
    let base = version(&url, &id);
    assert_eq!(action(&url, &id, "accept", REVIEWER, base).status(), 409);
    assert_eq!(version(&url, &id), base);

    ok(publish(
        &url,
        &id,
        "unrelated",
        base,
        Uuid::new_v4(),
        "other data",
    ));
    assert_eq!(
        ok(get(&workflow, REVIEWER))["review_evidence"]["selected"],
        Value::Null
    );
    let base = version(&url, &id);
    let first_request = Uuid::new_v4();
    let v1 = ok(publish(
        &url,
        &id,
        "proof",
        base,
        first_request,
        "first proof",
    ));
    let observed = ok(get(&workflow, REVIEWER));
    assert_eq!(observed["available_actions"], json!(["accept"]));
    let submitted_1 = observed["review_evidence"]["selected"].clone();
    assert_eq!(
        submitted_1,
        json!({"version_id":v1["version_id"],"submission_version":base+1})
    );
    assert_eq!(observed["version"], base + 1);
    assert!(
        ok(get(&workflow, EXTERNAL))
            .get("review_evidence")
            .is_none()
    );

    let opaque = "<html>second proof</html>\0";
    let v2 = ok(publish(
        &url,
        &id,
        "proof",
        base + 1,
        Uuid::new_v4(),
        opaque,
    ));
    let submitted_2 = json!({"version_id":v2["version_id"],"submission_version":base+2});
    assert_eq!(
        ok(publish(
            &url,
            &id,
            "proof",
            base,
            first_request,
            "first proof"
        )),
        v1
    );
    let other = issue(&url, &["--workflow-revision", "13"]);
    ok(action(
        &url,
        &other,
        "activate",
        EXTERNAL,
        version(&url, &other),
    ));
    let other_run = Attempt::new(&url, frame(&mut stream));
    assert_eq!(other_run.start().status(), 204);
    ok(other_run.submit(other_run.owner, version(&url, &other)));
    other_run.finish();
    other_run.stop(other_run.owner);
    let other_file = ok(publish(
        &url,
        &other,
        "proof",
        version(&url, &other),
        Uuid::new_v4(),
        "different issue",
    ));
    let other_submission = json!({
        "version_id":other_file["version_id"],"submission_version":other_file["issue_version"],
    });

    let before = ok(get(&workflow, REVIEWER));
    let activity = blockers::issue_activity(&url, &id, 0);
    assert_eq!(before["review_evidence"]["selected"], submitted_2);
    let attachment = read_submission(&url, &id, REVIEWER, &submitted_2)
        .error_for_status()
        .unwrap();
    assert_eq!(
        attachment.headers()["content-type"],
        "application/octet-stream"
    );
    assert_eq!(attachment.headers()["content-disposition"], "attachment");
    assert_eq!(attachment.headers()["x-content-type-options"], "nosniff");
    assert_eq!(attachment.headers()["cache-control"], "no-store");
    assert_eq!(attachment.bytes().unwrap().as_ref(), opaque.as_bytes());
    assert_eq!(
        read_submission(&url, &other, REVIEWER, &submitted_2).status(),
        404
    );
    assert_eq!(
        read_submission(&url, &id, REVIEWER, &other_submission).status(),
        404
    );
    assert_eq!(
        read_submission(&url, &id, REVIEWER, &submitted_1).status(),
        404
    );
    let unselected = json!({"version_id":pre["version_id"],"submission_version":base+2});
    assert_eq!(
        read_submission(&url, &id, REVIEWER, &unselected).status(),
        404
    );
    for wrong in [USER, EXTERNAL, RUNNER, &first.key] {
        assert_eq!(
            read_submission(&url, &id, wrong, &submitted_2).status(),
            403
        );
    }
    let generic = format!(
        "{url}/v1/issues/{id}/artifacts/{}",
        v2["version_id"].as_str().unwrap()
    );
    assert_eq!(get(&generic, REVIEWER).status(), 403);
    assert_eq!(ok(get(&workflow, REVIEWER)), before);
    assert_eq!(blockers::issue_activity(&url, &id, 0), activity);
    let accept = |url: &str, key: &str, observed: i64, submission: &Value| {
        post(
            &format!("{url}/v1/issues/{id}/workflow/accept"),
            key,
            json!({"base_version":observed,"submission":submission}),
        )
    };
    assert_eq!(accept(&url, REVIEWER, base + 1, &submitted_1).status(), 409);
    assert_eq!(accept(&url, REVIEWER, base + 2, &submitted_1).status(), 409);
    for other in [USER, EXTERNAL, RUNNER, &first.key] {
        assert_eq!(accept(&url, other, base + 2, &submitted_2).status(), 403);
    }
    assert_eq!(ok(get(&workflow, REVIEWER)), before);
    let accepted_1 = ok(accept(&url, REVIEWER, base + 2, &submitted_2));
    assert_eq!(accepted_1["workflow_state"], "accepted");
    assert_eq!(
        read_submission(&url, &id, REVIEWER, &submitted_2).status(),
        404
    );
    let read_receipt = |url: &str, key: &str, entry: i64| {
        get(
            &format!("{url}/v1/issues/{id}/review-evidence/acceptances/{entry}"),
            key,
        )
    };
    let receipt_1 = ok(read_receipt(&url, USER, entry));
    assert_eq!(receipt_1["submission"], submitted_2);
    assert_eq!(receipt_1["actor"], "external:reviewer");
    assert_eq!(read_receipt(&url, REVIEWER, entry).status(), 403);
    let v3 = ok(publish(
        &url,
        &id,
        "proof",
        version(&url, &id),
        Uuid::new_v4(),
        "third proof",
    ));

    ok(action(&url, &id, "reopen", USER, version(&url, &id)));
    assert_eq!(
        read_submission(&url, &id, REVIEWER, &submitted_2).status(),
        403
    );
    let second = Attempt::new(&url, frame(&mut stream));
    assert_eq!(second.start().status(), 204);
    let next_entry = ok(second.submit(second.owner, version(&url, &id)))["state_entry_version"]
        .as_i64()
        .unwrap();
    assert!(next_entry > entry);
    assert_eq!(second.finish()["outcome"], "progress");
    second.stop(second.owner);
    let base = version(&url, &id);
    assert_eq!(accept(&url, REVIEWER, base, &submitted_2).status(), 409);
    let mut reaffirm = json!({
        "base_version":base, "state_entry_version":next_entry,
        "version_id":v2["version_id"], "request_id":Uuid::new_v4()
    });
    assert_eq!(post(&evidence, REVIEWER, reaffirm.clone()).status(), 403);
    reaffirm["state_entry_version"] = json!(entry);
    assert_eq!(post(&evidence, USER, reaffirm.clone()).status(), 409);
    reaffirm["state_entry_version"] = json!(next_entry);
    let reaffirmed = ok(post(&evidence, USER, reaffirm.clone()));
    assert_eq!(
        reaffirmed,
        json!({"version_id":v2["version_id"], "submission_version":base+1})
    );
    assert_eq!(ok(post(&evidence, USER, reaffirm)), reaffirmed);
    assert_eq!(accept(&url, REVIEWER, base + 1, &submitted_2).status(), 409);
    assert_eq!(
        read_submission(&url, &id, REVIEWER, &submitted_2).status(),
        404
    );
    assert_eq!(
        read_submission(&url, &id, REVIEWER, &reaffirmed)
            .error_for_status()
            .unwrap()
            .bytes()
            .unwrap()
            .as_ref(),
        opaque.as_bytes()
    );
    assert_eq!(version(&url, &id), base + 1);
    ok(accept(&url, REVIEWER, base + 1, &reaffirmed));
    let receipt_2 = ok(read_receipt(&url, USER, next_entry));
    assert_eq!(receipt_2["submission"], reaffirmed);

    let artifacts = format!("{url}/v1/issues/{id}/artifacts");
    assert_eq!(ok(get(&format!("{artifacts}?name=proof"), USER)), v3);
    assert_eq!(
        get(
            &format!("{artifacts}/{}", v2["version_id"].as_str().unwrap()),
            USER
        )
        .error_for_status()
        .unwrap()
        .text()
        .unwrap(),
        opaque
    );
    assert_eq!(ok(read_receipt(&url, USER, entry)), receipt_1);
    drop(stream);
    stop_server(server);

    let db = Connection::open(&f.db).unwrap();
    let counts: (i64, i64, i64, i64) = db
        .query_row(
            "SELECT (SELECT count(*) FROM review_submissions),
         (SELECT count(*) FROM review_acceptances),
         (SELECT count(*) FROM activity WHERE kind='artifact_published'),
         (SELECT count(*) FROM activity WHERE kind='evidence_reaffirmed')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(counts, (4, 2, 6, 1));
    let transitions: i64 = db
        .query_row(
            "SELECT count(*) FROM activity WHERE action='accept' AND issue_id=?",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(transitions, 2);
    drop(db);

    let bundle = f.root.path().join("backup");
    let restored = f.root.path().join("restored");
    for (action, paths) in [
        ("create", vec![&f.db, &bundle]),
        ("verify", vec![&bundle]),
        ("restore", vec![&bundle, &restored]),
    ] {
        let output = command()
            .args(["backup", action])
            .args(paths)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["schema"], 14);
    }
    let restored_fixture = Fixture {
        db: restored.join("shunt.sqlite"),
        ..f
    };
    let (_server, url) =
        restored_fixture.server_with_roles("", "127.0.0.1:0", None, Some(REVIEWER));
    assert_eq!(ok(read_receipt(&url, USER, entry)), receipt_1);
    assert_eq!(ok(read_receipt(&url, USER, next_entry)), receipt_2);
}

#[test]
fn review_file_upload_and_submission_roll_back_together_on_late_failure() {
    let f = Fixture::new();
    let (server, url) = evidence_setup(&f);
    let id = issue(&url, &["--workflow-revision", "13"]);
    ok(action(&url, &id, "activate", EXTERNAL, version(&url, &id)));
    let (stream, assignment) = assignment(&url);
    let run = Attempt::new(&url, assignment);
    assert_eq!(run.start().status(), 204);
    ok(run.submit(run.owner, version(&url, &id)));
    run.finish();
    run.stop(run.owner);
    let base = version(&url, &id);
    drop(stream);
    stop_server(server);

    Connection::open(&f.db).unwrap().execute_batch(
        "CREATE TRIGGER fail_evidence_event BEFORE INSERT ON activity WHEN NEW.kind='artifact_published'
         BEGIN SELECT RAISE(ABORT,'fixture'); END",
    ).unwrap();
    let (server, url) = f.server_with_roles("", "127.0.0.1:0", None, Some(REVIEWER));
    let request = Uuid::new_v4();
    assert_eq!(
        publish(&url, &id, "proof", base, request, "fail before commit").status(),
        500
    );
    assert_eq!(version(&url, &id), base);
    assert_eq!(
        ok(get(&format!("{url}/v1/issues/{id}/workflow"), REVIEWER))["review_evidence"]["selected"],
        Value::Null
    );
    stop_server(server);
    let db = Connection::open(&f.db).unwrap();
    let counts: (i64, i64, i64, i64) = db
        .query_row(
            "SELECT (SELECT count(*) FROM artifact_versions),(SELECT count(*) FROM artifact_blobs),
         (SELECT count(*) FROM review_submissions),
         (SELECT count(*) FROM activity WHERE kind='artifact_published')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(counts, (0, 0, 0, 0));
    db.execute_batch("DROP TRIGGER fail_evidence_event")
        .unwrap();
    drop(db);
    let (_server, url) = f.server_with_roles("", "127.0.0.1:0", None, Some(REVIEWER));
    let success = ok(publish(
        &url,
        &id,
        "proof",
        base,
        request,
        "fail before commit",
    ));
    assert_eq!(
        ok(get(&format!("{url}/v1/issues/{id}/workflow"), REVIEWER))["review_evidence"]["selected"],
        json!({"version_id":success["version_id"],"submission_version":base+1})
    );
}

#[test]
fn folder_requirement_pins_the_manifest_and_scopes_each_member_read() {
    let f = Fixture::new();
    let path = f.root.path().join("folder-review.json");
    fs::write(
        &path,
        DEFINITION.replace("\"kind\":\"file\"", "\"kind\":\"folder\""),
    )
    .unwrap();
    let (_server, url) = f.server_with_roles("", "127.0.0.1:0", Some(&path), Some(REVIEWER));
    let id = issue(&url, &["--workflow-revision", "13"]);
    ok(action(&url, &id, "activate", EXTERNAL, 1));
    let (_stream, assignment) = assignment(&url);
    let run = Attempt::new(&url, assignment);
    assert_eq!(run.start().status(), 204);
    let entry = ok(run.submit(run.owner, version(&url, &id)))["state_entry_version"].clone();
    publish_proof(&url, &id);
    let wf = format!("{url}/v1/issues/{id}/workflow");
    assert_eq!(ok(get(&wf, REVIEWER))["available_actions"], json!([]));
    let digest = hex::encode(ring::digest::digest(&ring::digest::SHA256, b"abc"));
    let manifest = json!([{"path":"index.html","sha256":digest,"bytes":3}]);
    let receipt = ok(http()
        .post(format!("{url}/v1/issues/{id}/folders"))
        .bearer_auth(USER)
        .query(&[
            ("name", "proof".to_owned()),
            ("base_version", version(&url, &id).to_string()),
            ("request_id", Uuid::new_v4().to_string()),
        ])
        .json(&json!({"files":[{"entry":manifest[0],"content_base64":"YWJj"}]}))
        .send()
        .unwrap());
    let proof = ok(get(&wf, REVIEWER))["review_evidence"]["selected"].clone();
    let exact = format!(
        "{url}/v1/issues/{id}/review-evidence/submissions/{}/{}",
        proof["submission_version"],
        receipt["version_id"].as_str().unwrap()
    );
    let response = get(&exact, REVIEWER);
    assert_eq!(response.headers()["content-disposition"], "attachment");
    assert_eq!(response.json::<Value>().unwrap(), manifest);
    let member = format!("{exact}?path=index.html");
    assert_eq!(get(&member, REVIEWER).bytes().unwrap().as_ref(), b"abc");
    assert_eq!(get(&member, EXTERNAL).status(), 403);
    assert_eq!(get(&format!("{exact}?path=absent"), REVIEWER).status(), 404);
    ok(accept_proof(&url, &id, version(&url, &id), &proof));
    assert!(!get(&member, REVIEWER).status().is_success());
    let history = ok(get(
        &format!("{url}/v1/issues/{id}/review-evidence/acceptances/{entry}"),
        USER,
    ));
    assert_eq!(history["kind"], "folder");
    assert_eq!(history["submission"], proof);
    let mut stream = _stream;
    ok(action(&url, &id, "reopen", USER, version(&url, &id)));
    run.finish();
    run.stop(run.owner);
    let second = Attempt::new(&url, frame(&mut stream));
    assert_eq!(second.start().status(), 204);
    let next = ok(second.submit(second.owner, version(&url, &id)));
    assert!(ok(get(&wf, REVIEWER))["review_evidence"]["selected"].is_null());
    let req = json!({"state_entry_version":next["state_entry_version"],"version_id":receipt["version_id"],"base_version":version(&url,&id),"request_id":Uuid::new_v4()});
    let reaffirm = format!("{url}/v1/issues/{id}/review-evidence");
    let selected = ok(post(&reaffirm, USER, req.clone()));
    assert_eq!(ok(post(&reaffirm, USER, req)), selected);
    assert_eq!(get(&member, REVIEWER).status(), 404);
    ok(accept_proof(&url, &id, version(&url, &id), &selected));
}
