use super::declarations::register;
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

const ACTOR: &str =
    "package shunt.routing\ndestination := {\"kind\":\"external_actor\",\"actor\":\"tracer\"}";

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

fn named_inspect(named: &deployment::NamedInstance, issue: &str) -> Value {
    http()
        .get(format!(
            "{}/v1/projects/default/issues/{issue}/workflow",
            named.url
        ))
        .bearer_auth(&named.owner)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap()
}

fn named_actor_write(
    named: &deployment::NamedInstance,
    issue: &str,
    action: &str,
    key: &str,
    observation: &Value,
    mut body: Value,
) -> Response {
    body["workflow_revision"] = observation["workflow_revision"].clone();
    post(
        &format!(
            "{}/v1/integration/projects/default/issues/{issue}/transition/{action}",
            named.url
        ),
        key,
        body,
    )
}

#[test]
fn terminal_transition_invalidates_old_availability_and_leaves_slot_free() {
    let root = TempDir::new().unwrap();
    let (server, named) = deployment::NamedInstance::start(root.path(), "work");
    let origin = &named.origin;
    let integration = activation::named_actor(&named, root.path());
    named.configure_fixed_runner();
    let issue = blockers::named_new_issue(&named, "switch to actor");
    let mut stream = named.availability(RUNNER, WAIT);
    let available = frame(&mut stream);
    named.set_policy(2, ACTOR);
    let view = activation::named_observation(&named, &integration, &issue);
    assert_eq!(view["available_actions"], json!(["complete"]));
    let base = view["version"].as_i64().unwrap();
    let done: Value = named_actor_write(
        &named,
        &issue,
        "complete",
        integration.as_str(),
        &view,
        json!({"base_version":base}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    assert_eq!(done["state_entry_version"], base + 1);
    assert_eq!(done["workflow_state"], WorkflowStateId::DONE.as_str());
    assert_eq!(register(origin, Uuid::new_v4(), &available).status(), 409);
    assert_eq!(
        named_actor_write(
            &named,
            &issue,
            "complete",
            integration.as_str(),
            &view,
            json!({"base_version":base})
        )
        .status(),
        403
    );
    drop(stream);
    super::activity::stop_activity_server(server);

    let (server, named) = named.reopen_on_same_origin();
    let origin = &named.origin;
    assert_eq!(
        named_inspect(&named, &issue)["workflow_state"],
        WorkflowStateId::DONE.as_str()
    );
    named.set_policy(
        3,
        "package shunt.routing\ndestination := {\"kind\":\"agent\",\"pairs\":[{\"model\":\"local-command\",\"effort\":\"fixed\"}]}",
    );
    let next = blockers::named_new_issue(&named, "next issue");
    let (stream, registered) = named.launch_default_agent();
    let agent = Agent::registered(&registered);
    assert_eq!(agent.start(origin).status(), 204);
    let queue: Vec<Value> = agent
        .queue(origin, &agent.key)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0]["issue"], next);
    assert!(named.issue(&["show", &issue])["claim"].is_null());
    assert_eq!(named.issue(&["show", &issue])["strikes"], 0);
    drop(stream);
    super::activity::stop_activity_server(server);
    let db = Connection::open(named.database()).unwrap();
    let count: i64 = db.query_row(
        "SELECT count(*) FROM activity WHERE issue_id=? AND kind='issue_transitioned' AND actor='external:tracer' AND run_id IS NULL",
        [&issue], |row| row.get(0)).unwrap();
    assert_eq!(count, 1);
    let bytes = fs::read(named.database()).unwrap();
    for secret in [integration.as_str(), &agent.key] {
        assert!(!bytes.windows(secret.len()).any(|w| w == secret.as_bytes()));
    }
}

