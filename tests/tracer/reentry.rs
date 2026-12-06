use super::declarations::{
    agent_history, availability_stream, install_routing_policy, launch_fixture, register,
};
use super::transitions::{Agent, actor_write, inspect, observed, observed_as, post};
use super::usage_export::export;
use super::*;
use reqwest::blocking::Response;

const BUILD: &str = "00000000-0000-0000-0000-000000000064";
const CHECK: &str = "00000000-0000-0000-0000-000000000065";
const DONE: &str = "00000000-0000-0000-0000-000000000066";

const DEFINITION: &str = r#"{
    "id": "00000000-0000-0000-0000-000000000061",
    "name": "Fixture graph",
    "description": null,
    "revision": 13,
    "initial_state_id": "00000000-0000-0000-0000-000000000064",
    "states": [
      {"id":"00000000-0000-0000-0000-000000000064","name":"Build","position":0,"category":"active"},
      {"id":"00000000-0000-0000-0000-000000000065","name":"Check","position":1,"category":"active"},
      {"id":"00000000-0000-0000-0000-000000000066","name":"Done","position":2,"category":"terminal"}
    ],
    "transitions": [
      {"id":"00000000-0000-0000-0000-00000000006e", "action":"submit",
       "source_state_id":"00000000-0000-0000-0000-000000000064", "destination_state_id":"00000000-0000-0000-0000-000000000065",
       "actors":[{"kind":"agent"}], "requirements":[]},
      {"id":"00000000-0000-0000-0000-00000000006f", "action":"send",
       "source_state_id":"00000000-0000-0000-0000-000000000064", "destination_state_id":"00000000-0000-0000-0000-000000000065",
       "actors":[{"kind":"external","name":"tracer"}], "requirements":[]},
      {"id":"00000000-0000-0000-0000-000000000070", "action":"accept",
       "source_state_id":"00000000-0000-0000-0000-000000000065", "destination_state_id":"00000000-0000-0000-0000-000000000066",
       "actors":[{"kind":"external","name":"tracer"}], "requirements":[]},
      {"id":"00000000-0000-0000-0000-000000000071", "action":"rework",
       "source_state_id":"00000000-0000-0000-0000-000000000065", "destination_state_id":"00000000-0000-0000-0000-000000000064",
       "actors":[{"kind":"external","name":"tracer"}], "requirements":[{"kind":"file","name":"proof","content_type_prefix":null}]},
      {"id":"00000000-0000-0000-0000-000000000072", "action":"reopen",
       "source_state_id":"00000000-0000-0000-0000-000000000066", "destination_state_id":"00000000-0000-0000-0000-000000000064",
       "actors":[{"kind":"user"}], "requirements":[{"kind":"file","name":"proof","content_type_prefix":null}]}
    ]
}"#;

fn server(f: &Fixture) -> (Process, String) {
    let definition = f.root.path().join("reentry.json");
    fs::write(&definition, DEFINITION).unwrap();
    let fresh = !f.db.exists();
    let (server, url) = f.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    if fresh {
        allow_fixed_pair(&url, "default", BUILD);
    }
    (server, url)
}

