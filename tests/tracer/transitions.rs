use super::declarations::{
    agent_history, availability_stream, install_agent_policy, install_routing_policy,
    launch_fixture, register,
};
use super::*;
use reqwest::blocking::Response;
use shunt::workflow::WorkflowStateId;

pub(super) fn post(path: &str, key: &str, body: Value) -> Response {
    http()
        .post(path)
        .bearer_auth(key)
        .json(&body)
        .send()
        .unwrap()
}

pub(super) fn inspect(url: &str, issue: &str) -> Value {
    inspect_as(url, issue, EXTERNAL)
}

fn inspect_as(url: &str, issue: &str, key: &str) -> Value {
    http()
        .get(format!("{url}/v1/issues/{issue}/workflow"))
        .bearer_auth(key)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap()
}

pub(super) fn observed(url: &str, issue: &str) -> Value {
    observed_as(url, issue, EXTERNAL)
}

pub(super) fn observed_as(url: &str, issue: &str, key: &str) -> Value {
    let mut view = Value::Null;
    wait_until(|| {
        view = inspect_as(url, issue, key);
        view["route_decision"].is_string()
    });
    view
}

pub(super) fn actor_write(
    url: &str,
    issue: &str,
    action: &str,
    key: &str,
    observation: &Value,
    mut body: Value,
) -> Response {
    body["workflow_revision"] = observation["workflow_revision"].clone();
    post(
        &format!("{url}/v1/integration/issues/{issue}/transition/{action}"),
        key,
        body,
    )
}