#[test]
fn admitted_commands_keep_process_result_and_only_the_authoring_claim_makes_progress() {
    for agent_wins in [true, false] {
        let root = TempDir::new().unwrap();
        let (server, named) = deployment::NamedInstance::start(root.path(), "work");
        let origin = &named.origin;
        let integration = activation::named_actor(&named, root.path());
        let url = &named.url;
        named.configure_fixed_runner();
        let issue = blockers::named_new_issue(&named, "process outcome");
        let (stream, registered) = named.launch_default_agent();
        let agent = Agent::registered(&registered);
        let marker = root.path().join("started");
        let release = root.path().join("release");
        let code = if agent_wins { 7 } else { 0 };
        let shell = format!(
            r#"cat >/dev/null; touch "$1"; for i in $(seq 1 300); do
            if test -e "$2"; then exit {code}; fi; sleep .05; done; exit 98"#
        );
        let mut executor =
            blockers::run_executor(origin, &registered, &shell, &[&marker, &release]);
        let agent = Agent {
            execution: Uuid::parse_str(&executor.execution_id()).unwrap(),
            ..agent
        };
        wait_until(|| marker.exists());
        let (claim, version) = picked(origin, &agent, &issue);
        let claimed = named_inspect(&named, &issue);
        assert!(claimed["route_decision"].is_null());
        assert_eq!(claimed["available_actions"], json!([]));
        assert_eq!(
            named_actor_write(
                &named,
                &issue,
                "complete",
                integration.as_str(),
                &claimed,
                json!({"base_version":version})
            )
            .status(),
            403
        );
        if agent_wins {
            let receipt: Value = agent
                .action(
                    origin,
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
                        origin,
                        &claim,
                        "complete",
                        version + 1,
                        shunt::workflow::WORKFLOW_REVISION
                    )
                    .status(),
                409
            );
        } else {
            assert_eq!(
                revoke(url, &issue, &claim, named.owner.as_str()).status(),
                204
            );
            named.set_policy(2, ACTOR);
            let view = activation::named_observation(&named, &integration, &issue);
            named_actor_write(
                &named,
                &issue,
                "complete",
                integration.as_str(),
                &view,
                json!({"base_version":view["version"]}),
            )
            .error_for_status()
            .unwrap();
            assert_eq!(
                agent
                    .action(
                        origin,
                        &claim,
                        "complete",
                        version,
                        shunt::workflow::WORKFLOW_REVISION
                    )
                    .status(),
                409
            );
        }
        let running = named.issue(&["show", &issue]);
        assert_eq!(running["workflow_state"], WorkflowStateId::DONE.as_str());
        assert!(running["claim"].is_null());
        assert_eq!(named.history(&agent.id)["stop_pending"], true);
        assert_eq!(
            post(
                &format!("{url}/v1/agents/{}/issues/{issue}/handoff", agent.id),
                &agent.key,
                json!({"execution_id":agent.execution,"base_version":running["version"]}),
            )
            .status(),
            403
        );
        assert_eq!(named.issue(&["show", &issue]), running);
        fs::write(release, "").unwrap();
        assert!(executor.wait_for_exit().success());
        agent.stop(origin, Uuid::new_v4());
        assert_eq!(named.history(&agent.id)["stop_pending"], true);
        agent.stop(origin, agent.execution);
        let settled = named.history(&agent.id);
        assert_eq!(
            settled["settlement"]["outcome"],
            if agent_wins { "progress" } else { "completed" }
        );
        assert_eq!(settled["settlement"]["process"]["code"], code);
        assert_eq!(named.issue(&["show", &issue])["strikes"], 0);
        assert_eq!(
            agent
                .action(
                    origin,
                    &claim,
                    "complete",
                    version,
                    shunt::workflow::WORKFLOW_REVISION
                )
                .status(),
            403
        );
        drop(stream);
        super::activity::stop_activity_server(server);
        let db = Connection::open(named.database()).unwrap();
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
        let (_server, named) = named.reopen_on_same_origin();
        let origin = &named.origin;
        assert_eq!(named.history(&agent.id), settled);
        assert_eq!(
            agent.finish(
                origin,
                &json!({"process":settled["settlement"]["process"],"usage":null,"log_status":"complete"})
            ),
            settled["settlement"]
        );
    }
}

#[test]
fn simultaneous_claim_action_and_stale_actor_write_commit_one_entry() {
    let root = TempDir::new().unwrap();
    let (server, named) = deployment::NamedInstance::start(root.path(), "work");
    let origin = &named.origin;
    let integration = activation::named_actor(&named, root.path());
    named.configure_fixed_runner();
    named.set_policy(2, ACTOR);
    let issue = blockers::named_new_issue(&named, "concurrent stale actor");
    let old = activation::named_observation(&named, &integration, &issue);
    named.set_policy(
        3,
        "package shunt.routing\ndestination := {\"kind\":\"agent\",\"pairs\":[{\"model\":\"local-command\",\"effort\":\"fixed\"}]}",
    );
    let (stream, registered) = named.launch_default_agent();
    let agent = Agent::registered(&registered);
    assert_eq!(agent.start(origin).status(), 204);
    let (claim, version) = picked(origin, &agent, &issue);
    let barrier = std::sync::Barrier::new(2);
    let outcomes = thread::scope(|scope| {
        let run = scope.spawn(|| {
            barrier.wait();
            agent
                .action(
                    origin,
                    &claim,
                    "complete",
                    version,
                    shunt::workflow::WORKFLOW_REVISION,
                )
                .status()
                .as_u16()
        });
        barrier.wait();
        let actor = named_actor_write(
            &named,
            &issue,
            "complete",
            integration.as_str(),
            &old,
            json!({"base_version":version}),
        )
        .status()
        .as_u16();
        (run.join().unwrap(), actor)
    });
    assert_eq!(outcomes, (200, 403));
    let done = named_inspect(&named, &issue);
    assert_eq!(done["version"], version + 1);
    assert_eq!(done["state_entry_version"], version + 1);
    drop(stream);
    super::activity::stop_activity_server(server);
    let db = Connection::open(named.database()).unwrap();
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
    let root = TempDir::new().unwrap();
    let (server, named) = deployment::NamedInstance::start(root.path(), "work");
    let origin = &named.origin;
    let integration = activation::named_actor(&named, root.path());
    named.configure_fixed_runner();
    named.set_policy(2, ACTOR);
    let done = blockers::named_new_issue(&named, "complete before pickup");
    let view = activation::named_observation(&named, &integration, &done);
    named_actor_write(
        &named,
        &done,
        "complete",
        integration.as_str(),
        &view,
        json!({"base_version":view["version"]}),
    )
    .error_for_status()
    .unwrap();
    named.set_policy(
        3,
        "package shunt.routing\ndestination := {\"kind\":\"agent\",\"pairs\":[{\"model\":\"local-command\",\"effort\":\"fixed\"}]}",
    );
    let repo = root.path().join("repository");
    fixture_repository(&repo);
    named.declare_repo(&repo, "main", "repository");
    let waiting = blockers::named_new_issue(&named, "next");
    let (stream, registered) = named.launch_default_agent();
    let agent = Agent::registered(&registered);
    assert_eq!(agent.start(origin).status(), 204);
    picked(origin, &agent, &waiting);
    let view = named.issue(&["show", &done]);
    assert_eq!(view["workflow_state"], WorkflowStateId::DONE.as_str());
    assert!(view["claim"].is_null());
    drop(stream);
    super::activity::stop_activity_server(server);
    fs::rename(&repo, root.path().join("missing-repo")).unwrap();
    let (_server, named) = named.reopen_on_same_origin();
    assert_eq!(named.issue(&["show", &done]), view);
}
