use super::*;
use reqwest::Method;

pub(super) fn new_issue(url: &str, task: &str) -> String {
    cli(url, &["create", "--title", task])["issue_id"]
        .as_str()
        .unwrap()
        .into()
}

pub(super) fn new_default_issue(url: &str, task: &str) -> String {
    default_issue_cli(url, &["create", "--title", task])["issue_id"]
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

pub(super) fn complete(url: &str, issue: &str) {
    super::activity::take(url, issue, "complete");
}

pub(super) fn actor_observation(url: &str, issue: &str) -> Value {
    let inspect = || -> Value {
        http()
            .get(format!("{url}/v1/issues/{issue}/workflow"))
            .bearer_auth(EXTERNAL)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    wait_until(|| inspect()["route_decision"].is_string());
    inspect()
}

pub(super) fn actor_complete(url: &str, issue: &str, view: &Value) -> reqwest::blocking::Response {
    quarantine::post(
        &format!("{url}/v1/integration/issues/{issue}/transition/complete"),
        EXTERNAL,
        json!({"base_version":view["version"],"workflow_revision":view["workflow_revision"]}),
    )
}

pub(super) fn routing(url: &str, actor_tasks: &[&str]) {
    let tasks = serde_json::to_string(actor_tasks).unwrap();
    super::activity::install_policy(
        url,
        &format!(
            r#"package shunt.routing
        destination := {{"kind":"external_actor","actor":"tracer"}} if input.issue.task in {tasks}
        destination := {{"kind":"agent"}} if not input.issue.task in {tasks}
    "#
        ),
    );
}

pub(super) struct Agent {
    _work: BufReader<reqwest::blocking::Response>,
    pub(super) launch: Value,
    pub(super) execution: Uuid,
}

impl Agent {
    pub(super) fn start(url: &str) -> Self {
        let (_work, launch) = declarations::launch_fixture(url);
        let a = Self {
            _work,
            launch,
            execution: Uuid::new_v4(),
        };
        quarantine::post(
            &format!("{url}/v1/runs/{}/start", a.id()),
            a.key(),
            json!({"execution_id":a.execution}),
        )
        .error_for_status()
        .unwrap();
        a
    }

    pub(super) fn id(&self) -> &str {
        self.launch["run_id"].as_str().unwrap()
    }
    pub(super) fn key(&self) -> &str {
        self.launch["run_key"].as_str().unwrap()
    }

    pub(super) fn queue(&self, url: &str) -> Vec<Value> {
        http()
            .get(format!("{url}/v1/agents/{}/queue", self.id()))
            .bearer_auth(self.key())
            .query(&[("execution_id", self.execution)])
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    }

    pub(super) fn candidate(&self, url: &str, issue: &str) -> Value {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(candidate) = self
                .queue(url)
                .into_iter()
                .find(|row| row["issue"] == issue)
            {
                return candidate;
            }
            assert!(
                Instant::now() < deadline,
                "issue never became claimable: {issue}"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    pub(super) fn pickup(&self, url: &str, body: Value) -> reqwest::blocking::Response {
        quarantine::post(
            &format!("{url}/v1/agents/{}/claims", self.id()),
            self.key(),
            body,
        )
    }

    pub(super) fn request(&self, candidate: Value) -> Value {
        json!({"execution_id":self.execution,"request":Uuid::new_v4(),"candidate":candidate})
    }

    pub(super) fn claim(&self, url: &str, issue: &str) -> String {
        self.pickup(url, self.request(self.candidate(url, issue)))
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    }

    pub(super) fn history(&self, url: &str) -> Value {
        declarations::agent_history(url, self.id())
    }

    pub(super) fn finish(&self, url: &str, code: i32) -> Value {
        quarantine::post(&format!("{url}/v1/runs/{}/finish", self.id()), self.key(),
            json!({"execution_id":self.execution,"report":{"process":{"status":"exited","code":code,"checkouts":[]}}}))
            .error_for_status().unwrap().json().unwrap()
    }

    pub(super) fn stop(&self, url: &str) {
        quarantine::stop(url, self.id(), &self.execution.to_string());
    }

    fn action(&self, url: &str, claim: &str, action: &str, version: &Value) -> Value {
        quarantine::post(
            &format!("{url}/v1/agents/{}/claims/{claim}/action", self.id()),
            self.key(),
            json!({"execution_id":self.execution,"action":action,"body":{"base_version":version,"workflow_revision":shunt::workflow::WORKFLOW_REVISION}}),
        )
        .error_for_status()
        .unwrap()
        .json()
        .unwrap()
    }

    fn relation(
        &self,
        url: &str,
        method: Method,
        endpoints: (&str, &str),
        run: &str,
        execution: Uuid,
    ) -> reqwest::StatusCode {
        http()
            .request(
                method,
                format!("{url}/v1/issues/{}/blockers/{}", endpoints.0, endpoints.1),
            )
            .query(&[("run_id", run), ("execution_id", &execution.to_string())])
            .bearer_auth(self.key())
            .send()
            .unwrap()
            .status()
    }

    fn edit(&self, url: &str, method: Method, endpoints: (&str, &str)) -> reqwest::StatusCode {
        self.relation(url, method, endpoints, self.id(), self.execution)
    }
}

pub(super) fn assert_no_available_work(url: &str) {
    assert_no_offer(declarations::availability_stream(
        url,
        Duration::from_millis(250),
    ));
}

pub(super) fn assert_no_offer(stream: BufReader<reqwest::blocking::Response>) {
    let error = stream
        .lines()
        .find_map(|line| match line {
            Ok(line) => {
                assert!(!line.starts_with("data:"));
                None
            }
            Err(error) => Some(error),
        })
        .expect("availability stream ended before the deadline");
    assert!(
        error
            .get_ref()
            .and_then(|e| e.downcast_ref::<reqwest::Error>())
            .is_some_and(reqwest::Error::is_timeout)
    );
}

pub(super) fn run_executor(
    url: &str,
    assignment: &Value,
    script: &str,
    paths: &[&Path],
) -> Process {
    let mut executor = command();
    executor.env("SHUNT_SERVER", url).args(["execute"]);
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

    let detail = |issue: &str| {
        http()
            .get(format!("{url}/v1/issues/{issue}"))
            .bearer_auth(USER)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .unwrap()
    };
    let blocker = cli(&url, &["show", "1"]);
    assert_eq!(detail(&prerequisite), blocker.to_string());
    assert_eq!(blocker["run"], Value::Null);
    assert_eq!(blocker["claim"], Value::Null);
    assert!(blocker.get("transition_evidence").is_none());
    assert_eq!(blocker["blocks"], json!([dependent]));
    assert_eq!(blocker["blocks_truncated"], false);
    assert_eq!(blocker["blockers"], json!([]));
    let blocked = cli(&url, &["show", &dependent]);
    assert_eq!(
        blocked["blockers"],
        json!([{"issue_id":prerequisite,"canonical_issue_id":prerequisite,"complete":false}])
    );
    assert_eq!(blocked["blocks"], json!([indirect]));
    assert_eq!(detail(&dependent), blocked.to_string());

    routing(&url, &[]);
    let agent = Agent::start(&url);
    let claim = agent.claim(&url, &prerequisite);
    let claimed = cli(&url, &["show", "1"]);
    assert_eq!(claimed["claim"]["id"], claim);
    let mut recent = claimed["claim"].clone();
    recent["outcome"] = Value::Null;
    assert_eq!(claimed["recent_claims"], json!([recent]));
    assert_eq!(detail(&prerequisite), claimed.to_string());
    for key in [EXTERNAL, RUNNER, agent.key()] {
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
fn owner_issue_detail_keeps_issue_bound_attempts_and_raw_usage() {
    use shunt::protocol::{Finish, Launch, ProcessResult, Receipt, Usage};

    let fixture = Fixture::new();
    let (server, url) = fixture.server("");
    let issue = new_issue(&url, "existing issue-bound attempts");
    super::activity::stop_activity_server(server);
    let launch = json!({
        "issue_id":issue, "task":"existing issue-bound attempts",
        "repository":{"path":fixture.repo,"revision":"main","commit":fixture.revision},
        "workflow_state":shunt::workflow::WorkflowStateId::IMPLEMENT, "state_entry_version":1,
        "workflow_revision":shunt::workflow::WORKFLOW_REVISION, "guidance":"",
        "model":"local-command", "effort":"none"
    });
    let old = Uuid::new_v4();
    let latest = Uuid::new_v4();
    let raw = json!({"input_tokens":0,"fixture":{"shape":[null,true,42]}});
    let process = || ProcessResult::Exited {
        code: 7,
        checkouts: vec![],
    };
    let finish = Finish {
        process: process(),
        usage: Some(raw.clone()),
    };
    let receipt = Receipt {
        run_id: latest,
        process: process(),
        outcome: "stalled".into(),
        usage: Some(Usage::from_report(
            raw,
            &serde_json::from_value::<Launch>(launch.clone()).unwrap(),
        )),
    };
    // The public runner path now creates state-agent runs. Seed two settled issue-bound rows.
    let db = rusqlite::Connection::open(&fixture.db).unwrap();
    db.execute(
        "INSERT INTO runs(id,issue_id,runner,seed_id,launch,assignment_deadline,recovery)
         VALUES(?1,?2,(SELECT id FROM runners),(SELECT seed_id FROM runners),?3,0,'launch_timeout')",
        rusqlite::params![old.to_string(), issue, launch.to_string()],
    )
    .unwrap();
    db.execute(
        "INSERT INTO runs(id,issue_id,runner,seed_id,launch,assignment_deadline,
                          execution_id,owner_deadline,finish,receipt)
         VALUES(?1,?2,(SELECT id FROM runners),(SELECT seed_id FROM runners),?3,0,?4,0,?5,?6)",
        rusqlite::params![
            latest.to_string(),
            issue,
            launch.to_string(),
            Uuid::new_v4().to_string(),
            serde_json::to_string(&finish).unwrap(),
            serde_json::to_string(&receipt).unwrap()
        ],
    )
    .unwrap();
    let runner: String = db
        .query_row("SELECT id FROM runners", [], |row| row.get(0))
        .unwrap();
    drop(db);

    let (_server, url) = fixture.server("");
    let detail = cli(&url, &["show", &issue]);
    assert_eq!(
        detail["previous_attempts"],
        json!([
            {"id":old,"recovery":"launch_timeout","result":null,"launch":launch}
        ])
    );
    assert_eq!(
        detail["run"],
        json!({
            "id":latest, "runner":runner, "phase":"settled", "launch":launch, "logs":[],
            "result":receipt, "recovery":null, "stop_pending":false
        })
    );
    assert_eq!(detail["recent_claims"], json!([]));
    let response = http()
        .get(format!("{url}/v1/issues/{issue}"))
        .bearer_auth(USER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .unwrap();
    assert_eq!(response, detail.to_string());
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
                    "title":"dependent",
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
fn blocker_invalidates_observed_candidate_and_allows_fresh_pickup_after_completion() {
    let fixture = Fixture::new();
    let (_server, url) = fixture.server("");
    routing(&url, &["new prerequisite"]);
    let dependent = new_issue(&url, "first eligible");
    let agent = Agent::start(&url);
    let candidate = agent.candidate(&url, &dependent);
    let request = agent.request(candidate.clone());
    let dependent_entry = cli(&url, &["show", &dependent])["state_entry_version"].clone();
    let prerequisite = cli(
        &url,
        &[
            "create",
            "--title",
            "new prerequisite",
            "--blocks",
            &dependent,
        ],
    )["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();

    assert_eq!(agent.pickup(&url, request.clone()).status(), 409);
    let blocked = cli(&url, &["show", &dependent]);
    assert_eq!(blocked["status"], "blocked");
    assert_eq!(blocked["state_entry_version"], dependent_entry);
    assert_eq!(blocked["strikes"], 0);
    assert!(blocked["claim"].is_null());
    assert!(
        agent
            .queue(&url)
            .iter()
            .all(|row| row["issue"] != dependent)
    );
    assert_eq!(agent.history(&url)["claims"], json!([]));
    for key in [RUNNER, EXTERNAL, agent.key()] {
        assert_eq!(set(&url, Method::PUT, &dependent, &prerequisite, key), 403);
        assert_eq!(
            set(&url, Method::DELETE, &prerequisite, &dependent, key),
            403
        );
    }

    complete(&url, &prerequisite);
    let current = agent.candidate(&url, &dependent);
    assert_ne!(current["version"], candidate["version"]);
    assert_eq!(agent.pickup(&url, request).status(), 409);
    let claim = agent.claim(&url, &dependent);
    let view = cli(&url, &["show", &dependent]);
    assert_eq!(view["claim"]["id"], claim);
    assert_eq!(
        view["blockers"],
        json!([{"issue_id":prerequisite,"canonical_issue_id":prerequisite,"complete":true}])
    );
}

#[test]
fn admitted_blocked_run_keeps_its_result_and_slot_until_its_exact_stop() {
    let fixture = Fixture::new();
    let (_server, url) = fixture.server("");
    routing(&url, &["prerequisite"]);
    let dependent = new_issue(&url, "first");
    let agent = Agent::start(&url);
    let claim = agent.claim(&url, &dependent);
    let prerequisite = new_issue(&url, "prerequisite");
    let queued = new_issue(&url, "eligible after stop");
    let output = command()
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", &url)
        .args(["issue", "block", &prerequisite, &dependent])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        set(&url, Method::PUT, &dependent, &prerequisite, agent.key()),
        403
    );
    let active = cli(&url, &["show", &dependent]);
    assert_eq!(active["status"], "claimed");
    assert_eq!(active["claim"]["id"], claim);
    assert_eq!(
        active["blockers"],
        json!([{"issue_id":prerequisite,"canonical_issue_id":prerequisite,"complete":false}])
    );

    let receipt = agent.finish(&url, 7);
    assert_eq!(agent.finish(&url, 7), receipt);
    assert_eq!(receipt["outcome"], "stalled");
    assert_eq!(receipt["process"]["code"], 7);
    let settled = agent.history(&url);
    assert_eq!(settled["claims"][0]["outcome"], "stalled");
    assert_eq!(settled["stop_pending"], true);
    assert_eq!(cli(&url, &["show", &dependent])["status"], "blocked");
    complete(&url, &prerequisite);

    quarantine::stop(&url, agent.id(), &Uuid::new_v4().to_string());
    assert_eq!(agent.history(&url)["stop_pending"], true);
    assert_no_available_work(&url);
    assert!(cli(&url, &["show", &queued])["claim"].is_null());
    agent.stop(&url);
    let next = Agent::start(&url);
    assert_ne!(next.id(), agent.id());
    next.claim(&url, &queued);
    assert_eq!(agent.history(&url)["stop_pending"], false);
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
            "--title",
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
    let upper = cli(&url, &["create", "--title", "above D", "--blocked-by", &d])["issue_id"]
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
    // Complete P with a real claim. Only P's stream can see the agent identity.
    routing(&url, &[]);
    let agent = Agent::start(&url);
    let claim = agent.claim(&url, &p);
    let base = cli(&url, &["show", &p])["version"].clone();
    let complete = agent.action(&url, &claim, "complete", &base);
    assert_eq!(agent.action(&url, &claim, "complete", &base), complete);
    let run = agent.id();
    let key = agent.key();
    let primary = issue_activity(&url, &p, 0)
        .into_iter()
        .find(|event| event["kind"] == "issue_transitioned")
        .unwrap();
    let updates = issue_activity(&url, &d, d_rows[1]["sequence"].as_i64().unwrap());
    assert_eq!(updates.len(), 1);
    let related = &updates[0];
    assert_eq!(primary["sequence"], related["sequence"]);
    assert_eq!(primary["run_id"], run);
    assert_eq!(related["kind"], "blocker_completed");
    assert_eq!(related["membership"], "updated");
    assert_eq!(related["issue_id"], d);
    assert_eq!(
        related["workflow_state"],
        WorkflowStateId::IMPLEMENT.as_str()
    );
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
            .env("SHUNT_API_KEY", USER)
            .env("SHUNT_SERVER", &url)
            .args(["issue", op, &q, &d])
            .output()
            .unwrap();
        assert!(out.status.success());
        assert!(out.stdout.is_empty());
    }
    let replay = cli(
        &url,
        &[
            "create",
            "--title",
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
        .json(&json!({"title":"D","request_id":request,"blocked_by":[p]}))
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
        .json(&json!({"title":"atomic","request_id":id,"blocks":[b],"blocked_by":[a]}))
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
    // The fixture registers a credential and grants the configured project.
    assert_eq!(before, (4, 10, 3, 11, 3));
    db.execute_batch(
        "CREATE TRIGGER fail_related BEFORE INSERT ON activity_related
        BEGIN SELECT RAISE(ABORT,'fixture late projection failure'); END;",
    )
    .unwrap();
    drop(db);
    let (server, url) = f.server("");
    let body = json!({"title":"atomic","request_id":id,"blocked_by":[a]});
    let r = http()
        .post(format!("{url}/v1/issues"))
        .bearer_auth(USER)
        .json(&body)
        .send()
        .unwrap();
    assert_eq!(r.status(), 500);
    routing(&url, &["B", "C", "D", "A"]);
    // Whichever writer won, complete the open end of that graph.
    // The other candidate may now be blocked and cannot take a routed action.
    let root = [&b, &d]
        .into_iter()
        .find(|issue| cli(&url, &["show", issue])["blockers"] == json!([]))
        .expect("the winning graph must have a root");
    let old_actor = actor_observation(&url, root);
    let old = cli(&url, &["show", root]);
    let stable = issue_activity(&url, root, 0);
    let failed_completion = actor_complete(&url, root, &old_actor);
    assert_eq!(failed_completion.status(), 500);
    assert_eq!(cli(&url, &["show", root]), old);
    assert_eq!(issue_activity(&url, root, 0), stable);
    drop(server);
    let db = Connection::open(&f.db).unwrap();
    let after = totals(&db);
    assert_eq!(
        (after.0, after.1, after.2, after.4),
        (before.0, before.1, before.2, before.4)
    );
    let route_entries = db
        .query_row(
            "SELECT count(*) FROM activity WHERE kind='route_entered'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(after.3 - before.3, route_entries);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM activity WHERE kind='issue_transitioned'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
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
fn live_claim_edits_declared_endpoints_and_keeps_activity_scoped() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    routing(&url, &[]);
    let source = new_issue(&url, "claimed issue");
    let agent = Agent::start(&url);
    let claim = agent.claim(&url, &source);
    let peer = new_issue(&url, "peer");
    let other = new_issue(&url, "other peer");
    let endpoints = (source.as_str(), peer.as_str());
    let edit = |method, dependent: &str, prerequisite: &str| {
        agent.edit(&url, method, (dependent, prerequisite))
    };
    assert_eq!(
        agent.relation(&url, Method::DELETE, endpoints, agent.id(), Uuid::new_v4()),
        403
    );
    assert_eq!(
        agent.relation(
            &url,
            Method::DELETE,
            endpoints,
            &Uuid::new_v4().to_string(),
            agent.execution
        ),
        403
    );
    assert_eq!(
        http()
            .delete(format!("{url}/v1/issues/{source}/blockers/{peer}"))
            .bearer_auth(agent.key())
            .query(&[
                ("run_id", agent.id()),
                ("execution_id", &agent.execution.to_string()),
                ("claim_id", claim.as_str()),
            ])
            .send()
            .unwrap()
            .status(),
        422
    );
    assert_eq!(edit(Method::DELETE, &peer, &other), 403);
    assert_eq!(set(&url, Method::PUT, &source, &peer, agent.key()), 403);
    assert_eq!(
        http()
            .put(format!("{url}/v1/issues/{source}/blockers/{peer}"))
            .query(&[("run_id", agent.id())])
            .bearer_auth(USER)
            .send()
            .unwrap()
            .status(),
        422
    );
    let alias = cli(
        &url,
        &["create", "--title", "alias", "--duplicate-of", &source],
    );
    assert_eq!(
        edit(Method::PUT, alias["issue_id"].as_str().unwrap(), &peer),
        403
    );

    let child: Value = quarantine::post(
        &quarantine::proposal_path(&url, agent.id()),
        agent.key(),
        json!({"execution_id":agent.execution,"request_id":Uuid::new_v4(),"title":"child"}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    let child = child["issue_id"].as_str().unwrap();
    // The proposal does not give this claim authority over unrelated endpoints.
    assert_eq!(edit(Method::PUT, child, &other), 403);

    let assert_pair = |primary: &str, related: &str, primary_actor: &str, related_actor: &str| {
        let event = |issue: &str| {
            issue_activity(&url, issue, 0)
                .into_iter()
                .rev()
                .find(|event| event["kind"] == "blocking_relations_added")
                .unwrap()
        };
        let a = event(primary);
        let b = event(related);
        assert_eq!(a["sequence"], b["sequence"]);
        for (event, issue, actor) in [(&a, primary, primary_actor), (&b, related, related_actor)] {
            assert_eq!(event["issue_id"], issue);
            assert_eq!(event["actor"], actor);
            assert_eq!(
                event["issue_version"],
                cli(&url, &["show", issue])["version"]
            );
            assert_eq!(
                event["run_id"],
                if actor == agent.id() {
                    json!(agent.id())
                } else {
                    Value::Null
                }
            );
        }
    };
    assert_eq!(edit(Method::PUT, &source, &peer), 204);
    assert_pair(&source, &peer, agent.id(), "run");
    let blocked = cli(&url, &["show", &source]);
    let history = issue_activity(&url, &source, 0);
    assert_eq!(blocked["status"], "claimed");
    assert_eq!(blocked["blockers"][0]["issue_id"], peer);
    assert_eq!(edit(Method::PUT, &source, &peer), 204);
    assert_eq!(edit(Method::PUT, &peer, &source), 422);
    assert_eq!(cli(&url, &["show", &source]), blocked);
    assert_eq!(issue_activity(&url, &source, 0), history);

    assert_eq!(edit(Method::DELETE, &source, &peer), 204);
    assert_eq!(cli(&url, &["show", &source])["blockers"], json!([]));
    let history = issue_activity(&url, &source, 0);
    assert_eq!(edit(Method::DELETE, &source, &peer), 204);
    assert_eq!(issue_activity(&url, &source, 0), history);
    assert_eq!(edit(Method::PUT, &peer, &source), 204);
    assert_pair(&peer, &source, "run", agent.id());

    let base = cli(&url, &["show", &source])["version"].clone();
    agent.action(&url, &claim, "complete", &base);
    assert_eq!(edit(Method::PUT, &peer, &source), 403);
    assert_eq!(cli(&url, &["show", &peer])["blockers"][0]["complete"], true);
    assert_eq!(agent.finish(&url, 0)["outcome"], "progress");
    assert_eq!(edit(Method::DELETE, &peer, &source), 403);
    quarantine::stop(&url, agent.id(), &Uuid::new_v4().to_string());
    assert_eq!(agent.history(&url)["stop_pending"], true);
    assert_no_available_work(&url);
    agent.stop(&url);
    let next = Agent::start(&url);
    assert_ne!(next.id(), agent.id());
    next.claim(&url, &peer);
}

#[test]
fn late_relation_projection_failure_rolls_back_claim_edit() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    routing(&url, &[]);
    let source = new_issue(&url, "author");
    let peer = new_issue(&url, "adjacent");
    let agent = Agent::start(&url);
    agent.claim(&url, &source);
    agent.candidate(&url, &peer);
    let view = |url: &str, issue: &str| (cli(url, &["show", issue]), issue_activity(url, issue, 0));
    let source_before = view(&url, &source);
    let peer_before = view(&url, &peer);
    super::activity::stop_activity_server(server);
    let db = Connection::open(&f.db).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_related BEFORE INSERT ON activity_related
         BEGIN SELECT RAISE(ABORT,'fixture late projection failure'); END;",
    )
    .unwrap();
    drop(db);
    let (_server, url) = f.server("");
    let _work = declarations::availability_stream(&url, WAIT);
    quarantine::post(
        &format!("{url}/v1/runs/{}/ownership", agent.id()),
        RUNNER,
        json!({"execution_id":agent.execution,"observation":"live"}),
    )
    .error_for_status()
    .unwrap();
    assert_eq!(agent.edit(&url, Method::PUT, (&source, &peer)), 500);
    assert_eq!(view(&url, &source), source_before);
    assert_eq!(view(&url, &peer), peer_before);
}

#[test]

fn blocker_cli_derives_live_claims_in_both_directions_and_replays_safely() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    routing(&url, &[]);
    let issue = new_issue(&url, "primary claim");
    let sibling = new_issue(&url, "sibling claim");
    let blocker = new_issue(&url, "unclaimed blocker");
    let outsider = new_issue(&url, "unclaimed outsider");
    let agent = Agent::start(&url);
    let claim = agent.claim(&url, &issue);
    let sibling_claim = agent.claim(&url, &sibling);
    let execution = agent.execution.to_string();

    let invoke = |key, verb, prerequisite, dependent, extra: &[&str]| {
        let mut cmd = command();
        cmd.env("SHUNT_API_KEY", key)
            .env("SHUNT_SERVER", &url)
            .args(["issue", verb, prerequisite, dependent])
            .args(extra);
        if key == agent.key() {
            cmd.env("SHUNT_AGENT_RUN", agent.id())
                .env("SHUNT_AGENT_EXECUTION", &execution);
        }
        cmd.output().unwrap()
    };
    let check_ok = |output: std::process::Output| {
        assert!(
            output.status.success() && output.stdout.is_empty(),
            "{output:?}"
        );
    };
    let edit = |verb, prerequisite, dependent| {
        check_ok(invoke(agent.key(), verb, prerequisite, dependent, &[]));
    };
    let unauthorized = |output: std::process::Output| {
        assert!(
            !output.status.success() && output.stdout.is_empty(),
            "{output:?}"
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("HTTP 403"),
            "{output:?}"
        );
    };
    for verb in ["block", "unblock"] {
        for flag in ["--run-id", "--execution-id", "--claim-id"] {
            let output = invoke(agent.key(), verb, "3", "1", &[flag, agent.id()]);
            assert_eq!(output.status.code(), Some(2));
            assert!(String::from_utf8_lossy(&output.stderr).contains("unexpected argument"));
        }
        unauthorized(invoke(agent.key(), verb, &blocker, &outsider, &[]));
    }

    let before = issue_activity(&url, &issue, 0);
    for (blocker, dependent) in [("other/3", "1"), ("3", "other/1")] {
        let output = invoke(agent.key(), "block", blocker, dependent, &[]);
        assert!(!output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("HTTP 404"));
    }
    assert_eq!(issue_activity(&url, &issue, 0), before);

    // Only the dependent is claimed: equivalent UUID and number retries create no events.
    edit("block", "3", "default/1");
    edit("block", &blocker, &issue);
    edit("unblock", "default/3", "1");
    edit("unblock", &blocker, &issue);
    assert_eq!(cli(&url, &["show", &issue])["blockers"], json!([]));

    // Only the prerequisite is claimed.
    edit("block", "1", "3");
    edit("unblock", "default/1", "default/3");

    // Both are claimed: the dependent's claim supplies stable attribution.
    edit("block", &sibling, &issue);
    edit("unblock", &sibling, &issue);
    edit("block", &sibling, &issue);
    let revoke = |issue, claim| {
        check_ok(invoke(USER, "revoke", issue, "--claim", &[claim]));
    };
    revoke(&issue, &claim);
    edit("unblock", &sibling, &issue);
    revoke(&sibling, &sibling_claim);
    let before = issue_activity(&url, &issue, 0);
    for verb in ["block", "unblock"] {
        unauthorized(invoke(agent.key(), verb, &sibling, &issue, &[]));
    }
    assert_eq!(issue_activity(&url, &issue, 0), before);
    assert_eq!(cli(&url, &["show", &issue])["blockers"], json!([]));

    // Owner edits still need no claim.
    check_ok(invoke(USER, "block", "3", "1", &[]));
    assert_eq!(
        cli(&url, &["show", &issue])["blockers"][0]["issue_id"],
        blocker
    );
    check_ok(invoke(USER, "unblock", "3", "1", &[]));
    assert_eq!(cli(&url, &["show", &issue])["blockers"], json!([]));
    // Read final unredacted attribution after the server releases its exclusive DB lock.
    super::activity::stop_activity_server(server);
    let db =
        Connection::open_with_flags(&f.db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let attribution = |dependent: &str| -> Vec<(String, Option<String>)> {
        db.prepare(
            "SELECT kind,claim_id FROM activity WHERE issue_id=?1
              AND kind IN ('blocking_relations_added','blocking_relations_removed') ORDER BY sequence",
        )
        .unwrap()
        .query_map([dependent], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    };

    let expected = |claim: &str| {
        vec![
            ("blocking_relations_added".into(), Some(claim.to_owned())),
            ("blocking_relations_removed".into(), Some(claim.to_owned())),
        ]
    };

    assert!(attribution(&outsider).is_empty());
    assert_eq!(attribution(&blocker), expected(&claim));
    assert_eq!(
        attribution(&issue),
        [
            expected(&claim),
            expected(&claim),
            vec![
                ("blocking_relations_added".into(), Some(claim.clone())),
                ("blocking_relations_removed".into(), Some(sibling_claim)),
                ("blocking_relations_added".into(), None),
                ("blocking_relations_removed".into(), None),
            ],
        ]
        .concat()
    );
}