fn replace(url: &str, revision: i32, source: &str) {
    http()
        .put(format!("{url}/v1/policy"))
        .bearer_auth(USER)
        .json(&json!({"base_revision":revision,"source":source}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
}

const ACTOR: &str =
    "package shunt.routing\ndestination := {\"kind\":\"external_actor\",\"actor\":\"tracer\"}";

fn create(url: &str, task: &str) -> String {
    cli(url, &["create", "--task", task])["issue_id"]
        .as_str()
        .unwrap()
        .into()
}

pub(super) struct Agent {
    pub id: String,
    pub key: String,
    pub execution: Uuid,
}
impl Agent {
    pub fn registered(registration: &Value) -> Self {
        Self {
            id: registration["run_id"].as_str().unwrap().into(),
            key: registration["run_key"].as_str().unwrap().into(),
            execution: Uuid::new_v4(),
        }
    }
    pub fn path(&self, url: &str, operation: &str) -> String {
        format!("{url}/v1/runs/{}/{operation}", self.id)
    }
    pub fn start(&self, url: &str) -> Response {
        post(
            &self.path(url, "start"),
            &self.key,
            json!({"execution_id":self.execution}),
        )
    }
    pub fn queue(&self, url: &str, key: &str) -> Response {
        http()
            .get(format!("{url}/v1/agents/{}/queue", self.id))
            .bearer_auth(key)
            .query(&[("execution_id", self.execution)])
            .send()
            .unwrap()
    }
    pub fn claim(&self, url: &str, candidate: &Value) -> String {
        post(
            &format!("{url}/v1/agents/{}/claims", self.id),
            &self.key,
            json!({"execution_id":self.execution,"request":Uuid::new_v4(),"candidate":candidate}),
        )
        .error_for_status()
        .unwrap()
        .json()
        .unwrap()
    }
    pub fn action(
        &self,
        url: &str,
        claim: &str,
        action: &str,
        version: i64,
        workflow_revision: u32,
    ) -> Response {
        post(
            &self.action_path(url, claim),
            &self.key,
            json!({"execution_id":self.execution,"action":action,"body":{"base_version":version,"workflow_revision":workflow_revision}}),
        )
    }
    fn action_path(&self, url: &str, claim: &str) -> String {
        format!("{url}/v1/agents/{}/claims/{claim}/action", self.id)
    }
    pub fn finish(&self, url: &str, report: &Value) -> Value {
        post(
            &self.path(url, "finish"),
            &self.key,
            json!({"execution_id":self.execution,"report":report}),
        )
        .error_for_status()
        .unwrap()
        .json()
        .unwrap()
    }
    pub fn stop(&self, url: &str, execution: Uuid) {
        post(
            &self.path(url, "ownership"),
            RUNNER,
            json!({"execution_id":execution,"observation":"stopped"}),
        )
        .error_for_status()
        .unwrap();
    }
}

fn picked(url: &str, agent: &Agent, issue: &str) -> (String, i64) {
    let queue: Vec<Value> = agent
        .queue(url, &agent.key)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let candidate = queue.iter().find(|item| item["issue"] == issue).unwrap();
    (
        agent.claim(url, candidate),
        candidate["version"].as_i64().unwrap(),
    )
}

pub(super) fn revoke(url: &str, issue: &str, claim: &str, key: &str) -> Response {
    post(
        &format!("{url}/v1/issues/{issue}/claims/{claim}/revoke"),
        key,
        Value::Null,
    )
}

#[test]
fn terminal_owner_response_omits_actions_for_the_routed_actor() {
    let fixture = Fixture::new();
    let definition = fixture.root.path().join("workflow.json");
    fs::write(
        &definition,
        r#"{
    "id": "00000000-0000-0000-0000-000000000061",
    "name": "Fixture graph",
    "description": null,
    "revision": 13,
    "initial_state_id": "00000000-0000-0000-0000-000000000064",
    "states": [
      {"id":"00000000-0000-0000-0000-000000000064","name":"Build","position":0,"category":"active"},
      {"id":"00000000-0000-0000-0000-000000000066","name":"Done","position":1,"category":"terminal"}
    ],
    "transitions": [
      {"id":"00000000-0000-0000-0000-00000000006e", "action":"complete",
     "source_state_id":"00000000-0000-0000-0000-000000000064", "destination_state_id":"00000000-0000-0000-0000-000000000066",
     "actors":[{"kind":"external","name":"tracer"}], "requirements":[]},
      {"id":"00000000-0000-0000-0000-00000000006f", "action":"reopen",
     "source_state_id":"00000000-0000-0000-0000-000000000066", "destination_state_id":"00000000-0000-0000-0000-000000000064",
     "actors":[{"kind":"user"}], "requirements":[]}
    ]
  }"#,
    )
    .unwrap();
    let (_server, url) = fixture.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    install_routing_policy(&url, ACTOR);
    let created = cli(
        &url,
        &[
            "create",
            "--task",
            "routed work",
            "--workflow-revision",
            "13",
        ],
    );
    let issue = created["issue_id"].as_str().unwrap();
    let active = observed(&url, issue);
    assert_eq!(active["available_actions"], json!(["complete"]));
    let terminal: Value = actor_write(
        &url,
        issue,
        "complete",
        EXTERNAL,
        &active,
        json!({"base_version":active["version"]}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    assert_eq!(
        terminal["workflow_state"],
        "00000000-0000-0000-0000-000000000066"
    );
    assert!(inspect(&url, issue)["route_decision"].is_null());

    let reopened: Value = post(
        &format!("{url}/v1/issues/{issue}/workflow/reopen"),
        USER,
        json!({"base_version":terminal["version"],
               "workflow_revision":terminal["workflow_revision"]}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    assert_eq!(
        reopened["workflow_state"],
        "00000000-0000-0000-0000-000000000064"
    );
    assert_eq!(reopened["available_actions"], json!([]));
    let routed = observed(&url, issue);
    assert_eq!(routed["version"], reopened["version"]);
    assert_eq!(routed["available_actions"], json!(["complete"]));
}

#[test]
fn terminal_transition_invalidates_old_availability_and_leaves_slot_free() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    install_agent_policy(&url);
    let issue = create(&url, "switch to actor");
    let mut stream = availability_stream(&url, WAIT);
    let available = frame(&mut stream);
    replace(&url, 2, ACTOR);
    let view = observed(&url, &issue);
    assert_eq!(view["available_actions"], json!(["complete"]));
    let base = view["version"].as_i64().unwrap();
    let done: Value = actor_write(
        &url,
        &issue,
        "complete",
        EXTERNAL,
        &view,
        json!({"base_version":base}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    assert_eq!(done["state_entry_version"], base + 1);
    assert_eq!(done["workflow_state"], WorkflowStateId::DONE.as_str());
    assert_eq!(register(&url, Uuid::new_v4(), &available).status(), 409);
    assert_eq!(
        actor_write(
            &url,
            &issue,
            "complete",
            EXTERNAL,
            &view,
            json!({"base_version":base})
        )
        .status(),
        409
    );
    drop(stream);
    drop(server);

    let (server, url) = f.server("");
    assert_eq!(
        inspect(&url, &issue)["workflow_state"],
        WorkflowStateId::DONE.as_str()
    );
    replace(
        &url,
        3,
        "package shunt.routing\ndestination := {\"kind\":\"agent\"}",
    );
    let next = create(&url, "next issue");
    let (stream, registered) = launch_fixture(&url);
    let agent = Agent::registered(&registered);
    assert_eq!(agent.start(&url).status(), 204);
    let queue: Vec<Value> = agent
        .queue(&url, &agent.key)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0]["issue"], next);
    assert!(cli(&url, &["show", &issue])["claim"].is_null());
    assert_eq!(cli(&url, &["show", &issue])["strikes"], 0);
    drop(stream);
    drop(server);
    let db = Connection::open(&f.db).unwrap();
    let count: i64 = db.query_row(
        "SELECT count(*) FROM activity WHERE issue_id=? AND kind='issue_transitioned' AND actor='external:tracer' AND run_id IS NULL",
        [&issue], |row| row.get(0)).unwrap();
    assert_eq!(count, 1);
    let bytes = fs::read(&f.db).unwrap();
    for secret in [EXTERNAL, &agent.key] {
        assert!(!bytes.windows(secret.len()).any(|w| w == secret.as_bytes()));
    }
}

#[test]
fn admitted_commands_keep_process_result_and_only_the_authoring_claim_makes_progress() {
    for agent_wins in [true, false] {
        let f = Fixture::new();
        let (server, url) = f.server("");
        install_agent_policy(&url);
        let issue = create(&url, "process outcome");
        let (stream, registered) = launch_fixture(&url);
        let agent = Agent::registered(&registered);
        let marker = f.root.path().join("started");
        let release = f.root.path().join("release");
        let code = if agent_wins { 7 } else { 0 };
        let shell = format!(
            r#"cat >/dev/null; touch "$1"; for i in $(seq 1 300); do
            if test -e "$2"; then exit {code}; fi; sleep .05; done; exit 98"#
        );
        let mut executor = blockers::run_executor(&url, &registered, &shell, &[&marker, &release]);
        let agent = Agent {
            execution: Uuid::parse_str(&executor.execution_id()).unwrap(),
            ..agent
        };
        wait_until(|| marker.exists());
        let (claim, version) = picked(&url, &agent, &issue);
        let claimed = inspect(&url, &issue);
        assert!(claimed["route_decision"].is_null());
        assert_eq!(claimed["available_actions"], json!([]));
        assert_eq!(
            actor_write(
                &url,
                &issue,
                "complete",
                EXTERNAL,
                &claimed,
                json!({"base_version":version})
            )
            .status(),
            409
        );
        if agent_wins {
            let receipt: Value = agent
                .action(
                    &url,
                    &claim,
                    "complete",
                    version,
                    shunt::workflow::WORKFLOW_REVISION,
                )
                .error_for_status()
                .unwrap()
                .json()
                .unwrap();
            assert_eq!(receipt["state"], WorkflowStateId::DONE.as_str());
            assert_eq!(
                agent
                    .action(
                        &url,
                        &claim,
                        "complete",
                        version + 1,
                        shunt::workflow::WORKFLOW_REVISION
                    )
                    .status(),
                409
            );
        } else {
            assert_eq!(revoke(&url, &issue, &claim, USER).status(), 204);
            replace(&url, 2, ACTOR);
            let view = observed(&url, &issue);
            actor_write(
                &url,
                &issue,
                "complete",
                EXTERNAL,
                &view,
                json!({"base_version":view["version"]}),
            )
            .error_for_status()
            .unwrap();
            assert_eq!(
                agent
                    .action(
                        &url,
                        &claim,
                        "complete",
                        version,
                        shunt::workflow::WORKFLOW_REVISION
                    )
                    .status(),
                409
            );
        }
        let running = cli(&url, &["show", &issue]);
        assert_eq!(running["workflow_state"], WorkflowStateId::DONE.as_str());
        assert!(running["claim"].is_null());
        assert_eq!(agent_history(&url, &agent.id)["stop_pending"], true);
        for (path, body) in [
            (
                super::quarantine::proposal_path(&url, &agent.id, &issue),
                json!({"execution_id":agent.execution,"request_id":Uuid::new_v4(),"task":"late proposal","blocks_parent":false,"parent_base_version":running["version"]}),
            ),
            (
                format!("{url}/v1/agents/{}/issues/{issue}/handoff", agent.id),
                json!({"execution_id":agent.execution,"base_version":running["version"]}),
            ),
        ] {
            assert_eq!(post(&path, &agent.key, body).status(), 403);
        }
        assert_eq!(cli(&url, &["show", &issue]), running);
        fs::write(release, "").unwrap();
        assert!(executor.wait_for_exit().success());
        agent.stop(&url, Uuid::new_v4());
        assert_eq!(agent_history(&url, &agent.id)["stop_pending"], true);
        agent.stop(&url, agent.execution);
        let settled = agent_history(&url, &agent.id);
        assert_eq!(
            settled["settlement"]["outcome"],
            if agent_wins { "progress" } else { "completed" }
        );
        assert_eq!(settled["settlement"]["process"]["code"], code);
        assert_eq!(cli(&url, &["show", &issue])["strikes"], 0);
        assert_eq!(
            agent
                .action(
                    &url,
                    &claim,
                    "complete",
                    version,
                    shunt::workflow::WORKFLOW_REVISION
                )
                .status(),
            403
        );
        drop(stream);
        drop(server);
        let db = Connection::open(&f.db).unwrap();
        let events: Vec<(String, Option<String>)> = db.prepare(
            "SELECT actor,run_id FROM activity WHERE kind='issue_transitioned' AND issue_id=? AND action='complete'
             AND workflow_revision=2 AND from_state=?2 AND from_entry_version=1 AND workflow_state=?3"
        ).unwrap().query_map([issue.as_str(), WorkflowStateId::IMPLEMENT.as_str(), WorkflowStateId::DONE.as_str()],|row| Ok((row.get(0)?,row.get(1)?))).unwrap().collect::<Result<_,_>>().unwrap();
        assert_eq!(
            events,
            if agent_wins {
                vec![(agent.id.clone(), Some(agent.id.clone()))]
            } else {
                vec![("external:tracer".into(), None)]
            }
        );
        drop(db);
        let (_server, url) = f.server("");
        assert_eq!(agent_history(&url, &agent.id), settled);
        assert_eq!(
            agent.finish(
                &url,
                &json!({"process":settled["settlement"]["process"],"usage":null})
            ),
            settled["settlement"]
        );
    }
}

#[test]
fn failed_revocation_event_preserves_live_claim_and_original_state_entry() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    install_agent_policy(&url);
    let issue = create(&url, "rollback revocation");
    let (stream, registered) = launch_fixture(&url);
    let agent = Agent::registered(&registered);
    assert_eq!(agent.start(&url).status(), 204);
    let (claim, _) = picked(&url, &agent, &issue);
    let before = cli(&url, &["show", &issue]);
    let history = agent_history(&url, &agent.id);
    drop(stream);
    drop(server);
    fail_activity(&f.db, "claim_revoked");
    let (server, url) = f.server("");
    assert_eq!(revoke(&url, &issue, &claim, USER).status(), 500);
    assert_eq!(cli(&url, &["show", &issue]), before);
    assert_eq!(agent_history(&url, &agent.id), history);
    drop(server);
    let db = Connection::open(&f.db).unwrap();
    let count: i64 = db
        .query_row(
            "SELECT count(*) FROM activity WHERE kind IN ('claim_revoked','issue_transitioned')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 0);
    db.execute_batch("DROP TRIGGER injected_failure").unwrap();
    drop(db);
    let (_server, url) = f.server("");
    assert_eq!(agent.start(&url).status(), 204);
    assert_eq!(revoke(&url, &issue, &claim, USER).status(), 204);
    assert_eq!(
        agent_history(&url, &agent.id)["claims"][0]["outcome"],
        "revoked"
    );
    assert_eq!(
        cli(&url, &["show", &issue])["state_entry_version"],
        before["state_entry_version"]
    );
}

#[test]
fn workflow_routes_enforce_credential_domains_and_reject_forged_authority() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    install_routing_policy(
        &url,
        r#"package shunt.routing
        destination := {"kind":"agent"} if input.issue.task == "agent fixture"
        destination := {"kind":"external_actor","actor":"tracer"} if input.issue.task != "agent fixture"
    "#,
    );
    let issue = create(&url, "agent fixture");
    let actor_issue = create(&url, "actor fixture");
    let observation = observed(&url, &actor_issue);
    let (_stream, registered) = launch_fixture(&url);
    let agent = Agent::registered(&registered);
    assert_eq!(agent.start(&url).status(), 204);
    let (claim, version) = picked(&url, &agent, &issue);
    let external = format!("{url}/v1/issues/{actor_issue}/workflow");
    let actor_body = json!({"base_version":observation["version"]});
    let body = json!({"execution_id":agent.execution,"action":"complete","body":{"base_version":version,"workflow_revision":shunt::workflow::WORKFLOW_REVISION}});
    let owner_view: Value = http()
        .get(&external)
        .bearer_auth(USER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(owner_view.get("route_decision"), Some(&Value::Null));
    assert_eq!(owner_view["available_actions"], json!([]));
    for wrong in [RUNNER, &agent.key] {
        assert_eq!(
            http()
                .get(&external)
                .bearer_auth(wrong)
                .send()
                .unwrap()
                .status(),
            403
        );
    }
    for wrong in [USER, RUNNER, &agent.key] {
        assert_eq!(
            actor_write(
                &url,
                &actor_issue,
                "complete",
                wrong,
                &observation,
                actor_body.clone()
            )
            .status(),
            403
        );
    }
    for wrong in [USER, RUNNER, EXTERNAL] {
        assert_eq!(agent.queue(&url, wrong).status(), 403);
        assert_eq!(
            post(&agent.action_path(&url, &claim), wrong, body.clone()).status(),
            403
        );
    }
    assert_eq!(
        post(
            &agent.action_path(&url, &Uuid::new_v4().to_string()),
            &agent.key,
            body.clone()
        )
        .status(),
        403
    );
    for path in [format!("/v1/issues/{issue}"), "/v1/runner/holds".into()] {
        assert_eq!(
            http()
                .get(format!("{url}{path}"))
                .bearer_auth(EXTERNAL)
                .send()
                .unwrap()
                .status(),
            403
        );
    }
    assert_eq!(
        post(
            &format!("{url}/v1/issues"),
            EXTERNAL,
            json!({"task":"denied","request_id":Uuid::new_v4()})
        )
        .status(),
        403
    );
    assert_eq!(
        declarations::connect_work(
            &url,
            EXTERNAL,
            &serde_json::to_value(shunt::runner_declaration::Declaration::local_command()).unwrap(),
            WAIT
        )
        .status(),
        403
    );
    assert_eq!(
        post(
            &agent.path(&url, "start"),
            EXTERNAL,
            json!({"execution_id":agent.execution})
        )
        .status(),
        403
    );
    assert_eq!(
        http()
            .get(agent.path(&url, "launch"))
            .bearer_auth(EXTERNAL)
            .query(&[("execution_id", agent.execution)])
            .send()
            .unwrap()
            .status(),
        403
    );
    let mut forged = actor_body;
    forged["run_id"] = json!(agent.id);
    assert_eq!(
        actor_write(
            &url,
            &actor_issue,
            "complete",
            EXTERNAL,
            &observation,
            forged
        )
        .status(),
        422
    );
    let mut forged = body;
    forged["body"]["issue_id"] = json!(actor_issue);
    assert_eq!(
        post(&agent.action_path(&url, &claim), &agent.key, forged).status(),
        422
    );
    assert_eq!(cli(&url, &["show", &issue])["version"], version);
}

#[test]
fn simultaneous_claim_action_and_stale_actor_write_commit_one_entry() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    install_routing_policy(&url, ACTOR);
    let issue = create(&url, "concurrent stale actor");
    let old = observed(&url, &issue);
    replace(
        &url,
        2,
        "package shunt.routing\ndestination := {\"kind\":\"agent\"}",
    );
    let (stream, registered) = launch_fixture(&url);
    let agent = Agent::registered(&registered);
    assert_eq!(agent.start(&url).status(), 204);
    let (claim, version) = picked(&url, &agent, &issue);
    let barrier = std::sync::Barrier::new(2);
    let outcomes = thread::scope(|scope| {
        let run = scope.spawn(|| {
            barrier.wait();
            agent
                .action(
                    &url,
                    &claim,
                    "complete",
                    version,
                    shunt::workflow::WORKFLOW_REVISION,
                )
                .status()
                .as_u16()
        });
        barrier.wait();
        let actor = actor_write(
            &url,
            &issue,
            "complete",
            EXTERNAL,
            &old,
            json!({"base_version":version}),
        )
        .status()
        .as_u16();
        (run.join().unwrap(), actor)
    });
    assert_eq!(outcomes, (200, 409));
    let done = inspect(&url, &issue);
    assert_eq!(done["version"], version + 1);
    assert_eq!(done["state_entry_version"], version + 1);
    drop(stream);
    drop(server);
    let db = Connection::open(&f.db).unwrap();
    let (author,run,claim_id,count): (String,String,String,i64) = db.query_row(
        "SELECT actor,run_id,claim_id,count(*) FROM activity WHERE kind='issue_transitioned' AND issue_id=?",
        [&issue],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap();
    assert_eq!(
        (author, run, claim_id, count),
        (agent.id.clone(), agent.id, claim, 1)
    );
}

#[test]
fn issue_completed_before_pickup_stays_terminal_and_is_skipped_by_agents() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    install_routing_policy(&url, ACTOR);
    let done = create(&url, "complete before pickup");
    let view = observed(&url, &done);
    actor_write(
        &url,
        &done,
        "complete",
        EXTERNAL,
        &view,
        json!({"base_version":view["version"]}),
    )
    .error_for_status()
    .unwrap();
    replace(
        &url,
        2,
        "package shunt.routing\ndestination := {\"kind\":\"agent\"}",
    );
    let waiting = create(&url, "next");
    let (stream, registered) = launch_fixture(&url);
    let agent = Agent::registered(&registered);
    assert_eq!(agent.start(&url).status(), 204);
    picked(&url, &agent, &waiting);
    let view = cli(&url, &["show", &done]);
    assert_eq!(view["workflow_state"], WorkflowStateId::DONE.as_str());
    assert!(view["claim"].is_null());
    drop(stream);
    drop(server);
    fs::rename(&f.repo, f.root.path().join("missing-repo")).unwrap();
    let (_server, url) = f.server("");
    assert_eq!(cli(&url, &["show", &done]), view);
}

#[test]
fn failed_claim_transition_cannot_earn_progress_at_finish() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    install_agent_policy(&url);
    let issue = create(&url, "failed transition");
    let (stream, registered) = launch_fixture(&url);
    let agent = Agent::registered(&registered);
    assert_eq!(agent.start(&url).status(), 204);
    let (claim, version) = picked(&url, &agent, &issue);
    drop(stream);
    drop(server);
    fail_activity(&f.db, "issue_transitioned");
    let (_server, url) = f.server("");
    assert_eq!(
        agent
            .action(
                &url,
                &claim,
                "complete",
                version,
                shunt::workflow::WORKFLOW_REVISION
            )
            .status(),
        500
    );
    let view = cli(&url, &["show", &issue]);
    assert_eq!(view["version"], version);
    assert_eq!(view["workflow_state"], WorkflowStateId::IMPLEMENT.as_str());
    assert_eq!(view["claim"]["id"], claim);
    let receipt = agent.finish(
        &url,
        &json!({"process":{"status":"exited","code":0,"checkouts":[]},"usage":null}),
    );
    assert_eq!(receipt["outcome"], "stalled");
    assert_eq!(cli(&url, &["show", &issue])["strikes"], 1);
}