fn create(url: &str, args: &[&str]) -> String {
    cli(
        url,
        &[&["create", "--title", "re-entry fixture"], args].concat(),
    )["issue_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn show(url: &str, id: &str) -> Value {
    cli(url, &["show", id])
}

fn version(url: &str, id: &str) -> i64 {
    show(url, id)["version"].as_i64().unwrap()
}

fn wait_for_build_route(url: &str, issue: &str, transition: &Value) {
    // ROUTES selects an agent for build. The owner view reports route_pending
    // until the decision for the current entry and version has been published.
    wait_until(|| {
        let view = show(url, issue);
        view["workflow_state"] == BUILD
            && view["state_entry_version"] == transition["state_entry_version"]
            && view["version"] == transition["version"]
            && view["claim"].is_null()
            && view["hold_reason"].is_null()
    });
}

const ROUTES: &str = r#"package shunt.routing
    destination := {"kind":"agent"} if { input.state.id != "00000000-0000-0000-0000-000000000065"; input.state.id != "00000000-0000-0000-0000-000000000066" }
    destination := {"kind":"external_actor","actor":"tracer"} if input.state.id == "00000000-0000-0000-0000-000000000065"
    destination := {"kind":"external_actor","actor":"tracer"} if input.state.id == "00000000-0000-0000-0000-000000000066"
"#;
const ACTOR: &str = r#"package shunt.routing
    destination := {"kind":"external_actor","actor":"tracer"}
"#;

fn policy(url: &str, base: i32, source: &str) {
    http()
        .put(format!("{url}/v1/policy"))
        .bearer_auth(USER)
        .json(&json!({"base_revision":base,"source":source}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
}

fn issue_action(url: &str, issue: &str, action: &str, body: Value) -> Response {
    issue_action_as(url, issue, action, EXTERNAL, body)
}

fn issue_action_as(url: &str, issue: &str, action: &str, key: &str, body: Value) -> Response {
    if action == "reopen" {
        assert!(
            inspect(url, issue)["route_decision"].is_null(),
            "terminal issue entered the ready route"
        );
        let current = show(url, issue);
        return terminal_write(url, issue, action, USER, &current, body);
    }
    actor_write(url, issue, action, key, &observed_as(url, issue, key), body)
}

fn terminal_write(
    url: &str,
    issue: &str,
    action: &str,
    key: &str,
    view: &Value,
    mut body: Value,
) -> Response {
    body["workflow_revision"] = view["workflow_revision"].clone();
    quarantine::post(
        &format!("{url}/v1/issues/{issue}/workflow/{action}"),
        key,
        body,
    )
}

fn take(url: &str, issue: &str, action: &str, base: i64, proof: &str) -> Value {
    let response = issue_action(
        url,
        issue,
        action,
        json!({"base_version":base,"evidence_versions":[proof]}),
    );
    let status = response.status();
    let body = response.text().unwrap();
    assert!(
        status.is_success(),
        "guarded {action}: HTTP {status}: {body}"
    );
    serde_json::from_str(&body).unwrap()
}

fn register_next(url: &str, stream: &mut impl BufRead) -> Agent {
    let available = frame(stream);
    let registration = register(url, Uuid::new_v4(), &available)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    Agent::registered(&registration)
}

fn claim(url: &str, agent: &Agent, issue: &str) -> String {
    let queue: Vec<Value> = agent
        .queue(url, &agent.key)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let candidate = queue.iter().find(|c| c["issue"] == issue).unwrap();
    agent.claim(url, candidate)
}

fn finish(url: &str, agent: &Agent) -> Value {
    agent.finish(
        url,
        &json!({"process":{"status":"exited","code":0,"checkouts":[]}}),
    )
}

fn cancel(url: &str, agent: &Agent) {
    post(
        &format!("{url}/v1/agents/{}/cancel", agent.id),
        USER,
        Value::Null,
    )
    .error_for_status()
    .unwrap();
}

fn publish(url: &str, issue: &str) -> String {
    let sha = hex::encode(ring::digest::digest(&ring::digest::SHA256, b"evidence"));
    let response: Value = http()
        .post(format!("{url}/v1/issues/{issue}/artifacts"))
        .bearer_auth(USER)
        .query(&[
            ("name", "proof".to_owned()),
            ("base_version", version(url, issue).to_string()),
            ("request_id", Uuid::new_v4().to_string()),
            ("sha256", sha),
        ])
        .body("evidence")
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    response["version_id"].as_str().unwrap().to_owned()
}

fn shutdown(mut process: Process) {
    rustix::process::kill_process(
        rustix::process::Pid::from_child(&process.0),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(process.wait_for_exit().success());
}

#[test]
fn old_cancel_replay_does_not_change_a_new_entry_or_claim() {
    let f = Fixture::new();
    let (process, url) = server(&f);
    install_routing_policy(&url, ROUTES);
    select_fixture_workflow(&url, "default", "00000000-0000-0000-0000-000000000061");
    let issue = create(&url, &[]);
    let (stream, registered) = launch_fixture(&url);
    let old = Agent::registered(&registered);
    assert_eq!(old.start(&url).status(), 204);
    let old_claim = claim(&url, &old, &issue);
    let old_entry = show(&url, &issue)["state_entry_version"].clone();
    cancel(&url, &old);
    let canceled = agent_history(&url, &old.id);
    assert_eq!(canceled["claims"][0]["outcome"], "revoked");
    assert_eq!(canceled["recovery"], "cancelled");
    assert_eq!(canceled["stop_pending"], true);
    assert_eq!(show(&url, &issue)["strikes"], 0);
    assert_eq!(
        old.action(&url, &old_claim, "submit", version(&url, &issue), 13)
            .status(),
        403
    );
    old.stop(&url, old.execution);
    let old_history = agent_history(&url, &old.id);
    let old_usage = export(&url, "0", "9999999999", None)["items"][0].clone();
    assert_eq!(old_usage["run_id"], old.id);
    assert!(old_usage["usage"].is_null());
    drop(stream);
    shutdown(process);

    let (process, url) = server(&f);
    assert_eq!(agent_history(&url, &old.id), old_history);
    policy(&url, 2, ACTOR);
    issue_action(
        &url,
        &issue,
        "send",
        json!({"base_version":version(&url,&issue)}),
    )
    .error_for_status()
    .unwrap();
    let proof = publish(&url, &issue);
    observed(&url, &issue);
    let queue_url = format!("{url}/v1/activity?snapshot=true&state={CHECK}");
    let in_check = frame(&mut activity::stream(&queue_url));
    assert_eq!(in_check["issues"][0]["issue_id"], issue);
    let work = take(&url, &issue, "rework", version(&url, &issue), &proof);
    assert_ne!(work["state_entry_version"], old_entry);
    policy(&url, 3, ROUTES);
    let (stream, registered) = launch_fixture(&url);
    let next = Agent::registered(&registered);
    assert_ne!(next.id, old.id);
    assert_eq!(next.start(&url).status(), 204);
    let fresh = claim(&url, &next, &issue);
    assert_ne!(fresh, old_claim);
    let before = show(&url, &issue);
    let history = agent_history(&url, &next.id);
    assert_eq!(before["claim"]["id"], fresh);
    assert_eq!(
        history["claims"][0]["state_entry"],
        work["state_entry_version"]
    );
    cancel(&url, &old);
    assert_eq!(show(&url, &issue), before);
    assert_eq!(agent_history(&url, &next.id), history);
    assert_eq!(agent_history(&url, &old.id), old_history);
    assert_eq!(
        export(&url, "0", "9999999999", None)["items"],
        json!([old_usage])
    );
    let cursor = in_check["high_water"].as_i64().unwrap();
    let mut replay = activity::stream(&format!("{queue_url}&after={cursor}"));
    let snapshot = frame(&mut replay);
    assert_eq!(snapshot["issues"], json!([]));
    let exited = frame(&mut replay);
    assert_eq!(exited["type"], "replay");
    assert_eq!(exited["event"]["issue_id"], issue);
    assert_eq!(exited["event"]["membership"], "exited");
    assert_eq!(frame(&mut replay)["through"], snapshot["high_water"]);
    drop(replay);
    drop(stream);
    shutdown(process);
    let db = Connection::open(&f.db).unwrap();
    let anchor: (i64,i64) = db.query_row(
        "SELECT a.timestamp,a.sequence FROM activity a JOIN runs r ON r.settlement_sequence=a.sequence
         WHERE r.id=? AND a.run_id=r.id AND a.kind='agent_cancelled' AND a.actor='user'",
        [&old.id], |row| Ok((row.get(0)?,row.get(1)?))).unwrap();
    assert_eq!(old_usage["settled_at"], anchor.0);
    assert_eq!(old_history["settlement_sequence"], anchor.1);
}

#[test]
fn rework_uses_a_fresh_entry_but_retains_exact_stop_and_evidence() {
    let mut f = Fixture::new();
    let definition = f.root.path().join("gated-submit.json");
    let mut spec: Value = serde_json::from_str(DEFINITION).unwrap();
    spec["transitions"][0]["requirements"] = json!([{"kind":"file","name":"proof"}]);
    spec["states"][1]["name"] = json!("Review");
    spec["states"][2]["name"] = json!("Merged");
    spec["transitions"][2]["action"] = json!("merge");
    spec["transitions"][2]["requirements"] = json!([{"kind":"file","name":"proof"}]);
    fs::write(&definition, spec.to_string()).unwrap();
    let (process, url) = f.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    allow_fixed_pair(&url, "default", BUILD);
    install_routing_policy(&url, ROUTES);
    select_fixture_workflow(&url, "default", "00000000-0000-0000-0000-000000000061");
    let issue = create(&url, &[]);
    let superseded = publish(&url, &issue);
    let (stream, assignment) = launch_fixture(&url);
    let run = Agent::registered(&assignment);
    assert_eq!(run.start(&url).status(), 204);
    // Owner activity may interleave after admission and before the claim opens.
    let interleaved = cli(
        &url,
        &[
            "comment",
            &issue,
            "--base-version",
            &version(&url, &issue).to_string(),
            "--body",
            "owner note before claim",
        ],
    );
    let queue: Vec<Value> = run
        .queue(&url, &run.key)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let candidate = queue.iter().find(|row| row["issue"] == issue).unwrap();
    let original_request = Uuid::new_v4();
    for (field, value) in [("entry", json!(1)), ("decision", json!(Uuid::new_v4()))] {
        let mut obsolete = candidate.clone();
        obsolete[field] = value;
        let rejected = post(
            &format!("{url}/v1/agents/{}/claims", run.id),
            &run.key,
            json!({"execution_id":run.execution,"request":original_request,"candidate":obsolete}),
        );
        assert_eq!(rejected.status(), 422);
    }
    let pickup = |url: &str, agent: &Agent, request| {
        post(
            &format!("{url}/v1/agents/{}/claims", agent.id),
            &agent.key,
            json!({"execution_id":agent.execution,"request":request,"candidate":candidate}),
        )
    };
    let old_claim: String = pickup(&url, &run, original_request)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let edit = |definition: &mut Value, description: &str| {
        definition["description"] = json!(description);
        let graph: Value = http()
            .put(format!(
                "{url}/v1/workflows/{}",
                definition["id"].as_str().unwrap()
            ))
            .bearer_auth(USER)
            .json(definition)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        *definition = graph;
        definition["revision"].as_u64().unwrap() as u32
    };
    let publication_revision = edit(&mut spec, "edited while the original claim is live");
    assert!(publication_revision > 13);
    let proof_file = f.root.path().join("agent-proof");
    fs::write(&proof_file, b"claim-owned evidence").unwrap();
    let upload_base = version(&url, &issue).to_string();
    let upload_request = Uuid::new_v4().to_string();
    let upload = |url: &str| {
        command()
            .env("SHUNT_API_KEY", &run.key)
            .env("SHUNT_AGENT_RUN", &run.id)
            .env("SHUNT_AGENT_EXECUTION", run.execution.to_string())
            .env("SHUNT_SERVER", url)
            .args(["artifact", "attach", &issue, "proof", "--file"])
            .arg(&proof_file)
            .args([
                "--base-version",
                &upload_base,
                "--request-id",
                &upload_request,
            ])
            .output()
            .unwrap()
    };
    let output = upload(&url);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let publication: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(publication["issue_version"], version(&url, &issue));
    assert_eq!(upload(&url).stdout, output.stdout);
    let old_proof = publication["version_id"].as_str().unwrap();
    let projected = super::blockers::issue_activity(&url, &issue, 0)
        .into_iter()
        .find(|event| {
            event["kind"] == "artifact_published"
                && event["issue_version"] == publication["issue_version"]
        })
        .unwrap();
    assert_eq!(projected["actor"], "run");
    assert!(projected["run_id"].is_null());
    assert!(projected["claim_id"].is_null());

    // Replay the publication alone, before the live claim submits to Check.
    let sequence = projected["sequence"].as_i64().unwrap();
    let mut queue = activity::stream(&format!(
        "{url}/v1/activity?after={}&history_through={sequence}",
        sequence - 1
    ));
    let opened = frame(&mut queue);
    assert_eq!(opened["type"], "opened");
    assert!(opened["high_water"].as_i64().unwrap() >= sequence);
    assert_eq!(
        frame(&mut queue),
        json!({"type":"checkpoint","phase":"replay","through":sequence})
    );
    drop(queue);
    let current_revision = edit(&mut spec, "edited after the file publication");
    assert!(current_revision > publication_revision);
    let submit_body = json!({"execution_id":run.execution,"action":"submit",
        "body":{"base_version":version(&url,&issue),"workflow_revision":current_revision,"evidence_versions":[old_proof]}});
    let submit = |body: Value| {
        post(
            &format!("{url}/v1/agents/{}/claims/{old_claim}/action", run.id),
            &run.key,
            body,
        )
    };
    let mut stale_submit = submit_body.clone();
    stale_submit["body"]["evidence_versions"] = json!([superseded]);
    let before = show(&url, &issue);
    assert_eq!(submit(stale_submit).status(), 409);
    assert_eq!(show(&url, &issue), before);
    let receipt: Value = submit(submit_body.clone())
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let after_submit = show(&url, &issue);
    assert_eq!(
        after_submit["transition_evidence"]["artifacts"][0]["version_id"],
        old_proof
    );
    let denied = upload(&url);
    assert!(!denied.status.success() && denied.stdout.is_empty());
    assert_eq!(show(&url, &issue), after_submit);
    let check = version(&url, &issue);
    observed(&url, &issue);
    let before = show(&url, &issue);
    let stale = issue_action(
        &url,
        &issue,
        "rework",
        json!({"base_version":check,"evidence_versions":[old_proof]}),
    );
    assert_eq!(stale.status(), 409);
    assert_eq!(show(&url, &issue), before);
    let replacement = publish(&url, &issue);
    assert_eq!(
        submit(submit_body)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        receipt
    );
    let base = version(&url, &issue);
    for request in [
        json!({"base_version":base}),
        json!({"base_version":check,"evidence_versions":[old_proof]}),
        json!({"base_version":base,"evidence_versions":[old_proof]}),
    ] {
        assert_eq!(issue_action(&url, &issue, "rework", request).status(), 409);
    }
    let queue_url = format!("{url}/v1/activity?state={CHECK}");
    observed(&url, &issue);
    let mut queue = activity::stream(&format!("{queue_url}&snapshot=true"));
    let snapshot = frame(&mut queue);
    assert_eq!(snapshot["issues"][0]["issue_id"], issue);
    assert_eq!(snapshot["issues"][0]["state_entry_version"], check);
    assert_eq!(snapshot["issues"][0]["version"], base);
    let work = take(&url, &issue, "rework", base, &replacement);
    assert_eq!(work["workflow_state"], BUILD);
    let entry = work["state_entry_version"].as_i64().unwrap();
    assert_eq!(entry, base + 1);
    assert!(work["version"].as_i64().unwrap() > candidate["version"].as_i64().unwrap());
    assert_eq!(
        pickup(&url, &run, original_request)
            .error_for_status()
            .unwrap()
            .json::<String>()
            .unwrap(),
        old_claim
    );
    let exit = frame(&mut queue);
    assert_eq!(exit["event"]["issue_id"], issue);
    assert_eq!(exit["event"]["membership"], "exited");
    assert!(exit["event"].get("workflow_state").is_none());
    drop(queue);
    let current = show(&url, &issue);
    assert_eq!(
        current["transition_evidence"]["artifacts"][0]["version_id"],
        replacement
    );
    assert_eq!(current["transition_evidence"]["from_entry_version"], check);
    assert_eq!(
        run.action(
            &url,
            &old_claim,
            "submit",
            version(&url, &issue),
            current_revision
        )
        .status(),
        409
    );
    assert_eq!(
        http()
            .get(run.path(&url, "launch"))
            .query(&[("execution_id", run.execution)])
            .bearer_auth(&run.key)
            .send()
            .unwrap()
            .status(),
        200
    );
    let receipt = finish(&url, &run);
    assert_eq!(receipt["outcome"], "progress");
    assert_eq!(finish(&url, &run), receipt);
    run.stop(&url, Uuid::new_v4());
    assert_eq!(agent_history(&url, &run.id)["stop_pending"], true);
    drop(stream);
    shutdown(process);

    let bundle = f.root.path().join("bundle");
    let restored = f.root.path().join("restored");
    for (op, args) in [
        ("create", vec![&f.db, &bundle]),
        ("verify", vec![&bundle]),
        ("restore", vec![&bundle, &restored]),
    ] {
        let output = command().args(["backup", op]).args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let image = bundle.join("shunt.sqlite");
    let db = Connection::open(&image).unwrap();
    let ordered: bool = db
        .query_row(
            "SELECT start.sequence < ?3 AND ?3 < claim.sequence
             FROM activity start JOIN activity claim ON claim.run_id=start.run_id
             WHERE start.kind='agent_started' AND start.run_id=?1
               AND claim.kind='issue_claimed' AND claim.claim_id=?2",
            rusqlite::params![run.id, old_claim, interleaved["sequence"].as_i64().unwrap()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(ordered);
    let (actor, published_run, published_claim, published_entry, recorded_revision, bytes): (
        String,
        String,
        String,
        i64,
        u32,
        Vec<u8>,
    ) = db
        .query_row(
            "SELECT a.actor,a.run_id,a.claim_id,v.state_entry_version,a.definition_revision,b.content
             FROM artifact_versions v JOIN activity a ON a.sequence=v.publication_sequence
             JOIN artifact_blobs b USING(sha256) WHERE v.id=?",
            [old_proof],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        (
            actor.as_str(),
            published_run.as_str(),
            published_claim.as_str(),
            published_entry
        ),
        (run.id.as_str(), run.id.as_str(), old_claim.as_str(), 1)
    );
    assert_eq!(recorded_revision, publication_revision);
    assert_eq!(bytes, b"claim-owned evidence");
    drop(db);
    let pristine = fs::read(&image).unwrap();
    let manifest = bundle.join("manifest.json");
    let mut meta: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    let refused = f.root.path().join("refused-restore");
    for (case, invalid_revision) in [
        ("superseded definition", Some(13)),
        ("future definition", Some(current_revision)),
        ("inactive archived state", None),
        ("publication after claim", None),
    ] {
        fs::write(&image, &pristine).unwrap();
        let mut db = Connection::open(&image).unwrap();
        let tx = db.transaction().unwrap();
        if let Some(revision) = invalid_revision {
            assert_eq!(
                tx.execute(
                    "UPDATE activity SET definition_revision=?1
                 WHERE sequence=(SELECT publication_sequence FROM artifact_versions WHERE id=?2)",
                    rusqlite::params![revision, old_proof],
                )
                .unwrap(),
                1
            );
        } else if case == "inactive archived state" {
            assert_eq!(
                tx.execute(
                    "UPDATE workflow_states SET kind='backlog' WHERE revision=?1 AND id=?2",
                    rusqlite::params![publication_revision, BUILD],
                )
                .unwrap(),
                1
            );
        } else {
            // Keep the artifact and its visit intact, but displace its publication past claim close.
            tx.pragma_update(None, "defer_foreign_keys", true).unwrap();
            let late: i64 = tx
                .query_row("SELECT max(sequence)+1 FROM activity", [], |row| row.get(0))
                .unwrap();
            assert_eq!(
                tx.execute(
                    "UPDATE activity SET sequence=?1
                 WHERE sequence=(SELECT publication_sequence FROM artifact_versions WHERE id=?2)",
                    rusqlite::params![late, old_proof],
                )
                .unwrap(),
                1
            );
            assert_eq!(
                tx.execute(
                    "UPDATE artifact_versions SET publication_sequence=?1 WHERE id=?2",
                    rusqlite::params![late, old_proof],
                )
                .unwrap(),
                1
            );
        }
        tx.commit().unwrap();
        drop(db);
        let bytes = fs::read(&image).unwrap();
        meta["bytes"] = json!(bytes.len());
        meta["sha256"] = json!(hex::encode(ring::digest::digest(
            &ring::digest::SHA256,
            &bytes
        )));
        fs::write(&manifest, serde_json::to_vec(&meta).unwrap()).unwrap();
        for (op, args) in [
            ("verify", vec![&bundle]),
            ("restore", vec![&bundle, &refused]),
        ] {
            let result = command().args(["backup", op]).args(args).output().unwrap();
            assert!(!result.status.success(), "{op}: {case}");
            let stderr = String::from_utf8_lossy(&result.stderr);
            let expected = if case == "inactive archived state" {
                "state ID must retain its historical category"
            } else {
                "inconsistent file publication activity"
            };
            assert!(stderr.contains(expected), "{op}: {case}: {stderr}");
        }
        assert!(!refused.exists());
    }
    f.db = restored.join("shunt.sqlite");
    let (_server, url) = f.server("");
    let downloaded = http()
        .get(format!("{url}/v1/issues/{issue}/artifacts/{old_proof}"))
        .bearer_auth(USER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .unwrap();
    assert_eq!(downloaded.as_ref(), b"claim-owned evidence");
    let denied = upload(&url);
    assert!(!denied.status.success() && denied.stdout.is_empty());
    let mut stream = availability_stream(&url, WAIT);
    assert_eq!(finish(&url, &run), receipt);
    assert_eq!(
        show(&url, &issue)["transition_evidence"]["artifacts"][0]["version_id"],
        replacement
    );
    run.stop(&url, run.execution);
    assert_eq!(agent_history(&url, &run.id)["claims"][0]["id"], old_claim);
    assert_eq!(agent_history(&url, &run.id)["stop_pending"], false);
    let hold = command()
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", &url)
        .args(["restore", "status"])
        .output()
        .unwrap();
    let status: Value = serde_json::from_slice(&hold.stdout).unwrap();
    let hold_id = status["restore_id"].as_str().unwrap();
    let release = command()
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", &url)
        .args(["restore", "activate", hold_id, "--original-fenced"])
        .output()
        .unwrap();
    assert!(
        release.status.success(),
        "{}",
        String::from_utf8_lossy(&release.stderr)
    );
    let (_, restored_key) =
        super::integration_key::register(&url, &f.root.path().join("restored-rework-key"));
    super::integration_key::grant_projects(&url, &["default"]);
    wait_for_build_route(&url, &issue, &work);
    let next = register_next(&url, &mut stream);
    assert_ne!(next.id, run.id);
    assert_eq!(next.start(&url).status(), 204);
    assert_eq!(pickup(&url, &next, Uuid::new_v4()).status(), 409);
    assert!(
        agent_history(&url, &next.id)["claims"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let new_claim = claim(&url, &next, &issue);
    assert_ne!(new_claim, old_claim);
    assert_eq!(
        agent_history(&url, &next.id)["claims"][0]["state_entry"],
        entry
    );
    let queue_url = format!("{url}/v1/activity?state={CHECK}");
    let mut queue = activity::stream_as(&format!("{queue_url}&snapshot=true"), &restored_key);
    assert_eq!(frame(&mut queue)["issues"], json!([]));
    let submit_next = |base_version, proof: &str| {
        post(
            &format!("{url}/v1/agents/{}/claims/{new_claim}/action", next.id),
            &next.key,
            json!({"execution_id":next.execution,"action":"submit",
                "body":{"base_version":base_version,"workflow_revision":current_revision,"evidence_versions":[proof]}}),
        )
    };
    let before = show(&url, &issue);
    assert_eq!(
        submit_next(version(&url, &issue), &replacement).status(),
        409
    );
    assert_eq!(show(&url, &issue), before);
    let fresh = publish(&url, &issue);
    let submitted: Value = submit_next(version(&url, &issue), &fresh)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let new_entry = submitted["version"].as_i64().unwrap();
    assert!(new_entry > entry);
    let event = loop {
        let frame = frame(&mut queue);
        if frame["type"] != "checkpoint" {
            break frame;
        }
    };
    assert_eq!(event["event"]["issue_id"], issue);
    assert_eq!(event["event"]["membership"], "entered");
    assert_eq!(event["event"]["issue_version"], new_entry);
    drop(queue);
    let mut snapshot = activity::stream_as(&format!("{queue_url}&snapshot=true"), &restored_key);
    assert_eq!(
        frame(&mut snapshot)["issues"][0]["state_entry_version"],
        new_entry
    );
    assert_eq!(
        issue_action_as(
            &url,
            &issue,
            "rework",
            &restored_key,
            json!({"base_version":version(&url,&issue)})
        )
        .status(),
        409
    );
    let pin = show(&url, &issue)["transition_evidence"].clone();
    assert_eq!(pin["artifacts"][0]["version_id"], fresh);

    // This configured action records a workflow transition.
    let merge = |view: &Value, proof: &str| {
        actor_write(
            &url,
            &issue,
            "merge",
            &restored_key,
            view,
            json!({"base_version":view["version"],"evidence_versions":[proof]}),
        )
    };
    let review = observed_as(&url, &issue, &restored_key);
    assert_eq!(review["version"], new_entry);
    let refused = merge(&review, &fresh);
    assert_eq!(refused.status(), 409);
    let refused: Value = refused.json().unwrap();
    let gates = refused["artifact_gates"].as_array().unwrap();
    assert_eq!(gates.len(), 1);
    assert_eq!(gates[0]["requirement"]["name"], "proof");
    assert_eq!(gates[0]["status"], "stale");
    assert_eq!(refused["artifact_gates"], review["artifact_gates"]["merge"]);
    let unchanged = show(&url, &issue);
    assert_eq!(unchanged["workflow_state"], CHECK);
    assert_eq!(unchanged["version"], new_entry);
    assert_eq!(unchanged["transition_evidence"], pin);

    let proof = publish(&url, &issue);
    assert_ne!(proof, fresh);
    let review = observed_as(&url, &issue, &restored_key);
    assert_eq!(review["version"], new_entry + 1);
    merge(&review, &proof).error_for_status().unwrap();
    let merged = show(&url, &issue);
    assert_eq!(merged["workflow_state"], DONE);
    assert_eq!(merged["version"], new_entry + 2);
    assert_eq!(merged["transition_evidence"]["actor"], "external:tracer");
    assert_eq!(
        merged["transition_evidence"]["from_entry_version"],
        new_entry
    );
    assert_eq!(
        merged["transition_evidence"]["artifacts"][0]["version_id"],
        proof
    );
    for version in [fresh, proof] {
        let download = http()
            .get(format!("{url}/v1/issues/{issue}/artifacts/{version}"))
            .bearer_auth(USER)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
        assert_eq!(download.bytes().unwrap().as_ref(), b"evidence");
    }
}

#[test]
fn reopen_reblocks_direct_and_alias_dependents_and_fences_only_unadmitted_work() {
    for admitted in [false, true] {
        let f = Fixture::new();
        let (mut process, mut url) = server(&f);
        install_routing_policy(&url, ROUTES);
        select_fixture_workflow(&url, "default", "00000000-0000-0000-0000-000000000061");
        let issue = create(&url, &[]);
        select_fixture_workflow(&url, "default", "66978f1f-b3c7-4f83-8af8-a5a69c2b8b0d");
        let alias = create(&url, &["--duplicate-of", &issue]);
        let dependent = create(&url, &["--blocked-by", &issue, "--blocked-by", &alias]);
        let unrelated = create(&url, &["--duplicate-of", &alias]);
        let proof = publish(&url, &issue);
        let (stream, first) = launch_fixture(&url);
        let root = Agent::registered(&first);
        assert_eq!(root.start(&url).status(), 204);
        let root_claim = claim(&url, &root, &issue);
        root.action(&url, &root_claim, "submit", version(&url, &issue), 13)
            .error_for_status()
            .unwrap();
        issue_action(
            &url,
            &issue,
            "accept",
            json!({"base_version":version(&url,&issue)}),
        )
        .error_for_status()
        .unwrap();
        let original_receipt = finish(&url, &root);
        root.stop(&url, root.execution);
        drop(stream);
        let mut stream = availability_stream(&url, WAIT);
        let attempt = register_next(&url, &mut stream);
        assert_ne!(attempt.id, root.id);
        let live_claim = if admitted {
            assert_eq!(attempt.start(&url).status(), 204);
            Some(claim(&url, &attempt, &dependent))
        } else {
            None
        };
        let prior = show(&url, &dependent);
        let replacement = publish(&url, &issue);
        assert_ne!(replacement, proof);
        let base = version(&url, &issue);
        let unrelated_version = version(&url, &unrelated);
        if !admitted {
            // Abort the final dependent row after the edge, evidence and fence were staged.
            drop(stream);
            shutdown(process);
            let db = Connection::open(&f.db).unwrap();
            db.execute_batch("CREATE TRIGGER fail_reblock BEFORE INSERT ON activity_related WHEN NEW.kind='blocker_reopened' BEGIN SELECT RAISE(ABORT,'fixture'); END").unwrap();
            drop(db);
            (process, url) = f.server("");
            let before = show(&url, &issue);
            let replay = availability_stream(&url, WAIT);
            assert_eq!(agent_history(&url, &attempt.id)["claims"], json!([]));
            let rejected = issue_action(
                &url,
                &issue,
                "reopen",
                json!({"base_version":base,"evidence_versions":[replacement]}),
            );
            let status = rejected.status();
            assert_eq!(
                status,
                500,
                "Reopen must reach the injected graph rollback: {}",
                rejected.text().unwrap()
            );
            assert_eq!(show(&url, &issue), before);
            assert_eq!(show(&url, &dependent), prior);
            drop(replay);
            shutdown(process);
            let db = Connection::open(&f.db).unwrap();
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM activity WHERE action='reopen'",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
                0
            );
            db.execute_batch("DROP TRIGGER fail_reblock").unwrap();
            drop(db);
            (process, url) = f.server("");
            let replay = availability_stream(&url, WAIT);
            assert_eq!(agent_history(&url, &attempt.id)["claims"], json!([]));
            stream = replay;
        }

        let terminal = show(&url, &issue);
        assert_eq!(terminal["workflow_state"], DONE);
        let terminal_entry = terminal["state_entry_version"].as_i64().unwrap();
        assert_eq!(terminal["version"], base);
        let mut queue = activity::stream(&format!("{url}/v1/activity?state={CHECK}&snapshot=true"));
        assert_eq!(frame(&mut queue)["issues"], json!([]));
        let mut dependent_activity = activity::stream(&format!(
            "{url}/v1/issues/{dependent}/activity?snapshot=true"
        ));
        assert_eq!(
            frame(&mut dependent_activity)["issue"]["version"],
            prior["version"]
        );
        let reopen = take(&url, &issue, "reopen", base, &replacement);
        assert_eq!(reopen["workflow_state"], BUILD);
        assert!(reopen["state_entry_version"].as_i64().unwrap() > terminal_entry);
        let pin = show(&url, &issue)["transition_evidence"].clone();
        assert_eq!(pin["artifacts"][0]["version_id"], replacement);
        assert_eq!(pin["from_entry_version"], terminal_entry);
        assert_eq!(pin["actor"], "user");
        let event = frame(&mut dependent_activity);
        assert_eq!(event["event"]["issue_id"], dependent);
        assert_eq!(event["event"]["kind"], "blocker_reopened");
        assert_eq!(event["event"]["actor"], "user");
        assert_eq!(
            event["event"]["issue_version"],
            prior["version"].as_i64().unwrap() + 1
        );
        loop {
            let packet = frame(&mut dependent_activity);
            if packet["type"] == "checkpoint" {
                assert!(
                    packet["through"].as_i64().unwrap()
                        >= event["event"]["sequence"].as_i64().unwrap()
                );
                break;
            }
            assert_ne!(packet["event"]["kind"], "blocker_reopened", "{packet}");
        }
        drop(dependent_activity);
        // Terminal and work are outside the landed actor queue.
        let reopen_sequence = event["event"]["sequence"].as_i64().unwrap();
        loop {
            let packet = frame(&mut queue);
            if packet["type"] == "checkpoint" {
                if packet["through"].as_i64().unwrap() >= reopen_sequence {
                    break;
                }
            } else {
                assert_ne!(packet["event"]["issue_id"], issue, "{packet}");
                assert_ne!(packet["event"]["issue_id"], dependent, "{packet}");
            }
        }
        assert_eq!(finish(&url, &root), original_receipt);
        let current = show(&url, &dependent);
        assert_eq!(
            current["version"].as_i64().unwrap(),
            prior["version"].as_i64().unwrap() + 1
        );
        assert_eq!(
            current["status"],
            if admitted { "claimed" } else { "blocked" }
        );
        for blocker in current["blockers"].as_array().unwrap() {
            assert_eq!(blocker["canonical_issue_id"], issue);
            assert_eq!(blocker["complete"], false);
        }
        assert_eq!(version(&url, &unrelated), unrelated_version);
        if admitted {
            let usage = export(&url, "0", "9223372036854775807", None);
            assert_eq!(usage["items"].as_array().unwrap().len(), 1);
            assert_eq!(usage["items"][0]["run_id"], root.id);
            let receipt = finish(&url, &attempt);
            assert_eq!(receipt["outcome"], "stalled");
            assert_eq!(finish(&url, &attempt), receipt);
            assert_eq!(show(&url, &dependent)["status"], "blocked");
            attempt.stop(&url, Uuid::new_v4());
            assert_eq!(agent_history(&url, &root.id)["claims"][0]["id"], root_claim);
            assert_eq!(agent_history(&url, &attempt.id)["stop_pending"], true);
            attempt.stop(&url, attempt.execution);
        } else {
            wait_for_build_route(&url, &issue, &reopen);
            assert_eq!(attempt.start(&url).status(), 503);
            assert_eq!(attempt.queue(&url, &attempt.key).status(), 403);
            assert_eq!(agent_history(&url, &attempt.id)["claims"], json!([]));
            cancel(&url, &attempt);
        }
        let usage = export(&url, "0", "9223372036854775807", None);
        let rows = usage["items"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(usage["next_cursor"].is_null());
        let dependent_usage = rows.iter().find(|row| row["run_id"] == attempt.id).unwrap();
        assert_eq!(dependent_usage["usage_scope"], "agent_run");
        assert!(dependent_usage["usage"].is_null());
        if admitted {
            assert_eq!(dependent_usage["outcome"], "stalled");
            assert!(dependent_usage["recovery"].is_null());
        } else {
            assert!(dependent_usage["outcome"].is_null());
            assert_eq!(dependent_usage["recovery"], "cancelled");
        }
        if let Some(id) = live_claim {
            assert_eq!(agent_history(&url, &attempt.id)["claims"][0]["id"], id);
        }
        // Any buffered frame can describe the dependent before it was reblocked.
        drop(stream);
        wait_for_build_route(&url, &issue, &reopen);
        let mut stream = availability_stream(&url, WAIT);
        let next = register_next(&url, &mut stream);
        assert_ne!(next.id, root.id);
        assert_eq!(next.start(&url).status(), 204);
        let fresh = claim(&url, &next, &issue);
        let submitted: Value = next
            .action(&url, &fresh, "submit", version(&url, &issue), 13)
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        let entered = loop {
            let frame = frame(&mut queue);
            if frame["type"] != "checkpoint" {
                break frame;
            }
        };
        assert_eq!(entered["event"]["issue_id"], issue);
        assert_eq!(entered["event"]["membership"], "entered");
        assert_eq!(entered["event"]["issue_version"], submitted["version"]);
        drop(queue);
        drop(stream);
        shutdown(process);
        let db = Connection::open(&f.db).unwrap();
        let event:(i64,Option<String>)=db.query_row(
            "SELECT count(*), r.run_id FROM activity a JOIN activity_related r USING(sequence)
             WHERE a.issue_id=? AND a.action='reopen' AND r.issue_id=? AND r.kind='blocker_reopened'",
            [&issue,&dependent],|row|Ok((row.get(0)?,row.get(1)?)),
        ).unwrap();
        assert_eq!(event, (1, None));
    }
}

#[test]
fn terminal_reopen_requires_current_owner_observation_evidence_and_active_store() {
    let mut fixture = Fixture::new();
    let definition = fixture.root.path().join("terminal-evidence.json");
    let mut spec: Value = serde_json::from_str(DEFINITION).unwrap();
    // Retain an ordinary external evidence edge alongside the terminal owner edge.
    spec["transitions"][1]["requirements"] = json!([{"kind":"file","name":"proof"}]);
    fs::write(&definition, spec.to_string()).unwrap();
    let (server, url) = fixture.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    install_routing_policy(&url, ACTOR);
    select_fixture_workflow(&url, "default", "00000000-0000-0000-0000-000000000061");
    let issue = create(&url, &[]);
    let proof = publish(&url, &issue);
    let owner_action = |url: &str, action: &str, view: &Value, body: Value| {
        terminal_write(url, &issue, action, USER, view, body)
    };
    let working = show(&url, &issue);
    assert_eq!(
        owner_action(
            &url,
            "send",
            &working,
            json!({"base_version":working["version"]}),
        )
        .status(),
        409
    );
    issue_action(
        &url,
        &issue,
        "send",
        json!({"base_version":working["version"],"evidence_versions":[proof]}),
    )
    .error_for_status()
    .unwrap();
    issue_action(
        &url,
        &issue,
        "accept",
        json!({"base_version":version(&url, &issue)}),
    )
    .error_for_status()
    .unwrap();

    let old_proof = proof;
    let proof = publish(&url, &issue);
    let terminal = show(&url, &issue);
    let body = json!({"base_version":terminal["version"],"evidence_versions":[proof]});
    assert!(inspect(&url, &issue)["route_decision"].is_null());
    for key in [EXTERNAL, RUNNER] {
        assert_eq!(
            terminal_write(&url, &issue, "reopen", key, &terminal, body.clone()).status(),
            403
        );
    }
    let endpoint = format!("{url}/v1/integration/issues/{issue}/transition/reopen");
    assert_eq!(
        post(&endpoint, EXTERNAL, json!({
            "base_version":terminal["version"],"workflow_revision":terminal["workflow_revision"],
            "evidence_versions":[proof]
        })).status(),
        409
    );
    assert_eq!(
        owner_action(&url, "unconfigured", &terminal, body.clone()).status(),
        409
    );
    let mut stale = terminal.clone();
    stale["workflow_revision"] = json!(terminal["workflow_revision"].as_i64().unwrap() - 1);
    assert_eq!(
        owner_action(&url, "reopen", &stale, body.clone()).status(),
        409
    );
    for invalid in [
        json!({"base_version":terminal["version"].as_i64().unwrap()-1,"evidence_versions":[proof]}),
        json!({"base_version":terminal["version"],"evidence_versions":[old_proof]}),
        json!({"base_version":terminal["version"]}),
        json!({"base_version":terminal["version"],"evidence_versions":[Uuid::new_v4()]}),
    ] {
        assert_eq!(
            owner_action(&url, "reopen", &terminal, invalid).status(),
            409
        );
    }
    assert_eq!(show(&url, &issue), terminal);

    fixture.db = super::restore::restore_copy(&fixture, server).join("shunt.sqlite");
    let (server, url) = fixture.server("");
    let held: Value = http()
        .get(format!("{url}/v1/restore"))
        .bearer_auth(USER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let denied = owner_action(&url, "reopen", &terminal, body.clone());
    assert_eq!(denied.status(), 409);
    assert_eq!(denied.text().unwrap(), "dispatch held after restore");
    let unchanged = show(&url, &issue);
    assert_eq!(
        unchanged["state_entry_version"],
        terminal["state_entry_version"]
    );
    assert_eq!(unchanged["version"], terminal["version"]);
    post(
        &format!("{url}/v1/restore"),
        USER,
        json!({"restore_id":held["restore_id"],"original_fenced":true}),
    )
    .error_for_status()
    .unwrap();
    let reopened: Value = owner_action(&url, "reopen", &terminal, body.clone())
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(reopened["workflow_state"], BUILD);
    assert_eq!(owner_action(&url, "reopen", &terminal, body).status(), 409);
    let before_backup = show(&url, &issue);
    let evidence = &before_backup["transition_evidence"];
    assert_eq!(evidence["actor"], "user");
    assert_eq!(evidence["artifacts"][0]["version_id"], proof);
    assert_eq!(
        evidence["from_entry_version"],
        terminal["state_entry_version"]
    );
    assert_eq!(evidence["workflow_revision"], terminal["workflow_revision"]);
    assert_eq!(evidence["issue_version"], reopened["version"]);
    shutdown(server);

    let bundle = fixture.root.path().join("after-reopen");
    let restored = fixture.root.path().join("restored-after-reopen");
    for (op, args) in [
        ("create", vec![&fixture.db, &bundle]),
        ("verify", vec![&bundle]),
        ("restore", vec![&bundle, &restored]),
    ] {
        let output = command().args(["backup", op]).args(args).output().unwrap();
        assert!(
            output.status.success(),
            "backup {op}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Alter only the author of the earlier nonterminal evidence edge in an
    // offline copy. A successful create would publish an invalid bundle.
    let forged = fixture.root.path().join("forged-author.sqlite");
    fs::copy(&fixture.db, &forged).unwrap();
    let db = Connection::open(&forged).unwrap();
    assert_eq!(
        db.execute(
            "UPDATE activity SET actor='user' WHERE issue_id=? AND kind='issue_transitioned'
         AND action='send' AND actor='external:tracer' AND run_id IS NULL",
            [&issue],
        )
        .unwrap(),
        1
    );
    drop(db);
    let rejected = fixture.root.path().join("rejected-author");
    let output = command()
        .args(["backup", "create"])
        .args([&forged, &rejected])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("inconsistent configured action evidence")
    );
    assert!(!rejected.exists());

    fixture.db = restored.join("shunt.sqlite");
    let (_server, url) = fixture.server("");
    let restored_issue = show(&url, &issue);
    for field in [
        "workflow_state",
        "state_entry_version",
        "version",
        "transition_evidence",
    ] {
        assert_eq!(restored_issue[field], before_backup[field], "{field}");
    }
    let download = fixture.root.path().join("restored-proof");
    assert!(
        command()
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", &url)
            .args([
                "artifact",
                "get",
                &issue,
                "proof",
                "--version",
                "1",
                "--out"
            ])
            .arg(&download)
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(fs::read(download).unwrap(), b"evidence");
}

#[test]
fn owner_direct_move_revokes_one_claim_and_preserves_audited_entries() {
    use super::blockers::issue_activity;
    use shunt::workflow::WorkflowStateId;

    let mut f = Fixture::new();
    let (process, url) = server(&f);
    install_routing_policy(&url, ROUTES);
    select_fixture_workflow(&url, "default", "00000000-0000-0000-0000-000000000061");
    let issue = create(&url, &[]);
    let sibling = create(&url, &[]);
    for id in [&issue, &sibling] {
        wait_until(|| show(&url, id)["hold_reason"].is_null());
    }
    let (stream, registered) = launch_fixture(&url);
    let agent = Agent::registered(&registered);
    assert_eq!(agent.start(&url).status(), 204);
    let old_claim = claim(&url, &agent, &issue);
    let sibling_claim = claim(&url, &agent, &sibling);
    let sibling_before = show(&url, &sibling);

    let request = |url: &str, id: &str, key: &str, state: &str, base: i64| {
        post(
            &format!("{url}/v1/issues/{id}/move"),
            key,
            json!({"state":state,"base_version":base}),
        )
        .status()
    };
    let child: Value = post(
        &super::quarantine::proposal_path(&url, &agent.id),
        &agent.key,
        json!({"execution_id":agent.execution,"request_id":Uuid::new_v4(),"title":"quarantined"}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    let child = child["issue_id"].as_str().unwrap();
    assert_eq!(request(&url, child, USER, CHECK, 1), 409);
    assert_eq!(show(&url, child)["status"], "quarantined");
    let before = show(&url, &issue);
    let base = before["version"].as_i64().unwrap();
    let history_before = issue_activity(&url, &issue, 0);

    for key in [EXTERNAL, RUNNER, &agent.key] {
        assert_eq!(request(&url, &issue, key, CHECK, base), 403);
    }
    for state in [BUILD, DONE, WorkflowStateId::IMPLEMENT.as_str()] {
        assert_eq!(request(&url, &issue, USER, state, base), 409);
    }
    assert_eq!(request(&url, &issue, USER, CHECK, base + 1), 409);
    assert_eq!(show(&url, &issue), before);
    assert_eq!(issue_activity(&url, &issue, 0), history_before);

    let mut source = activity::stream(&format!(
        "{url}/v1/issues/{issue}/activity?state={BUILD}&snapshot=true"
    ));
    assert_eq!(frame(&mut source)["issue"]["version"], base);
    let queue_url = format!("{url}/v1/activity?state={CHECK}&snapshot=true");
    let mut queue = activity::stream(&queue_url);
    assert_eq!(frame(&mut queue)["issues"], json!([]));

    let output = command()
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", &url)
        .args(["issue", "move", &before["number"].to_string()])
        .args(["--state", CHECK, "--base-version", &base.to_string()])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(request(&url, &issue, USER, CHECK, base), 409);
    let moved = frame(&mut source);
    let moved = &moved["event"];
    assert_eq!(moved["kind"], "issue_directly_moved");
    assert_eq!(moved["membership"], "exited");
    assert_eq!(moved["from_state"], BUILD);
    assert_eq!(moved["workflow_state"], CHECK);
    assert_eq!(moved["workflow_revision"], 13);
    assert_eq!(moved["actor"], "user");
    assert!(moved["run_id"].is_null());
    drop(source);

    let entered = loop {
        let next = frame(&mut queue);
        if next["event"]["issue_id"] == issue && next["event"]["membership"] == "entered" {
            break next;
        }
        assert_ne!(next["type"], "eof");
    };
    assert_eq!(entered["event"]["kind"], "route_entered");
    let observed = observed(&url, &issue);
    assert_eq!(observed["version"], base + 1);
    assert_eq!(observed["state_entry_version"], base + 1);
    assert_eq!(show(&url, &issue)["strikes"], before["strikes"]);
    assert!(show(&url, &issue)["transition_evidence"].is_null());
    assert_eq!(
        agent
            .action(&url, &old_claim, "submit", base + 1, 13)
            .status(),
        409
    );
    assert_eq!(show(&url, &sibling), sibling_before);
    let history = agent_history(&url, &agent.id);
    assert_eq!(history["stop_pending"], true);
    let claims = history["claims"].as_array().unwrap();
    assert!(
        claims
            .iter()
            .any(|row| row["id"] == old_claim && row["outcome"] == "revoked")
    );
    assert!(
        claims
            .iter()
            .any(|row| row["id"] == sibling_claim && row["outcome"].is_null())
    );
    let revoked = issue_activity(&url, &issue, 0)
        .into_iter()
        .find(|row| row["kind"] == "claim_revoked")
        .unwrap();
    assert_eq!(revoked["actor"], "user");
    assert_eq!(revoked["claim_id"], old_claim);
    assert_eq!(revoked["issue_version"], moved["issue_version"]);

    assert_eq!(
        issue_action(&url, &issue, "rework", json!({"base_version":base+1})).status(),
        409
    );
    assert_eq!(request(&url, &issue, USER, BUILD, base + 1), 204);
    let mut exit = frame(&mut queue);
    while exit["type"] == "checkpoint" {
        exit = frame(&mut queue);
    }
    assert_eq!(exit["event"]["issue_id"], issue);
    assert_eq!(exit["event"]["membership"], "exited");
    drop(queue);
    wait_until(|| show(&url, &issue)["hold_reason"].is_null());
    let new_claim = claim(&url, &agent, &issue);
    assert_ne!(new_claim, old_claim);
    assert_eq!(show(&url, &issue)["state_entry_version"], base + 2);

    let mut definition: Value = serde_json::from_str(DEFINITION).unwrap();
    definition["states"][1]["name"] = json!("Review");
    definition["transitions"][0]["requirements"] = json!([{"kind":"file","name":"proof"}]);
    let workflow = definition["id"].as_str().unwrap();
    let updated: Value = http()
        .put(format!("{url}/v1/workflows/{workflow}"))
        .bearer_auth(USER)
        .json(&definition)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let new_revision = updated["revision"].as_u64().unwrap() as u32;
    assert_ne!(new_revision, 13);
    let after_edit = show(&url, &issue);
    assert_eq!(after_edit["version"], base + 2);
    assert_eq!(show(&url, &issue), after_edit);

    let proof = publish(&url, &issue);
    let submitted: Value = post(
        &format!("{url}/v1/agents/{}/claims/{new_claim}/action", agent.id),
        &agent.key,
        json!({"execution_id":agent.execution,"action":"submit","body":{
            "base_version":version(&url,&issue),"workflow_revision":new_revision,
            "evidence_versions":[proof]
        }}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    let review_version = submitted["version"].as_i64().unwrap();
    let review = show(&url, &issue);
    assert_eq!(review["workflow_state"], CHECK);
    let pin = &review["transition_evidence"];
    assert_eq!(pin["artifacts"][0]["version_id"], proof);
    assert_eq!(request(&url, &issue, USER, BUILD, review_version), 204);
    let moved_version = review_version + 1;
    let moved = show(&url, &issue);
    assert_eq!(moved["workflow_state"], BUILD);
    assert_eq!(moved["version"], moved_version);
    assert_eq!(&moved["transition_evidence"], pin);
    let download = http()
        .get(format!("{url}/v1/issues/{issue}/artifacts/{proof}"))
        .bearer_auth(USER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(download.bytes().unwrap().as_ref(), b"evidence");

    drop(stream);
    f.db = super::restore::restore_copy(&f, process).join("shunt.sqlite");
    let (server, restored) = f.server("");
    let restored_view = show(&restored, &issue);
    assert_eq!(&restored_view["transition_evidence"], pin);
    assert_eq!(request(&restored, &issue, USER, CHECK, moved_version), 409);
    assert_eq!(show(&restored, &issue), restored_view);
    assert_eq!(agent_history(&restored, &agent.id)["stop_pending"], true);
    super::restore::stop_server(server);
    let db = Connection::open(&f.db).unwrap();
    let mut history = db
        .prepare(
            "SELECT from_state,workflow_state FROM activity
        WHERE issue_id=?1 AND kind='issue_directly_moved' ORDER BY sequence",
        )
        .unwrap();
    let moves = history
        .query_map([&issue], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(moves.len(), 3);
    assert_eq!(moves[0].0, BUILD);
    assert_eq!(moves[1], (CHECK.into(), BUILD.into()));
    assert_eq!(moves[2], (CHECK.into(), BUILD.into()));
}

#[test]
fn scoped_external_move_preserves_source_claim_and_authorization_through_restore() {
    let mut f = Fixture::new();
    let (process, url) = server(&f);
    install_routing_policy(&url, ROUTES);
    select_fixture_workflow(&url, "default", "00000000-0000-0000-0000-000000000061");
    let issue = create(&url, &[]);
    for (action, expected_version) in [("park", "1"), ("resume", "2")] {
        let output = command()
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", &url)
            .args([
                "issue",
                action,
                "default/1",
                "--base-version",
                expected_version,
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    let (stream, registered) = launch_fixture(&url);
    let agent = Agent::registered(&registered);
    assert_eq!(agent.start(&url).status(), 204);
    let old_claim = claim(&url, &agent, &issue);
    let before = show(&url, &issue);
    let base = before["version"].as_i64().unwrap();
    let target = Uuid::new_v4();
    let state = Uuid::new_v4();
    let terminal = Uuid::new_v4();
    let graph = post(
        &format!("{url}/v1/workflows"),
        USER,
        json!({
            "id": target, "name": "Handoff workflow", "initial_state_id": state,
            "states":[
                {"id":state,"name":"Ready","category":"active","position":0},
                {"id":terminal,"name":"Done","category":"terminal","position":1}
            ], "transitions":[]
        }),
    )
    .error_for_status()
    .unwrap()
    .json::<Value>()
    .unwrap();
    let mut update = graph.clone();
    update["description"] = json!("The move uses this current head.");
    let latest: Value = http()
        .put(format!("{url}/v1/workflows/{target}"))
        .bearer_auth(USER)
        .json(&update)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_ne!(latest["revision"], graph["revision"]);

    post(
        &format!("{url}/v1/projects"),
        USER,
        json!({"id":"other","name":"Other","workflow_id":target,"workflow_revision":latest["revision"]}),
    ).error_for_status().unwrap();
    let grant_path = format!("{url}/v1/integrations/tracer/grant");
    let get_grant = || {
        http()
            .get(&grant_path)
            .bearer_auth(USER)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap()
    };
    let set_grant = |enable| {
        http()
            .put(&grant_path)
            .bearer_auth(USER)
            .json(&json!({
                "expected": get_grant()["version"],
                "grant": {"scope":"selected","project_ids":["default"],"capabilities":if enable { vec!["direct-move"] } else { Vec::new() }},
            }))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap()
    };
    let request = |origin: &str, project: &str, key: &str, body: Value| {
        post(
            &format!("{origin}/v1/projects/{project}/issues/{issue}/move"),
            key,
            body,
        )
    };
    let payload = json!({"state":state,"workflow_id":target,"base_version":base});
    assert_eq!(
        request(&url, "default", EXTERNAL, payload.clone()).status(),
        403
    );
    let grant = set_grant(true);
    assert_eq!(grant["capabilities"], json!(["direct-move"]));
    assert_eq!(
        request(&url, "other", EXTERNAL, payload.clone()).status(),
        403
    );
    assert_eq!(
        request(&url, "default", &agent.key, payload.clone()).status(),
        403
    );
    let mut stale = payload.clone();
    stale["base_version"] = json!(base - 1);
    let rejected = request(&url, "default", EXTERNAL, stale);
    assert_eq!(rejected.status(), 409);
    assert_eq!(rejected.text().unwrap(), shunt::protocol::STALE_ISSUE_MOVE);
    let mut prohibited = payload.clone();
    prohibited["state"] = json!(terminal);
    assert_eq!(request(&url, "default", EXTERNAL, prohibited).status(), 409);
    let mut override_revision = payload.clone();
    override_revision["workflow_revision"] = graph["revision"].clone();
    assert!(
        request(&url, "default", EXTERNAL, override_revision)
            .status()
            .is_client_error()
    );
    assert_eq!(
        post(&format!("{url}/v1/issues/{issue}/move"), EXTERNAL, payload).status(),
        403
    );
    let unmoved = show(&url, &issue);
    assert_eq!(unmoved["version"], base);
    assert_eq!(unmoved["claim"]["id"], old_claim);

    let move_cli = |version: i64| {
        command()
            .env("SHUNT_API_KEY", EXTERNAL)
            .env("SHUNT_SERVER", &url)
            .args([
                "issue",
                "move",
                "default/1",
                "--state",
                &state.to_string(),
                "--workflow-id",
                &target.to_string(),
                "--base-version",
                &version.to_string(),
            ])
            .output()
            .unwrap()
    };
    let stale = move_cli(base - 1);
    assert!(!stale.status.success(), "{stale:?}");
    let stderr = String::from_utf8(stale.stderr).unwrap();
    assert!(
        stderr.contains(shunt::protocol::STALE_ISSUE_MOVE),
        "{stderr}"
    );
    let out = move_cli(base);
    assert!(out.status.success(), "{out:?}");
    assert!(out.stdout.is_empty());
    let moved = show(&url, &issue);
    assert_eq!(moved["workflow_state"], state.to_string());
    assert_eq!(moved["workflow_revision"], latest["revision"]);
    assert_eq!(moved["version"], base + 1);
    assert_eq!(moved["strikes"], before["strikes"]);
    assert!(moved["claim"].is_null());
    assert!(
        agent_history(&url, &agent.id)["claims"]
            .as_array()
            .unwrap()
            .iter()
            .any(|claim| claim["id"] == old_claim && claim["outcome"] == "revoked")
    );
    assert!(
        agent
            .action(&url, &old_claim, "submit", base + 1, 13)
            .status()
            .is_client_error()
    );
    policy(&url, 2, ACTOR);
    wait_until(|| !observed_as(&url, &issue, EXTERNAL)["route_decision"].is_null());
    let back = json!({
        "state": BUILD, "workflow_id": "00000000-0000-0000-0000-000000000061", "base_version":base+1
    });
    assert_eq!(
        request(&url, "default", EXTERNAL, back.clone()).status(),
        204
    );
    assert_eq!(show(&url, &issue)["workflow_state"], BUILD);
    assert_eq!(request(&url, "default", EXTERNAL, back).status(), 409);
    let key_path = format!("{url}/v1/integrations/tracer/key");
    let observed: Value = http()
        .get(&key_path)
        .bearer_auth(USER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let rotated: Value = http()
        .put(&key_path)
        .bearer_auth(USER)
        .json(&json!({
            "operation":"rotate", "expected": observed["version"],
        }))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let replacement = rotated["bearer"].as_str().unwrap();
    let forward_again = json!({"state":state,"workflow_id":target,"base_version":base+2});
    assert_eq!(
        request(&url, "default", EXTERNAL, forward_again.clone()).status(),
        403
    );
    assert_eq!(get_grant()["version"], grant["version"]);
    let removed = set_grant(false);
    assert_ne!(removed["version"], grant["version"]);
    assert_eq!(
        request(&url, "default", replacement, forward_again.clone()).status(),
        403
    );

    assert_eq!(request(&url, "default", USER, forward_again).status(), 204);
    drop(stream);
    f.db = super::restore::restore_copy(&f, process).join("shunt.sqlite");
    let (server, restored) = f.server("");
    let after_restore = show(&restored, &issue);
    assert_eq!(after_restore["workflow_state"], state.to_string());
    assert_eq!(after_restore["workflow_revision"], latest["revision"]);
    assert!(
        agent_history(&restored, &agent.id)["stop_pending"]
            .as_bool()
            .unwrap()
    );
    super::restore::stop_server(server);
    let db = Connection::open(&f.db).unwrap();
    let record: (String, u32, u32, String, String, String) = db
        .query_row(
            "SELECT a.actor,m.source_revision,a.workflow_revision,m.revoked_claim,m.external_grant,m.external_credential
         FROM direct_move_audit m JOIN activity a USING(sequence) WHERE m.issue_id=? AND m.revoked_claim IS NOT NULL",
            [&issue],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .unwrap();
    let exit_revision: u32 = db
        .query_row(
            "SELECT definition_revision FROM activity
         WHERE issue_id=? AND kind='route_exited' AND workflow_state=?",
            [&issue, &state.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(exit_revision, latest["revision"].as_u64().unwrap() as u32);
    assert_eq!(
        record,
        (
            "external:tracer".into(),
            13,
            latest["revision"].as_u64().unwrap() as u32,
            old_claim,
            super::integration_grant::grant_audit_id(&grant).into(),
            observed["credential_id"].as_str().unwrap().into()
        )
    );
}

#[test]
fn owner_reaffirms_only_current_file_evidence_in_the_selected_project() {
    let mut fixture = Fixture::new();
    let (server, url) = fixture.server("");
    let local = super::blockers::new_issue(&url, "same-number default issue");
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
    quarantine::post(
        &format!("{url}/v1/projects"),
        USER,
        json!({"id":"ops","name":name,"workflow_id":configured["default_workflow_id"],
               "workflow_revision":shunt::workflow::WORKFLOW_REVISION}),
    )
    .error_for_status()
    .unwrap();
    let sibling = issue_cli(&url, Some("ops"), &["create", "--title", "selected issue"]);
    let sibling = sibling["issue_id"].as_str().unwrap();
    let reference = "ops/1";
    assert_eq!(show(&url, reference)["issue_id"], sibling);
    assert_eq!(show(&url, "default/1")["issue_id"], local);
    let artifact = |url: &str, project: &str, args: &[&str]| {
        let output = command()
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", url)
            .env("SHUNT_PROJECT", project)
            .arg("artifact")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        if output.stdout.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice::<Value>(&output.stdout).unwrap()
        }
    };
    let source = fixture.root.path().join("proof.bin");
    let path = source.to_str().unwrap();
    let upload = |issue, base| {
        artifact(
            &url,
            "default",
            &[
                "attach",
                issue,
                "proof",
                "--file",
                path,
                "--base-version",
                base,
            ],
        )
    };
    fs::write(&source, b"retired").unwrap();
    let retired = upload(reference, "1");
    fs::write(&source, b"\0\xffcurrent").unwrap();
    let current = upload(reference, "2");
    let local_proof = upload("default/1", "1");
    let version = |value: &Value| value["version_id"].as_str().unwrap().to_owned();
    let current_id = version(&current);
    let request_id = Uuid::new_v4();
    let request = json!({"name":"proof","source_version":current_id,"base_version":3,"request_id":request_id});
    let scoped = |origin: &str, project, issue| {
        format!("{origin}/v1/projects/{project}/issues/{issue}/artifacts/reaffirm")
    };
    let path = scoped(&url, "ops", sibling);
    let before = show(&url, reference);
    let local_before = show(&url, "default/1");
    for wrong in [
        scoped(&url, "default", sibling),
        scoped(&url, "ops", &local),
    ] {
        assert_eq!(
            quarantine::post(&wrong, USER, request.clone()).status(),
            404
        );
    }
    for key in [EXTERNAL, RUNNER] {
        assert_eq!(quarantine::post(&path, key, request.clone()).status(), 403);
    }
    for (id, base) in [
        (version(&retired), 3),
        (version(&local_proof), 3),
        (current_id.clone(), 2),
    ] {
        let invalid = json!({"name":"proof","source_version":id,"base_version":base,"request_id":Uuid::new_v4()});
        assert_eq!(quarantine::post(&path, USER, invalid).status(), 409);
    }
    assert_eq!(show(&url, reference), before);
    assert_eq!(show(&url, "default/1"), local_before);

    let request_text = request_id.to_string();
    let mut args = [
        "reaffirm",
        reference,
        "proof",
        &current_id,
        "--base-version",
        "3",
        "--request-id",
        &request_text,
    ];
    let receipt = artifact(&url, "default", &args);
    assert_ne!(receipt["version_id"], current_id);
    assert_eq!(receipt["version"], 3);
    assert_eq!(receipt["issue_version"], 4);
    args[1] = "1";
    assert_eq!(artifact(&url, "ops", &args), receipt);
    assert_eq!(
        quarantine::post(&path, USER, request.clone())
            .json::<Value>()
            .unwrap(),
        receipt
    );
    let unscoped_number = format!("{url}/v1/issues/1/artifacts/reaffirm");
    assert_eq!(
        quarantine::post(&unscoped_number, USER, request.clone()).status(),
        400
    );
    let after = show(&url, reference);
    assert_eq!(after["state_entry_version"], before["state_entry_version"]);
    assert_eq!(after["workflow_state"], before["workflow_state"]);
    let download = fixture.root.path().join("reaffirmed.bin");
    artifact(
        &url,
        "ops",
        &[
            "get",
            "1",
            "proof",
            "--version",
            &receipt["version"].to_string(),
            "--out",
            download.to_str().unwrap(),
        ],
    );
    assert_eq!(fs::read(download).unwrap(), b"\0\xffcurrent");

    for (action, body) in [
        ("pickup", json!({"base_revision":1,"paused":true})),
        ("archive", json!({"base_revision":1,"archived":true})),
    ] {
        http()
            .put(format!("{url}/v1/projects/ops/{action}"))
            .bearer_auth(USER)
            .json(&body)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
    }
    let fresh = json!({"name":"proof","source_version":receipt["version_id"],
                       "base_version":4,"request_id":Uuid::new_v4()});
    assert_eq!(quarantine::post(&path, USER, fresh).status(), 409);
    let restored = super::restore::restore_copy(&fixture, server);
    fixture.db = restored.join("shunt.sqlite");
    let (_server, url) = fixture.server("");
    assert_eq!(artifact(&url, "ops", &args), receipt);
    assert_eq!(
        quarantine::post(&scoped(&url, "default", sibling), USER, request).status(),
        404
    );
}

#[test]
fn owner_reaffirms_qualified_folder_evidence_without_reuploading() {
    let mut fixture = Fixture::new();
    let definition = fixture.root.path().join("qualified-folder.json");
    let mut graph: Value = serde_json::from_str(DEFINITION).unwrap();
    graph["transitions"][3]["requirements"] = json!([{"kind":"folder","name":"results"}]);
    fs::write(&definition, graph.to_string()).unwrap();
    let (server, url) = fixture.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    const NAME: &str = "Ops / Night";
    const REF: &str = "ops/1";
    quarantine::post(
        &format!("{url}/v1/projects"),
        USER,
        json!({"id":"ops","name":NAME,"workflow_id":graph["id"],"workflow_revision":graph["revision"]}),
    )
    .error_for_status()
    .unwrap();
    let created = issue_cli(
        &url,
        Some("ops"),
        &["create", "--title", "sibling evidence"],
    );
    let id = created["issue_id"].as_str().unwrap();
    let local = default_issue_cli(&url, &["create", "--title", "default evidence"]);
    let local = local["issue_id"].as_str().unwrap();
    let run = |url: &str, project: &str, args: &[&str]| {
        let output = command()
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", url)
            .env("SHUNT_PROJECT", project)
            .arg("artifact")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        if output.stdout.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice::<Value>(&output.stdout).unwrap()
        }
    };
    let source = fixture.root.path().join("folder");
    fs::create_dir_all(source.join("out")).unwrap();
    for (path, bytes) in [
        ("out/report", b"same bytes\0\xff".as_slice()),
        ("empty", b""),
    ] {
        fs::write(source.join(path), bytes).unwrap();
    }
    let upload = run(
        &url,
        "default",
        &[
            "attach",
            REF,
            "results",
            "--folder",
            source.to_str().unwrap(),
            "--base-version",
            "1",
        ],
    );
    let first = upload["version_id"].as_str().unwrap();
    assert_eq!(upload["issue_version"], 2);
    let info = run(&url, "ops", &["current", "1", "results"]);
    assert_eq!(info["version_id"], upload["version_id"]);
    assert_eq!(info["version"], 1);
    let inspect = ["show", "1", "results", "--json"];
    let before_manifest = run(&url, "ops", &inspect)["current"]["manifest"].clone();

    let folder = |origin: &str, project, issue: &str| {
        format!("{origin}/v1/projects/{project}/issues/{issue}/folders")
    };
    let legacy_folder = format!("{url}/v1/issues/{id}/folders");
    for wrong in [
        folder(&url, "default", id),
        folder(&url, "ops", local),
        legacy_folder,
    ] {
        for suffix in [
            format!("/{first}"),
            format!("/{first}/member?path=out/report"),
        ] {
            assert_eq!(
                http()
                    .get(format!("{wrong}{suffix}"))
                    .bearer_auth(USER)
                    .send()
                    .unwrap()
                    .status(),
                404
            );
        }
    }
    let scoped_folder = folder(&url, "ops", id);
    let fresh_upload_id = Uuid::new_v4();
    let upload_to = |path: &str, key, base_version: &Value| {
        let bytes = b"unused upload";
        http().post(path)
            .bearer_auth(key)
            .query(&json!({"name":"results","base_version":base_version,"request_id":fresh_upload_id}))
            .json(&json!({"files":[{"entry":{"path":"x","bytes":bytes.len(),
                "sha256":hex::encode(ring::digest::digest(&ring::digest::SHA256,bytes))},
                "content_base64":base64::Engine::encode(&base64::engine::general_purpose::STANDARD,bytes)}]}))
            .send().unwrap().status()
    };
    assert_eq!(
        upload_to(&folder(&url, "default", id), USER, &json!(2)),
        404
    );
    for key in [EXTERNAL, RUNNER] {
        for suffix in [
            "?name=results".into(),
            format!("/{first}"),
            format!("/{first}/member?path=out/report"),
        ] {
            assert_eq!(
                http()
                    .get(format!("{scoped_folder}{suffix}"))
                    .bearer_auth(key)
                    .send()
                    .unwrap()
                    .status(),
                403
            );
        }
        assert_eq!(upload_to(&scoped_folder, key, &json!(2)), 403);
    }

    let start = show(&url, REF);
    quarantine::post(
        &format!("{url}/v1/projects/ops/issues/{id}/move"),
        USER,
        json!({"state":CHECK,"base_version":2}),
    )
    .error_for_status()
    .unwrap();
    let grant_url = format!("{url}/v1/integrations/tracer/grant");
    let grant: Value = http()
        .get(&grant_url)
        .bearer_auth(USER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    http().put(&grant_url).bearer_auth(USER)
        .json(&json!({"expected":grant["version"],"grant":{"scope":"selected","project_ids":["ops"]}}))
        .send().unwrap().error_for_status().unwrap();
    install_routing_policy(&url, ACTOR);
    let observed = show(&url, REF);
    assert_eq!(observed["workflow_state"], CHECK);
    assert_ne!(
        observed["state_entry_version"],
        start["state_entry_version"]
    );
    let transition = |base: &Value, pin: &str| {
        quarantine::post(
            &format!("{url}/v1/integration/projects/ops/issues/{id}/transition/rework"),
            EXTERNAL,
            json!({"base_version":base["version"],"workflow_revision":base["workflow_revision"],
              "evidence_versions":[pin]}),
        )
    };
    wait_until(|| {
        let response = transition(&observed, first);
        if response.status() == 403 {
            return false; // The actor's current route has not been published yet.
        }
        assert_eq!(response.status(), 409);
        response.json::<Value>().is_ok_and(|value| {
            value["artifact_gates"]
                .as_array()
                .is_some_and(|gates| gates.iter().any(|gate| gate["status"] == "stale"))
        })
    });

    let path = |origin: &str, project| {
        format!("{origin}/v1/projects/{project}/issues/{id}/artifacts/reaffirm")
    };
    let request_id = Uuid::new_v4().to_string();
    let base = observed["version"].to_string();
    let request = json!({"name":"results","source_version":first,"base_version":observed["version"],"request_id":request_id});
    for key in [RUNNER, EXTERNAL] {
        assert_eq!(
            quarantine::post(&path(&url, "ops"), key, request.clone()).status(),
            403
        );
    }
    assert_eq!(
        quarantine::post(&path(&url, "default"), USER, request.clone()).status(),
        404
    );
    let mut stale = request.clone();
    stale["base_version"] = json!(2);
    assert_eq!(
        quarantine::post(&path(&url, "ops"), USER, stale).status(),
        409
    );
    fs::remove_dir_all(&source).unwrap();
    let reaffirm = [
        "reaffirm",
        REF,
        "results",
        first,
        "--base-version",
        &base,
        "--request-id",
        &request_id,
    ];
    let receipt = run(&url, "default", &reaffirm);
    let confirmed = show(&url, REF);
    let second = receipt["version_id"].as_str().unwrap();
    assert_eq!(receipt["version"], 2);
    assert_ne!(second, first);
    assert_eq!(confirmed["version"], receipt["issue_version"]);
    assert_eq!(
        confirmed["state_entry_version"],
        observed["state_entry_version"]
    );
    let info = run(&url, "ops", &["current", "1", "results"]);
    assert_eq!(info["version_id"], receipt["version_id"]);
    assert_eq!(info["version"], 2);
    assert_eq!(
        run(&url, "ops", &inspect)["current"]["manifest"],
        before_manifest
    );
    assert_eq!(
        quarantine::post(&path(&url, "default"), USER, request.clone()).status(),
        404
    );

    let destination = fixture.root.path().join("download");
    run(
        &url,
        "ops",
        &[
            "get",
            "1",
            "results",
            "--version",
            "2",
            "--out",
            destination.to_str().unwrap(),
        ],
    );
    assert_eq!(
        fs::read(destination.join("out/report")).unwrap(),
        b"same bytes\0\xff"
    );
    assert!(fs::read(destination.join("empty")).unwrap().is_empty());
    let mut result = None;
    wait_until(|| {
        let response = transition(&confirmed, second);
        if response.status().is_success() {
            result = Some(response.json::<Value>().unwrap());
            true
        } else {
            assert!(matches!(response.status().as_u16(), 403 | 409));
            false
        }
    });
    assert_eq!(result.unwrap()["workflow_state"], BUILD);

    for (action, body) in [
        ("pickup", json!({"base_revision":1,"paused":true})),
        ("archive", json!({"base_revision":1,"archived":true})),
    ] {
        http()
            .put(format!("{url}/v1/projects/ops/{action}"))
            .bearer_auth(USER)
            .json(&body)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
    }
    let fresh = json!({"name":"results","source_version":second,"base_version":show(&url, REF)["version"],"request_id":Uuid::new_v4()});
    assert_eq!(
        quarantine::post(&path(&url, "ops"), USER, fresh.clone()).status(),
        409
    );
    assert_eq!(upload_to(&scoped_folder, USER, &fresh["base_version"]), 409);
    assert_eq!(run(&url, "default", &reaffirm), receipt);

    let restored = super::restore::restore_copy(&fixture, server);
    fixture.db = restored.join("shunt.sqlite");
    let persisted: (i64, i64, i64) = Connection::open(&fixture.db)
        .unwrap()
        .query_row(
            "SELECT
                (SELECT count(*) FROM artifact_folders WHERE issue=?1),
                (SELECT count(*) FROM artifact_reaffirmations WHERE issue=?1),
                (SELECT count(*) FROM transition_evidence WHERE issue=?1 AND folder_id=?2)",
            [id, second],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(persisted, (2, 1, 1));
    let (_server, url) = fixture.server("");
    assert_eq!(run(&url, "default", &reaffirm), receipt);
    assert_eq!(
        run(&url, "ops", &inspect)["current"]["manifest"],
        before_manifest
    );
    assert_eq!(
        quarantine::post(&path(&url, "ops"), USER, fresh).status(),
        409
    );
}

#[test]
fn owner_reaffirms_current_file_and_folder_on_reentry_and_verifies_the_history() {
    use super::activation::publish_gate_artifact;
    use super::blockers::issue_activity;

    let mut f = Fixture::new();
    let definition = f.root.path().join("reaffirm.json");
    let mut graph: Value = serde_json::from_str(DEFINITION).unwrap();
    graph["transitions"][3]["requirements"] = json!([
        {"kind":"file","name":"proof"}, {"kind":"folder","name":"results"}
    ]);
    fs::write(&definition, graph.to_string()).unwrap();
    let (server, url) = f.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    install_routing_policy(&url, ACTOR);
    select_fixture_workflow(&url, "default", "00000000-0000-0000-0000-000000000061");
    let issue = create(&url, &[]);
    let enter_check = || {
        let base = version(&url, &issue);
        issue_action(&url, &issue, "send", json!({"base_version":base}))
            .error_for_status()
            .unwrap();
    };
    enter_check();
    let publish = |name, kind, content| {
        publish_gate_artifact(&url, &issue, version(&url, &issue), name, kind, content)
    };
    let older_file = publish("proof", "file", "unchanged proof");
    let source_file = publish("proof", "file", "unchanged proof");
    let wrong_kind = publish("results", "file", "unrelated file bytes");
    let other_folder = publish("other", "folder", "different result");
    let source_folder = publish("results", "folder", "unchanged result");
    let rework = |pins: Value| {
        issue_action(
            &url,
            &issue,
            "rework",
            json!({
                "base_version":version(&url, &issue), "evidence_versions":pins
            }),
        )
    };
    rework(json!([source_file, source_folder]))
        .error_for_status()
        .unwrap();
    enter_check();

    let before = observed(&url, &issue);
    for gate in before["artifact_gates"]["rework"].as_array().unwrap() {
        assert_eq!(gate["status"], "stale");
    }
    assert_eq!(rework(json!([source_file, source_folder])).status(), 409);

    let route = format!("/v1/issues/{issue}/artifacts/reaffirm");
    let reaffirm = |url: &str, key: &str, body: &Value| {
        quarantine::post(&format!("{url}{route}"), key, body.clone())
    };
    let request = |name, source: &str, base| json!({"name":name,"source_version":source,"base_version":base,"request_id":Uuid::new_v4()});
    let base = before["version"].as_i64().unwrap();
    let file = request("proof", &source_file, base);
    for key in [RUNNER, EXTERNAL] {
        assert_eq!(reaffirm(&url, key, &file).status(), 403);
    }
    for invalid in [
        request("proof", &source_file, base - 1),
        request("proof", &older_file, base),
        request("results", &wrong_kind, base),
        request("results", &source_file, base),
    ] {
        assert_eq!(reaffirm(&url, USER, &invalid).status(), 409);
    }
    assert_eq!(observed(&url, &issue), before);

    let file_result = command()
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", &url)
        .args([
            "artifact",
            "reaffirm",
            &issue,
            "proof",
            &source_file,
            "--base-version",
            &base.to_string(),
            "--request-id",
            file["request_id"].as_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        file_result.status.success(),
        "{}",
        String::from_utf8_lossy(&file_result.stderr)
    );
    let new_file: Value = serde_json::from_slice(&file_result.stdout).unwrap();
    let folder = request("results", &source_folder, base + 1);
    let qualified = format!("{url}/v1/projects/default/issues/{issue}/artifacts/reaffirm");
    let new_folder: Value = quarantine::post(&qualified, USER, folder.clone())
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(new_file["issue_version"], base + 1);
    assert_eq!(new_folder["issue_version"], base + 2);
    let confirmed = observed(&url, &issue);
    assert_eq!(
        confirmed["state_entry_version"],
        before["state_entry_version"]
    );
    assert_eq!(confirmed["workflow_state"], CHECK);
    let gates = confirmed["artifact_gates"]["rework"].as_array().unwrap();
    assert_eq!(gates.len(), 2);
    for (gate, receipt, source) in [
        (&gates[0], &new_file, &source_file),
        (&gates[1], &new_folder, &source_folder),
    ] {
        assert_eq!(gate["status"], "satisfied");
        assert_eq!(gate["version_id"], receipt["version_id"]);
        assert_ne!(receipt["version_id"], *source);
    }

    let file_id = new_file["version_id"].as_str().unwrap();
    let folder_id = new_folder["version_id"].as_str().unwrap();
    let contents = |url: &str, path: &str| {
        http()
            .get(format!("{url}/v1/issues/{issue}/{path}"))
            .bearer_auth(USER)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .bytes()
            .unwrap()
    };
    for (prefix, prev, next, suffix) in [
        ("artifacts", source_file.as_str(), file_id, ""),
        ("folders", source_folder.as_str(), folder_id, ""),
        (
            "folders",
            source_folder.as_str(),
            folder_id,
            "/member?path=a",
        ),
    ] {
        assert_eq!(
            contents(&url, &format!("{prefix}/{prev}{suffix}")),
            contents(&url, &format!("{prefix}/{next}{suffix}"))
        );
    }
    let mut changed = file.clone();
    changed["source_version"] = json!(file_id);
    assert_eq!(reaffirm(&url, USER, &changed).status(), 409);
    let mut changed = folder.clone();
    changed["base_version"] = json!(base + 2);
    assert_eq!(reaffirm(&url, USER, &changed).status(), 409);
    assert_eq!(observed(&url, &issue), confirmed);

    rework(json!([file_id, folder_id]))
        .error_for_status()
        .unwrap();
    let later = publish("proof", "file", "unchanged proof");
    let history = issue_activity(&url, &issue, 0);
    assert_eq!(
        history
            .iter()
            .filter(|event| event["kind"] == "artifact_reaffirmed")
            .count(),
        2
    );

    let restored = super::restore::restore_copy(&f, server);
    f.db = restored.join("shunt.sqlite");
    Connection::open(&f.db)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_reaffirm_receipt BEFORE INSERT ON artifact_reaffirmations
            BEGIN SELECT RAISE(ABORT,'fixture receipt write failure'); END;",
        )
        .unwrap();
    let (restored_server, restored_url) = f.server("");
    assert_eq!(reaffirm(&restored_url, EXTERNAL, &folder).status(), 403);
    for (body, expected) in [(&file, &new_file), (&folder, &new_folder)] {
        assert_eq!(
            reaffirm(&restored_url, USER, body)
                .error_for_status()
                .unwrap()
                .json::<Value>()
                .unwrap(),
            *expected
        );
    }
    let fresh = request("proof", &later, base + 4);
    assert_eq!(reaffirm(&restored_url, USER, &fresh).status(), 500);
    assert_eq!(version(&restored_url, &issue), base + 4);
    assert_eq!(
        contents(&restored_url, &format!("artifacts/{file_id}")).as_ref(),
        b"unchanged proof"
    );
    shutdown(restored_server);
    let db = Connection::open(&f.db).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM activity WHERE issue_id=?1 AND kind='artifact_reaffirmed'",
            [&issue],
            |r| r.get::<_, i64>(0),
        )
        .unwrap(),
        2
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM artifact_versions WHERE issue=? AND name='proof'",
            [&issue],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        4
    );
    let mut pins = db.prepare("SELECT coalesce(file_id,folder_id) FROM transition_evidence WHERE issue=? ORDER BY sequence,position").unwrap();
    assert_eq!(
        pins.query_map([&issue], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap(),
        [
            source_file.as_str(),
            source_folder.as_str(),
            file_id,
            folder_id
        ]
    );
    drop(pins);
    drop(db);

    // Rehash each image so the semantic checks, including identical content
    // on a superseded or future source, decide whether restore is allowed.
    let bundle = f.root.path().join("bundle");
    let image = bundle.join("shunt.sqlite");
    let manifest = bundle.join("manifest.json");
    let pristine = fs::read(&image).unwrap();
    let metadata = fs::read(&manifest).unwrap();
    let output = f.root.path().join("must-not-restore");
    let source_sql = "UPDATE artifact_reaffirmations SET source_file=? WHERE file_id=?";
    for (defect, edits) in [
        (
            "superseded source",
            vec![(source_sql, vec![older_file.as_str(), file_id])],
        ),
        (
            "future source",
            vec![(source_sql, vec![later.as_str(), file_id])],
        ),
        (
            "wrong visit",
            vec![(
                "UPDATE artifact_versions SET state_entry_version=1 WHERE id=?",
                vec![file_id],
            )],
        ),
        (
            "changed file",
            vec![(
                "UPDATE artifact_versions SET sha256=(SELECT sha256 FROM artifact_versions WHERE id=?) WHERE id=?",
                vec![wrong_kind.as_str(), file_id],
            )],
        ),
        (
            "changed folder",
            vec![
                (
                    "UPDATE artifact_folders SET manifest_sha256=(SELECT manifest_sha256 FROM artifact_folders WHERE id=?) WHERE id=?",
                    vec![other_folder.as_str(), folder_id],
                ),
                (
                    "DELETE FROM artifact_folder_members WHERE folder=?",
                    vec![folder_id],
                ),
                (
                    "INSERT INTO artifact_folder_members SELECT ?,path,bytes,sha256 FROM artifact_folder_members WHERE folder=?",
                    vec![folder_id, other_folder.as_str()],
                ),
            ],
        ),
        (
            "event after the visit closed",
            vec![
                (
                    "UPDATE activity SET sequence=(SELECT max(sequence)+1 FROM activity)
                     WHERE sequence=(SELECT sequence FROM artifact_reaffirmations WHERE file_id=?)",
                    vec![file_id],
                ),
                (
                    "UPDATE artifact_reaffirmations SET sequence=(SELECT max(sequence) FROM activity)
                     WHERE file_id=?",
                    vec![file_id],
                ),
            ],
        ),
        (
            "wrong event",
            vec![(
                "UPDATE activity SET kind='artifact_published' WHERE sequence=(SELECT sequence FROM artifact_reaffirmations WHERE file_id=?)",
                vec![file_id],
            )],
        ),
    ] {
        fs::write(&image, &pristine).unwrap();
        let mut db = Connection::open(&image).unwrap();
        let tx = db.transaction().unwrap();
        tx.pragma_update(None, "defer_foreign_keys", true).unwrap();
        for (sql, params) in edits {
            assert_eq!(
                tx.execute(sql, rusqlite::params_from_iter(params)).unwrap(),
                1
            );
        }
        tx.commit().unwrap();
        drop(db);
        let bytes = fs::read(&image).unwrap();
        let mut rehashed: Value = serde_json::from_slice(&metadata).unwrap();
        rehashed["bytes"] = json!(bytes.len());
        rehashed["sha256"] = json!(hex::encode(ring::digest::digest(
            &ring::digest::SHA256,
            &bytes
        )));
        fs::write(&manifest, serde_json::to_vec(&rehashed).unwrap()).unwrap();
        for (operation, paths) in [
            ("verify", vec![&bundle]),
            ("restore", vec![&bundle, &output]),
        ] {
            let result = command()
                .args(["backup", operation])
                .args(paths)
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&result.stderr);
            assert!(
                !result.status.success() && stderr.contains("inconsistent artifact reaffirmation"),
                "{operation}: {defect}: {stderr}"
            );
        }
        assert!(!output.exists());
    }
}

#[test]
fn owner_links_projects_and_archived_dependents_follow_live_prerequisites() {
    let mut f = Fixture::new();
    let definition = f.root.path().join("cross-project-reentry.json");
    let mut graph: Value = serde_json::from_str(DEFINITION).unwrap();
    graph["transitions"].as_array_mut().unwrap().push(json!({
        "id":"00000000-0000-0000-0000-000000000073","action":"complete",
        "source_state_id":BUILD,"destination_state_id":DONE,
        "actors":[{"kind":"agent"}],"requirements":[]
    }));
    fs::write(&definition, graph.to_string()).unwrap();
    let (server_process, url) = f.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    allow_fixed_pair(&url, "default", BUILD);
    policy(
        &url,
        1,
        r#"package shunt.routing
        destination := {"kind":"external_actor","actor":"tracer"} if input.project.id == "default"
        destination := {"kind":"agent"} if input.project.id == "ops""#,
    );
    let owner = |url: &str, args: &[&str]| {
        command()
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", url)
            .env("SHUNT_PROJECT", "default")
            .args(args)
            .output()
            .unwrap()
    };
    let read_result = |output: std::process::Output| -> Value {
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let project = |url: &str, args: &[&str]| {
        read_result(owner(
            url,
            &[&["--project", "ops", "project"], args].concat(),
        ))
    };
    let workflow = "00000000-0000-0000-0000-000000000061";
    post(
        &format!("{url}/v1/projects"),
        USER,
        json!({"id":"ops","name":"Ops / Night","workflow_id":workflow,"workflow_revision":13}),
    )
    .error_for_status()
    .unwrap();
    let ops_repository = Uuid::new_v4();
    http()
        .put(format!(
            "{url}/v1/projects/ops/context/items/{ops_repository}"
        ))
        .bearer_auth(USER)
        .json(&json!({"base_revision":0,"item":{
            "scope":{"scope":"project","project_id":"ops"},"position":0,"name":"ops-repo",
            "payload":{"kind":"repository","source":f.repo,"reference":"HEAD","checkout_dir":"ops"}
        }}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    allow_fixed_pair(&url, "ops", BUILD);
    let create_default = |extra: &[&str]| {
        read_result(owner(
            &url,
            &[&["issue", "create", "--title", "re-entry fixture"], extra].concat(),
        ))["issue_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    select_fixture_workflow(&url, "default", "00000000-0000-0000-0000-000000000061");
    let prerequisite = create_default(&[]);
    let control = create_default(&["--blocked-by", &prerequisite]);
    let dependent = read_result(owner(
        &url,
        &[
            "--project",
            "ops",
            "issue",
            "create",
            "--title",
            "sibling dependent",
        ],
    ));
    let id = dependent["issue_id"].as_str().unwrap();
    let sibling = |url: &str| read_result(owner(url, &["issue", "show", "ops/1"]));
    assert_eq!(show(&url, &prerequisite)["number"], 1);
    assert_eq!(sibling(&url)["number"], 1);
    assert_eq!(sibling(&url)["issue_id"], id);
    assert_ne!(id, prerequisite);

    let link = |url: &str, verb: &str| owner(url, &["issue", verb, "default/1", "ops/1"]);
    let denied = |status, output: std::process::Output| {
        assert!(!output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(&format!("HTTP {status}")),
            "{output:?}"
        );
    };
    for key in [EXTERNAL, RUNNER] {
        assert_eq!(
            http()
                .put(format!("{url}/v1/issues/{id}/blockers/{prerequisite}"))
                .bearer_auth(key)
                .send()
                .unwrap()
                .status(),
            403
        );
    }
    assert_eq!(
        post(&format!("{url}/v1/projects/ops/issues"), USER,
             json!({"request_id":Uuid::new_v4(),"title":"foreign initial","blocked_by":[prerequisite]})).status(),
        404
    );
    let edited = link(&url, "block");
    assert!(edited.status.success(), "{edited:?}");
    let linked = sibling(&url);
    assert_eq!(linked["blockers"][0]["issue_id"], prerequisite);
    let edited = link(&url, "block");
    assert!(edited.status.success(), "{edited:?}");
    assert_eq!(sibling(&url)["version"], linked["version"]);
    denied(422, owner(&url, &["issue", "block", "ops/1", "default/1"]));
    let edited = link(&url, "unblock");
    assert!(edited.status.success(), "{edited:?}");
    assert!(sibling(&url)["blockers"].as_array().unwrap().is_empty());
    let edited = link(&url, "block");
    assert!(edited.status.success(), "{edited:?}");

    project(&url, &["pause", "--base-revision", "1"]);
    project(&url, &["archive", "--base-revision", "1"]);
    let frozen = sibling(&url);
    let initial_control = show(&url, &control);
    assert_eq!(frozen["status"], "blocked");
    assert_eq!(frozen["pickup_hold_reason"], "project_archived");
    assert!(link(&url, "block").status.success());
    denied(409, link(&url, "unblock"));
    denied(409, owner(&url, &["issue", "block", "ops/1", "default/2"]));
    let complete = |url: &str, key: &str| {
        for action in ["send", "accept"] {
            issue_action_as(
                url,
                &prerequisite,
                action,
                key,
                json!({"base_version":version(url,&prerequisite)}),
            )
            .error_for_status()
            .unwrap();
        }
    };
    complete(&url, EXTERNAL);
    let cleared = sibling(&url);
    assert_eq!(cleared["blockers"][0]["complete"], true);
    assert_ne!(cleared["status"], "blocked");
    assert_eq!(cleared["version"], frozen["version"]);
    assert_eq!(
        show(&url, &control)["version"],
        initial_control["version"].as_i64().unwrap() + 1
    );
    let proof = publish(&url, &prerequisite);
    take(
        &url,
        &prerequisite,
        "reopen",
        version(&url, &prerequisite),
        &proof,
    );
    assert_eq!(sibling(&url), frozen);
    assert_eq!(
        show(&url, &control)["version"],
        initial_control["version"].as_i64().unwrap() + 2
    );

    let restored = restore::restore_copy(&f, server_process);
    let restore_receipt: Value =
        serde_json::from_slice(&fs::read(restored.join("restore-manifest.json")).unwrap()).unwrap();
    f.db = restored.join("shunt.sqlite");
    let (server_process, url) = f.server("");
    let mut held = frozen.clone();
    held["pickup_hold_reason"] = json!("restore_hold");
    assert_eq!(sibling(&url), held);
    denied(
        409,
        owner(
            &url,
            &[
                "--project",
                "ops",
                "project",
                "unarchive",
                "--base-revision",
                "2",
            ],
        ),
    );
    post(
        &format!("{url}/v1/restore"),
        USER,
        json!({
            "restore_id":restore_receipt["restore"]["restore_id"],"original_fenced":true
        }),
    )
    .error_for_status()
    .unwrap();

    let opened = project(&url, &["unarchive", "--base-revision", "2"]);
    assert_eq!(
        (opened["archived"].as_bool(), opened["paused"].as_bool()),
        (Some(false), Some(true))
    );
    let after = sibling(&url);
    assert_eq!(after["blockers"], frozen["blockers"]);
    assert_eq!(after["version"], frozen["version"].as_i64().unwrap() + 1);
    let stale = http()
        .patch(format!("{url}/v1/projects/ops/issues/{id}"))
        .bearer_auth(USER)
        .json(&json!({"base_version":frozen["version"],"task":"stale edit"}))
        .send()
        .unwrap();
    assert_eq!(stale.status(), 409);
    let paused = project(&url, &["show"]);
    assert_eq!(paused["paused"], true);
    project(&url, &["resume", "--base-revision", "2"]);
    assert_eq!(sibling(&url)["status"], "blocked");
    let (_, restored_key) =
        super::integration_key::register(&url, &f.root.path().join("restored-project-links-key"));
    super::integration_key::grant_projects(&url, &["default"]);
    complete(&url, &restored_key);

    let declaration =
        shunt::runner_declaration::Declaration::local_command().with_enabled_agents(Some(vec![
            format!("ops/{workflow}/{BUILD}").parse().unwrap(),
        ]));
    let mut stream = BufReader::new(
        super::declarations::connect_work(
            &url,
            RUNNER,
            &serde_json::to_value(declaration).unwrap(),
            WAIT,
        )
        .error_for_status()
        .unwrap(),
    );
    let offer = frame(&mut stream);
    assert_eq!(offer["project_id"], "ops");
    assert_eq!(sibling(&url)["blockers"][0]["complete"], true);
    let registration: Value = register(&url, Uuid::new_v4(), &offer)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let run = registration["run_id"].as_str().unwrap();
    let mut executor = super::blockers::run_executor(
        &url,
        &registration,
        r#"
        jq -e '.context.project_id == "ops"' >/dev/null
        test ! -e .git
        test "$(cat ops/fixture)" = "committed fixture"
        candidate=$("$SHUNT_AGENT_CLI" issue queue | jq -ce --arg id "$1" '.[] | select(.issue == $id)')
        "$SHUNT_AGENT_CLI" issue claim --candidate "$candidate" >/dev/null
        observed=$("$SHUNT_AGENT_CLI" issue actions "$1")
        base=$(printf '%s' "$observed" | jq -er .version)
        revision=$(printf '%s' "$observed" | jq -er .workflow_revision)
        "$SHUNT_AGENT_CLI" issue transition "$1" complete --base-version "$base" --workflow-revision "$revision" >/dev/null
        printf '%s' '{"output_tokens":0,"scope":"restored-ops-fixture"}' > "$SHUNT_USAGE_FILE"
        "#,
        &[Path::new(id)],
    );
    let execution = executor.execution_id();
    assert!(executor.wait_for_exit().success());
    let history = agent_history(&url, run);
    assert_eq!(history["project_id"], "ops");
    assert_eq!(
        history["repositories"][0]["source"]["item_id"],
        json!(ops_repository)
    );
    assert_eq!(history["repositories"][0]["checkout_dir"], "ops");
    assert_eq!(history["phase"], "settled");
    assert_eq!(history["settlement"]["process"]["code"], 0);
    assert_eq!(
        history["settlement"]["process"]["checkouts"][0]["commit"],
        f.revision
    );
    assert_eq!(history["settlement"]["outcome"], "progress");
    assert_eq!(history["claims"].as_array().unwrap().len(), 1);
    assert_eq!(history["claims"][0]["issue_id"], id);
    assert_eq!(history["claims"][0]["outcome"], "transitioned");
    assert_eq!(sibling(&url)["workflow_state"], DONE);
    assert_eq!(history["stop_pending"], true);
    quarantine::stop(&url, run, &execution);
    assert_eq!(agent_history(&url, run)["stop_pending"], false);

    let window = [
        "usage",
        "export",
        "--since",
        "0",
        "--until",
        "9223372036854775807",
    ];
    let usage = read_result(owner(&url, &[&["--project", "ops"][..], &window].concat()));
    assert!(usage["next_cursor"].is_null());
    let rows = usage["items"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["run_id"], run);
    assert_eq!(rows[0]["usage_scope"], "agent_run");
    assert_eq!(rows[0]["usage"], history["settlement"]["usage"]);
    assert_eq!(rows[0]["usage"]["output_tokens"], 0);
    assert_eq!(rows[0]["usage"]["scope"], "restored-ops-fixture");
    assert_eq!(read_result(owner(&url, &window))["items"], json!([]));
    drop(stream);
    shutdown(server_process);

    let db = Connection::open(&f.db).unwrap();
    let changes: Vec<String> = db
        .prepare(
            "SELECT kind FROM activity_related WHERE issue_id=?
         AND kind IN ('blocker_completed','blocker_reopened','project_unarchived')
         ORDER BY sequence",
        )
        .unwrap()
        .query_map([id], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(changes, ["project_unarchived", "blocker_completed"]);
    drop(db);
    let bundle = f.root.path().join("after-unarchive");
    for (action, paths) in [("create", vec![&f.db, &bundle]), ("verify", vec![&bundle])] {
        let output = command()
            .args(["backup", action])
            .args(paths)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
}

#[test]
fn unarchive_rejects_old_workflow_action_while_pickup_stays_paused() {
    let mut f = Fixture::new();
    let (process, url) = server(&f);
    policy(&url, 1, ACTOR);
    select_fixture_workflow(&url, "default", "00000000-0000-0000-0000-000000000061");
    let local = create(&url, &[]);
    for action in ["send", "accept"] {
        issue_action(
            &url,
            &local,
            action,
            json!({"base_version":version(&url,&local)}),
        )
        .error_for_status()
        .unwrap();
    }
    post(
        &format!("{url}/v1/projects"),
        USER,
        json!({
            "id":"ops","name":"Ops","workflow_id":"00000000-0000-0000-0000-000000000061",
            "workflow_revision":13
        }),
    )
    .error_for_status()
    .unwrap();
    let foreign: Value = post(
        &format!("{url}/v1/projects/ops/issues"),
        USER,
        json!({
            "request_id": Uuid::new_v4(), "title": "foreign prerequisite"
        }),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    let foreign = foreign["issue_id"].as_str().unwrap();
    assert_eq!(
        super::blockers::set(&url, reqwest::Method::PUT, &local, foreign, USER),
        204
    );
    let proof = publish(&url, &local);
    let pre_archive = show(&url, &local);
    let control = |url: &str, resource, body: Value| -> Value {
        http()
            .put(format!("{url}/v1/projects/default/{resource}"))
            .bearer_auth(USER)
            .json(&body)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    control(&url, "pickup", json!({"base_revision":1,"paused":true}));
    control(&url, "archive", json!({"base_revision":1,"archived":true}));
    let restored = restore::restore_copy(&f, process);
    let receipt: Value =
        serde_json::from_slice(&fs::read(restored.join("restore-manifest.json")).unwrap()).unwrap();
    f.db = restored.join("shunt.sqlite");
    let (_process, url) = f.server("");
    post(
        &format!("{url}/v1/restore"),
        USER,
        json!({
            "restore_id":receipt["restore"]["restore_id"],"original_fenced":true
        }),
    )
    .error_for_status()
    .unwrap();
    let unarchived = control(&url, "archive", json!({"base_revision":2,"archived":false}));
    assert_eq!(unarchived["paused"], true);
    assert_eq!(unarchived["archived"], false);
    let after = show(&url, &local);
    assert_eq!(
        after["version"],
        pre_archive["version"].as_i64().unwrap() + 1
    );
    assert_eq!(
        after["state_entry_version"],
        pre_archive["state_entry_version"]
    );
    let reopen = |view: &Value| {
        terminal_write(
            &url,
            &local,
            "reopen",
            USER,
            view,
            json!({
                "base_version":view["version"],"evidence_versions":[proof]
            }),
        )
    };
    let refused = reopen(&pre_archive);
    assert_eq!(refused.status(), 409);
    assert!(refused.text().unwrap().contains("stale base_version"));
    let result: Value = reopen(&after).error_for_status().unwrap().json().unwrap();
    assert_eq!(result["workflow_state"], BUILD);
    assert_eq!(show(&url, &local)["status"], "blocked");
}

#[test]
fn typed_evidence_pins_the_latest_kind_and_survives_restore() {
    use std::io::Write as _;

    let mut fixture = Fixture::new();
    let mut graph: Value = serde_json::from_str(DEFINITION).unwrap();
    let text_gate = json!({"kind":"text","name":"notes","content_type_prefix":"text/"});
    graph["transitions"][0]["requirements"] = json!([
        text_gate,
        {"kind":"pull_request","name":"review"}
    ]);
    graph["transitions"][2]["requirements"] = json!([text_gate]);
    let definition = fixture.root.path().join("typed-artifacts.json");
    fs::write(&definition, graph.to_string()).unwrap();
    let (server, url) = fixture.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    allow_fixed_pair(&url, "default", BUILD);
    policy(&url, 1, ROUTES);
    select_fixture_workflow(&url, "default", "00000000-0000-0000-0000-000000000061");
    let issue = create(&url, &[]);
    let note = "https://example.invalid/notes";
    let input_id = Uuid::new_v4().to_string();
    let command_line = |url: &str, key, args: &[&str]| {
        let mut cmd = command();
        cmd.env("SHUNT_API_KEY", key)
            .env("SHUNT_SERVER", url)
            .arg("artifact")
            .args(args);
        cmd
    };
    let parsed = |output: std::process::Output| {
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let text_upload = |base: i64, request: &str, media: &str| {
        let mut child = command_line(
            &url,
            USER,
            &[
                "attach",
                &issue,
                "notes",
                "--text",
                "--content-type",
                media,
                "--base-version",
                &base.to_string(),
                "--request-id",
                request,
            ],
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(note.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };
    let initial_version = version(&url, &issue);
    let first = parsed(text_upload(initial_version, &input_id, "text/markdown"));
    assert_eq!(
        parsed(text_upload(initial_version, &input_id, "text/markdown")),
        first
    );
    assert!(
        !text_upload(initial_version, &input_id, "text/plain")
            .status
            .success()
    );
    assert_eq!(version(&url, &issue), first["issue_version"]);
    let link_request = Uuid::new_v4().to_string();
    let link_base = version(&url, &issue).to_string();
    let url_upload = |kind| {
        command_line(
            &url,
            USER,
            &[
                "attach",
                &issue,
                "notes",
                kind,
                note,
                "--base-version",
                &link_base,
                "--request-id",
                &link_request,
            ],
        )
        .output()
        .unwrap()
    };
    let link = parsed(url_upload("--link"));
    let changed_kind = url_upload("--pull-request");
    assert!(!changed_kind.status.success());
    assert!(
        String::from_utf8_lossy(&changed_kind.stderr).contains("Shunt request rejected (HTTP 409)"),
        "{changed_kind:?}"
    );
    assert_eq!(version(&url, &issue), link["issue_version"]);

    let (stream, registration) = launch_fixture(&url);
    let agent = Agent::registered(&registration);
    agent.start(&url).error_for_status().unwrap();
    let held = claim(&url, &agent, &issue);
    let agent_actions = || {
        http()
            .get(format!(
                "{url}/v1/agents/{}/issues/{issue}/workflow",
                agent.id
            ))
            .bearer_auth(&agent.key)
            .query(&[("execution_id", agent.execution)])
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap()
    };
    let mismatched = agent_actions();
    assert_eq!(
        mismatched["artifact_gates"]["submit"][0]["status"], "type_mismatch",
        "{mismatched:#}"
    );
    parsed(text_upload(
        version(&url, &issue),
        &Uuid::new_v4().to_string(),
        "application/octet-stream",
    ));
    let mismatch = agent_actions();
    assert_eq!(
        mismatch["artifact_gates"]["submit"][0]["current_kind"],
        "text"
    );
    assert_eq!(
        mismatch["artifact_gates"]["submit"][0]["status"],
        "type_mismatch"
    );
    let latest = parsed(text_upload(
        version(&url, &issue),
        &Uuid::new_v4().to_string(),
        "text/markdown",
    ));
    let pr_url = "https://example.invalid/pulls/42";
    let request = Uuid::new_v4().to_string();
    let pr_version = version(&url, &issue).to_string();
    let pr_args = [
        "attach",
        &issue,
        "review",
        "--pull-request",
        pr_url,
        "--base-version",
        &pr_version,
        "--request-id",
        &request,
    ];
    let agent_upload = || {
        command_line(&url, &agent.key, &pr_args)
            .env("SHUNT_AGENT_RUN", &agent.id)
            .env("SHUNT_AGENT_EXECUTION", agent.execution.to_string())
            .output()
            .unwrap()
    };
    let pr = parsed(agent_upload());
    assert_eq!(parsed(agent_upload()), pr);
    let agent_view = agent_actions();
    assert_eq!(
        agent_view["artifact_gates"]["submit"][0]["version_id"],
        latest["version_id"]
    );
    assert_eq!(
        agent_view["artifact_gates"]["submit"][1]["version_id"],
        pr["version_id"]
    );
    post(
        &format!("{url}/v1/agents/{}/claims/{held}/action",agent.id),
        &agent.key,
        json!({"execution_id":agent.execution,"action":"submit","body":{
            "base_version":agent_view["version"],"workflow_revision":agent_view["workflow_revision"],
            "evidence_versions":[latest["version_id"],pr["version_id"]]
        }}),
    ).error_for_status().unwrap();
    assert!(!agent_upload().status.success());
    finish(&url, &agent);
    agent.stop(&url, agent.execution);
    drop(stream);

    let check = observed(&url, &issue);
    assert_eq!(check["artifact_gates"]["accept"][0]["status"], "stale");
    let fresh = parsed(
        command_line(
            &url,
            USER,
            &[
                "reaffirm",
                &issue,
                "notes",
                latest["version_id"].as_str().unwrap(),
                "--base-version",
                &version(&url, &issue).to_string(),
                "--request-id",
                &Uuid::new_v4().to_string(),
            ],
        )
        .output()
        .unwrap(),
    );
    let fresh_id = fresh["version_id"].as_str().unwrap();
    let accepted = take(&url, &issue, "accept", version(&url, &issue), fresh_id);
    assert_eq!(accepted["workflow_state"], DONE);
    let pinned = show(&url, &issue)["transition_evidence"]["artifacts"][0].clone();
    assert_eq!(pinned["version_id"], fresh_id);
    assert_eq!(pinned["kind"], "text");
    assert_eq!(pinned["content_type"], "text/markdown");

    fixture.db = super::restore::restore_copy(&fixture, server).join("shunt.sqlite");
    let (_server, url) = fixture.server("");
    assert_eq!(
        show(&url, &issue)["transition_evidence"]["artifacts"][0],
        pinned
    );
    for (receipt, name, kind, body) in [
        (&link, "notes", "link", note),
        (&pr, "review", "pull_request", pr_url),
        (&fresh, "notes", "text", note),
    ] {
        let path = fixture.root.path().join(kind);
        let out = command_line(
            &url,
            USER,
            &[
                "get",
                &issue,
                name,
                "--version",
                &receipt["version"].to_string(),
                "--out",
                path.to_str().unwrap(),
            ],
        )
        .output()
        .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(fs::read(&path).unwrap(), body.as_bytes());
    }
}

#[test]
fn reaffirming_a_pr_reference_pins_a_new_version_after_reentry() {
    const PR: &str = "https://example.invalid/pulls/42";

    let mut fixture = Fixture::new();
    let mut graph: Value = serde_json::from_str(DEFINITION).unwrap();
    let gate = json!([{"kind":"pull_request","name":"review"}]);
    graph["transitions"][2]["requirements"] = gate.clone();
    graph["transitions"][3]["requirements"] = gate;
    let definition = fixture.root.path().join("pr-reaffirmation.json");
    fs::write(&definition, graph.to_string()).unwrap();
    let (server, url) = fixture.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    install_routing_policy(&url, ACTOR);
    select_fixture_workflow(&url, "default", graph["id"].as_str().unwrap());
    let issue = create(&url, &[]);
    let enter_check = || {
        issue_action(
            &url,
            &issue,
            "send",
            json!({"base_version":version(&url, &issue)}),
        )
        .error_for_status()
        .unwrap();
    };
    enter_check();
    let first_visit = observed(&url, &issue);
    assert_eq!(first_visit["workflow_state"], CHECK);

    let artifact = |url: &str, args: &[&str]| {
        let output = command()
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", url)
            .arg("artifact")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        output.stdout
    };
    let original: Value = serde_json::from_slice(&artifact(
        &url,
        &[
            "attach",
            &issue,
            "review",
            "--pull-request",
            PR,
            "--base-version",
            &first_visit["version"].to_string(),
            "--request-id",
            &Uuid::new_v4().to_string(),
        ],
    ))
    .unwrap();
    assert_eq!(original["version"], 1);
    let original_id = original["version_id"].as_str().unwrap();
    let reworked = take(&url, &issue, "rework", version(&url, &issue), original_id);
    assert_eq!(reworked["workflow_state"], BUILD);
    enter_check();

    let current = observed(&url, &issue);
    assert_eq!(current["workflow_state"], CHECK);
    assert_ne!(
        current["state_entry_version"],
        first_visit["state_entry_version"]
    );
    let stale = &current["artifact_gates"]["accept"][0];
    assert_eq!(stale["status"], "stale");
    assert_eq!(stale["current_kind"], "pull_request");
    let refused = issue_action(
        &url,
        &issue,
        "accept",
        json!({"base_version":current["version"],"evidence_versions":[original_id]}),
    );
    assert_eq!(refused.status(), 409);
    assert_eq!(show(&url, &issue)["version"], current["version"]);

    let base = current["version"].to_string();
    let request = Uuid::new_v4().to_string();
    let reaffirm = [
        "reaffirm",
        &issue,
        "review",
        original_id,
        "--base-version",
        &base,
        "--request-id",
        &request,
    ];
    let fresh: Value = serde_json::from_slice(&artifact(&url, &reaffirm)).unwrap();
    assert_eq!(fresh["version"], 2);
    assert_eq!(
        fresh["issue_version"],
        current["version"].as_i64().unwrap() + 1
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&artifact(&url, &reaffirm)).unwrap(),
        fresh
    );
    let fresh_id = fresh["version_id"].as_str().unwrap();
    assert_ne!(fresh_id, original_id);
    let ready = observed(&url, &issue);
    assert_eq!(ready["workflow_state"], CHECK);
    assert_eq!(ready["state_entry_version"], current["state_entry_version"]);
    assert_eq!(ready["version"], fresh["issue_version"]);
    let checked = &ready["artifact_gates"]["accept"][0];
    assert_eq!(checked["status"], "satisfied");
    assert_eq!(checked["version_id"], fresh_id);
    let accepted = take(&url, &issue, "accept", version(&url, &issue), fresh_id);
    assert_eq!(accepted["workflow_state"], DONE);
    let pinned = show(&url, &issue)["transition_evidence"]["artifacts"].clone();
    assert_eq!(pinned.as_array().unwrap().len(), 1);
    assert_eq!(pinned[0]["version_id"], fresh_id);
    assert_eq!(pinned[0]["kind"], "pull_request");

    fixture.db = super::restore::restore_copy(&fixture, server).join("shunt.sqlite");
    let (_server, url) = fixture.server("");
    let held: Value = http()
        .get(format!("{url}/v1/restore"))
        .bearer_auth(USER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert!(held["restore_id"].is_string());
    assert_eq!(
        show(&url, &issue)["transition_evidence"]["artifacts"],
        pinned
    );
    let history: Value =
        serde_json::from_slice(&artifact(&url, &["show", &issue, "review", "--json"])).unwrap();
    assert_eq!(history["history"].as_array().unwrap().len(), 1);
    for (saved, receipt) in [
        (&history["current"], &fresh),
        (&history["history"][0], &original),
    ] {
        assert_eq!(saved["kind"], "pull_request");
        assert_eq!(saved["version"], receipt["version"]);
        assert_eq!(saved["version_id"], receipt["version_id"]);
        let path = fixture.root.path().join(receipt["version"].to_string());
        artifact(
            &url,
            &[
                "get",
                &issue,
                "review",
                "--version",
                &receipt["version"].to_string(),
                "--out",
                path.to_str().unwrap(),
            ],
        );
        assert_eq!(fs::read(&path).unwrap(), PR.as_bytes());
    }
}

#[test]
fn state_agents_check_review_and_merge_after_rework() {
    const REVIEW: &str = "00000000-0000-0000-0000-000000000067";
    let f = Fixture::new();
    let definition = f.root.path().join("delivery.json");
    let mut graph: Value = serde_json::from_str(DEFINITION).unwrap();
    graph["states"].as_array_mut().unwrap().push(json!({
        "id": REVIEW, "name":"Review", "position":3, "category":"active"
    }));
    let edges = graph["transitions"].as_array_mut().unwrap();
    edges.retain(|edge| {
        matches!(
            edge["action"].as_str(),
            Some("submit" | "accept" | "rework")
        )
    });
    for edge in edges.iter_mut() {
        edge["actors"] = json!([{"kind":"agent"}]);
        if edge["action"] != "submit" {
            edge["source_state_id"] = json!(REVIEW);
        }
        if edge["action"] == "accept" {
            edge["action"] = json!("merge");
            edge["requirements"] = json!([{"kind":"file","name":"proof"}]);
        }
    }
    edges.push(json!({
        "id":"00000000-0000-0000-0000-000000000073", "action":"checks-pass",
        "source_state_id":CHECK, "destination_state_id":REVIEW,
        "actors":[{"kind":"agent"}], "requirements":[]
    }));
    fs::write(&definition, graph.to_string()).unwrap();
    let (_server, url) = f.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    for state in [BUILD, CHECK, REVIEW] {
        allow_fixed_pair(&url, "default", state);
    }
    declarations::install_agent_policy(&url);
    select_fixture_workflow(&url, "default", graph["id"].as_str().unwrap());
    let issue = create(&url, &[]);
    let mut stream = availability_stream(&url, WAIT);
    let mut claims = std::collections::HashSet::new();
    let mut start = |state: &str| {
        assert_eq!(show(&url, &issue)["workflow_state"], state);
        let offer = loop {
            let offer = frame(&mut stream);
            if offer["project_id"] == "default" && offer["state"] == state {
                break offer;
            }
        };
        let agent = Agent::registered(
            &register(&url, Uuid::new_v4(), &offer)
                .error_for_status()
                .unwrap()
                .json()
                .unwrap(),
        );
        assert_eq!(agent.start(&url).status(), 204);
        let id = claim(&url, &agent, &issue);
        assert!(
            claims.insert(id.clone()),
            "a new state visit reused a claim"
        );
        (agent, id)
    };
    let proof_file = f.root.path().join("review-proof");
    let publish_review = |agent: &Agent, content: &str| {
        fs::write(&proof_file, content).unwrap();
        let output = command()
            .env("SHUNT_API_KEY", &agent.key)
            .env("SHUNT_AGENT_RUN", &agent.id)
            .env("SHUNT_AGENT_EXECUTION", agent.execution.to_string())
            .env("SHUNT_SERVER", &url)
            .args(["artifact", "attach", &issue, "proof", "--file"])
            .arg(&proof_file)
            .args([
                "--base-version",
                &version(&url, &issue).to_string(),
                "--request-id",
                &Uuid::new_v4().to_string(),
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["version_id"].clone()
    };
    let transition = |agent: &Agent, claim: &str, action, evidence| {
        let current = show(&url, &issue);
        post(
            &format!("{url}/v1/agents/{}/claims/{claim}/action", agent.id),
            &agent.key,
            json!({"execution_id":agent.execution,"action":action,"body":{
                "base_version":current["version"],
                "workflow_revision":current["workflow_revision"],
                "evidence_versions":evidence}}),
        )
    };
    let settle = |agent: &Agent| {
        assert_eq!(finish(&url, agent)["outcome"], "progress");
        agent.stop(&url, agent.execution);
    };

    let mut earlier = Value::Null;
    for revisit in [false, true] {
        let (builder, id) = start(BUILD);
        transition(&builder, &id, "submit", json!([]))
            .error_for_status()
            .unwrap();
        settle(&builder);
        let (checker, id) = start(CHECK);
        transition(&checker, &id, "checks-pass", json!([]))
            .error_for_status()
            .unwrap();
        settle(&checker);
        let (reviewer, id) = start(REVIEW);
        if revisit {
            assert_eq!(
                transition(&reviewer, &id, "merge", json!([earlier])).status(),
                409
            );
            let current = publish_review(&reviewer, "review accepted");
            assert_ne!(current, earlier);
            transition(&reviewer, &id, "merge", json!([current]))
                .error_for_status()
                .unwrap();
            let issue = show(&url, &issue);
            assert_eq!(issue["workflow_state"], DONE);
            assert_eq!(
                issue["transition_evidence"]["artifacts"][0]["version_id"],
                current
            );
        } else {
            earlier = publish_review(&reviewer, "rework requested");
            transition(&reviewer, &id, "rework", json!([earlier]))
                .error_for_status()
                .unwrap();
        }
        settle(&reviewer);
    }
}

#[test]
fn direct_member_reopens_a_sibling_terminal_issue_with_exact_evidence() {
    const WORKFLOW: &str = "00000000-0000-0000-0000-000000000061";
    let mut fixture = Fixture::new();
    let mut spec: Value = serde_json::from_str(DEFINITION).unwrap();
    for index in [1, 2] {
        spec["transitions"][index]["actors"] = json!([{"kind":"user"}]);
    }
    let definition = fixture.root.path().join("sibling-reopen.json");
    fs::write(&definition, spec.to_string()).unwrap();
    let (server, url) = fixture.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    select_fixture_workflow(&url, "default", WORKFLOW);
    let local = create(&url, &[]);
    post(
        &format!("{url}/v1/projects"),
        USER,
        json!({"id":"ops","name":"Operations","workflow_id":WORKFLOW,"workflow_revision":13}),
    )
    .error_for_status()
    .unwrap();
    let issue = issue_cli(&url, Some("ops"), &["create", "--title", "sibling work"]);
    let issue_id = issue["issue_id"].as_str().unwrap();
    let dependent = issue_cli(
        &url,
        Some("ops"),
        &["create", "--title", "dependent", "--blocked-by", "ops/1"],
    );
    let dependent = dependent["issue_id"].as_str().unwrap();
    let cli_show = |url: &str, id: &str| issue_cli(url, Some("ops"), &["show", id]);
    let control = |url: &str, command, body: Value| {
        http()
            .put(format!("{url}/v1/projects/ops/{command}"))
            .bearer_auth(USER)
            .json(&body)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap()
    };
    let transition = |url: &str, action, key, body: Value| {
        post(
            &format!("{url}/v1/projects/ops/issues/1/transition/{action}"),
            key,
            body,
        )
    };

    policy(
        &url,
        1,
        "package shunt.routing\ndestination := {\"kind\":\"any_user\"}",
    );
    for action in ["send", "accept"] {
        let observed = issue_cli(&url, Some("ops"), &["actions", "1"]);
        assert_eq!(observed["available_actions"], json!([action]));
        transition(
            &url,
            action,
            USER,
            json!({
                "base_version":observed["version"],"workflow_revision":observed["workflow_revision"]
            }),
        )
        .error_for_status()
        .unwrap();
    }
    assert_eq!(cli_show(&url, "1")["workflow_state"], DONE);
    assert_ne!(cli_show(&url, "2")["status"], "blocked");
    // Even a policy choosing an integration does not gate a terminal action.
    policy(&url, 2, ACTOR);
    let path = fixture.root.path().join("reopening-member.key");
    let proof = command()
        .args(["member", "key", "--key-file"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(proof.status.success());
    let member_proof: Value = serde_json::from_slice(&proof.stdout).unwrap();
    let member = fs::read_to_string(&path).unwrap();
    let member = member.trim();
    post(
        &format!("{url}/v1/members"),
        USER,
        json!({"id":"reopener","fingerprint":member_proof["fingerprint"]}),
    )
    .error_for_status()
    .unwrap();
    let run_cli = |url: &str, args: &[&str]| {
        let output = command()
            .env("SHUNT_SERVER", url)
            .env("SHUNT_API_KEY", member)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let read = |url: &str| run_cli(url, &["issue", "actions", "ops/1"]);
    let terminal = read(&url);
    assert_eq!(terminal["issue_id"], issue_id);
    assert_eq!(terminal["available_actions"], json!(["reopen"]));
    assert!(terminal["route_decision"].is_null());
    let body = |view: &Value, evidence: Value| {
        json!({
            "base_version":view["version"], "workflow_revision":view["workflow_revision"], "evidence_versions":evidence
        })
    };
    let missing = transition(&url, "reopen", member, body(&terminal, json!([])));
    assert_eq!(missing.status(), 409);
    assert_eq!(
        missing.json::<Value>().unwrap()["artifact_gates"][0]["status"],
        "missing"
    );
    assert_eq!(read(&url), terminal);
    assert_eq!(
        transition(&url, "reopen", EXTERNAL, body(&terminal, json!([]))).status(),
        403
    );
    assert_eq!(
        transition(&url, "reopen", RUNNER, body(&terminal, json!([]))).status(),
        403
    );
    assert_eq!(
        post(
            &format!("{url}/v1/issues/{issue_id}/workflow/reopen"),
            member,
            body(&terminal, json!([]))
        )
        .status(),
        404
    );

    let file = fixture.root.path().join("fresh-proof.txt");
    fs::write(&file, "exact evidence to reopen").unwrap();
    let evidence = run_cli(
        &url,
        &[
            "artifact",
            "attach",
            "ops/1",
            "proof",
            "--file",
            file.to_str().unwrap(),
            "--base-version",
            &terminal["version"].to_string(),
        ],
    );
    let version = evidence["version_id"].as_str().unwrap();
    let ready = read(&url);
    assert_eq!(
        transition(&url, "reopen", member, body(&terminal, json!([version]))).status(),
        409
    );
    let mut stale_workflow = ready.clone();
    stale_workflow["workflow_revision"] = json!(ready["workflow_revision"].as_i64().unwrap() - 1);
    assert_eq!(
        transition(
            &url,
            "reopen",
            member,
            body(&stale_workflow, json!([version]))
        )
        .status(),
        409
    );
    for evidence in [json!([]), json!([Uuid::new_v4()])] {
        assert_eq!(
            transition(&url, "reopen", member, body(&ready, evidence)).status(),
            409
        );
    }
    assert_eq!(
        transition(&url, "unconfigured", member, body(&ready, json!([version]))).status(),
        409
    );
    assert_eq!(read(&url), ready);

    control(&url, "pickup", json!({"base_revision":1,"paused":true}));
    control(&url, "archive", json!({"base_revision":1,"archived":true}));
    assert_eq!(read(&url)["available_actions"], json!([]));
    let archived = transition(&url, "reopen", member, body(&ready, json!([version])));
    assert_eq!(archived.status(), 409);
    assert_eq!(archived.text().unwrap(), "project is archived");
    assert_eq!(
        control(&url, "archive", json!({"base_revision":2,"archived":false}))["paused"],
        true
    );
    assert_eq!(read(&url)["available_actions"], json!(["reopen"]));

    fixture.db = restore::restore_copy(&fixture, server).join("shunt.sqlite");
    let (server, url) = fixture.server("");
    let restore: Value = http()
        .get(format!("{url}/v1/restore"))
        .bearer_auth(USER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(read(&url)["available_actions"], json!([]));
    let held = transition(&url, "reopen", member, body(&ready, json!([version])));
    assert_eq!(held.status(), 409);
    assert_eq!(held.text().unwrap(), "dispatch held after restore");
    post(
        &format!("{url}/v1/restore"),
        USER,
        json!({"restore_id":restore["restore_id"],"original_fenced":true}),
    )
    .error_for_status()
    .unwrap();
    let restored = read(&url);
    assert_eq!(restored["available_actions"], json!(["reopen"]));
    let result = run_cli(
        &url,
        &[
            "issue",
            "transition",
            "ops/1",
            "reopen",
            "--base-version",
            &restored["version"].to_string(),
            "--workflow-revision",
            &restored["workflow_revision"].to_string(),
            "--evidence-version",
            version,
        ],
    );
    assert_eq!(result["workflow_state"], BUILD);
    assert_eq!(
        result["state_entry_version"],
        restored["version"].as_i64().unwrap() + 1
    );
    let reopened = cli_show(&url, "1");
    let audit = &reopened["transition_evidence"];
    assert_eq!(audit["actor"], "reopener");
    assert_eq!(audit["artifacts"][0]["version_id"], version);
    assert_eq!(audit["from_entry_version"], restored["state_entry_version"]);
    assert_eq!(cli_show(&url, "2")["status"], "blocked");
    assert_eq!(show(&url, &local)["version"], 1);
    shutdown(server);
    let db = rusqlite::Connection::open(&fixture.db).unwrap();
    let related: i64 = db
        .query_row(
            "SELECT count(*) FROM activity a JOIN activity_related r USING(sequence)
         WHERE a.issue_id=?1 AND a.action='reopen' AND r.issue_id=?2 AND r.kind='blocker_reopened'",
            [issue_id, dependent],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(related, 1);
}
