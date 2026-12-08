use super::declarations::{connect_work, declaration};
use super::deployment::NamedInstance;
use super::quarantine::{post, proposal_path};
use super::restore::stop_server;
use super::transitions::Agent;
use super::*;
use reqwest::{Method, StatusCode, blocking::Response};

const MEMBER: &str = "collaborator";

fn ok(response: Response) -> Value {
    response.error_for_status().unwrap().json().unwrap()
}

fn send(url: &str, method: Method, path: &str, key: &str, body: Value) -> Response {
    http()
        .request(method, format!("{url}{path}"))
        .bearer_auth(key)
        .json(&body)
        .send()
        .unwrap()
}

fn read(url: &str, path: &str, key: &str) -> Response {
    http()
        .get(format!("{url}{path}"))
        .bearer_auth(key)
        .send()
        .unwrap()
}

fn enroll(root: &Path, instance: &NamedInstance) -> String {
    let path = root.join("collaborator.key");
    let output = command()
        .args(["member", "key", "--key-file"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let proof: Value = serde_json::from_slice(&output.stdout).unwrap();
    let response = send(
        &instance.url,
        Method::POST,
        "/v1/members",
        &instance.owner,
        json!({"id":MEMBER,"fingerprint":proof["fingerprint"]}),
    );
    assert_eq!(ok(response)["id"], MEMBER);
    fs::read_to_string(path).unwrap().trim().to_owned()
}

fn new_project(instance: &NamedInstance, graph: &Value) {
    send(
        &instance.url,
        Method::POST,
        "/v1/projects",
        &instance.owner,
        json!({"id":"ops","name":"Operations","workflow_id":graph["id"],
            "workflow_revision":graph["revision"]}),
    )
    .error_for_status()
    .unwrap();
}

fn starter(instance: &NamedInstance) -> (String, Value) {
    let pickup = ok(read(
        &instance.url,
        "/v1/projects/default/pickup",
        &instance.owner,
    ));
    let workflow = pickup["default_workflow_id"].as_str().unwrap().to_owned();
    let graph = ok(read(
        &instance.url,
        &format!("/v1/workflows/{workflow}"),
        &instance.owner,
    ));
    (workflow, graph)
}

fn create_issue(url: &str, collection: &str, key: &str, title: &str) -> String {
    ok(post(
        &format!("{url}{collection}"),
        key,
        json!({"title":title,"request_id":Uuid::new_v4()}),
    ))["issue_id"]
        .as_str()
        .unwrap()
        .into()
}

#[test]
fn member_edits_both_projects_and_shared_graph_but_cannot_change_instance_controls() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = &instance.owner;
    let member = enroll(root.path(), &instance);
    let (workflow, mut graph) = starter(&instance);
    new_project(&instance, &graph);

    let rejected_member = send(
        url,
        Method::POST,
        "/v1/members",
        &member,
        json!({"id":"another-user","fingerprint":"a".repeat(64)}),
    );
    assert_eq!(rejected_member.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        send(
            url,
            Method::POST,
            &format!("/v1/members/{MEMBER}/revoke"),
            &member,
            Value::Null,
        )
        .status(),
        StatusCode::FORBIDDEN
    );
    let policy = ok(read(url, "/v1/policy", owner));
    assert_eq!(
        send(
            url,
            Method::PUT,
            "/v1/policy",
            &member,
            json!({"base_revision":policy["revision"],
                "source":"package shunt.routing\ndestination := {\"kind\":\"agent\",\"pairs\":[{\"model\":\"local-command\",\"effort\":\"fixed\"}]}"}),
        )
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(ok(read(url, "/v1/policy", owner)), policy);

    let mut references = Vec::new();
    for project in ["default", "ops"] {
        let collection = format!("/v1/projects/{project}/issues");
        let issue = create_issue(url, &collection, owner, "Owner created");
        let issue_path = format!("{collection}/{issue}");
        let title = format!("Member edit in {project}");
        send(
            url,
            Method::PATCH,
            &issue_path,
            &member,
            json!({"task":title,"base_version":1}),
        )
        .error_for_status()
        .unwrap();
        assert_eq!(ok(read(url, &issue_path, owner))["title"], title);
        references.push(issue_path);

        let item = Uuid::new_v4();
        let item_path = format!("/v1/projects/{project}/context/items/{item}");
        let payload = |body: &str| {
            json!({
                "scope":{"scope":"project","project_id":project},
                "name":"coordination", "position":0,
                "payload":{"kind":"prompt","body":body,"required":true}
            })
        };
        for (base, body) in [(0, "Initial handoff"), (1, "Revised handoff")] {
            let saved = ok(send(
                url,
                Method::PUT,
                &item_path,
                &member,
                json!({"base_revision":base,"item":payload(body)}),
            ));
            assert_eq!(saved["revision"], base + 1);
        }
        let context = ok(read(url, &item_path, owner));
        let revised = payload("Revised handoff");
        assert_eq!(context["revision"], 2);
        for key in ["name", "scope", "payload"] {
            assert_eq!(context[key], revised[key]);
        }
    }

    graph["description"] = json!("Shared edit by a member");
    let updated = ok(send(
        url,
        Method::PUT,
        &format!("/v1/workflows/{workflow}"),
        &member,
        graph.clone(),
    ));
    assert_eq!(updated["description"], graph["description"]);
    assert_ne!(updated["revision"], graph["revision"]);
    for path in &references {
        assert_eq!(
            ok(read(url, path, owner))["workflow_revision"],
            updated["revision"]
        );
    }

    stop_server(server);
    let restored_path = root.path().join("restored");
    instance.restore_copy(&root.path().join("bundle"), &restored_path);
    let (_server, restored) = NamedInstance::open(restored_path, "work", instance.owner);
    let restore_url = &restored.url;
    let owner = &restored.owner;
    let hold = ok(read(restore_url, "/v1/restore", owner));
    assert!(hold["restore_id"].is_string());
    assert_eq!(
        send(
            restore_url,
            Method::POST,
            "/v1/restore",
            &member,
            json!({"restore_id":hold["restore_id"],"original_fenced":true}),
        )
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(ok(read(restore_url, "/v1/restore", owner)), hold);
    let active = send(
        restore_url,
        Method::POST,
        "/v1/restore",
        owner,
        json!({"restore_id":hold["restore_id"],"original_fenced":true}),
    );
    assert!(ok(active)["restore_id"].is_null());
}

struct ScopedFixture<'a> {
    user: &'a str,
    runner: &'a str,
    project: &'a str,
    model: &'a str,
    effort: &'a str,
}

impl ScopedFixture<'_> {
    fn launch(&self, url: &str, workflow: &str, state: &str) -> (BufReader<Response>, Agent) {
        let mut offer = declaration(1, "one-slot", &[(self.model, self.effort)]);
        offer["enabled_agents"] = json!([{"instance_id":"work","project_id":self.project,"workflow":workflow,"state":state}]);
        let mut stream = BufReader::new(
            connect_work(url, self.runner, &offer, WAIT)
                .error_for_status()
                .unwrap(),
        );
        let ready = frame(&mut stream);
        assert_eq!(ready["instance_id"], "work");
        assert_eq!(ready["project_id"], self.project);
        let registered = ok(post(
            &format!("{url}/v1/agent-launches"),
            self.runner,
            json!({"request":Uuid::new_v4(),"available":ready}),
        ));
        assert_eq!(registered["model"], self.model);
        assert_eq!(registered["effort"], self.effort);
        let agent = Agent::registered(&registered);
        assert_eq!(agent.start(url).status(), StatusCode::NO_CONTENT);
        (stream, agent)
    }

    fn history(&self, url: &str, agent: &Agent) -> Value {
        ok(read(url, &format!("/v1/agents/{}", agent.id), self.user))
    }
}

#[test]
fn two_users_claim_approved_prerequisites_with_distinct_pairs_and_private_logs() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let origin = &instance.origin;
    let owner = &instance.owner;
    let member = enroll(root.path(), &instance);
    let (workflow, graph) = starter(&instance);
    new_project(&instance, &graph);
    instance.configure_fixed_runner();
    instance.set_policy(
        2,
        r#"package shunt.routing
destination := {"kind":"agent","pairs":[{"model":"fixture-a","effort":"high"},{"model":"fixture-b","effort":"low"}]}
"#,
    );
    let member_runner = format!("sk-shn-{}", "ab".repeat(32));
    send(
        origin,
        Method::POST,
        "/v1/runners",
        &member,
        json!({"name":"collaborator runner","bearer":member_runner}),
    )
    .error_for_status()
    .unwrap();
    let users = [
        ScopedFixture {
            user: owner,
            runner: RUNNER,
            project: "default",
            model: "fixture-a",
            effort: "high",
        },
        ScopedFixture {
            user: &member,
            runner: &member_runner,
            project: "ops",
            model: "fixture-b",
            effort: "low",
        },
    ];
    let state = WorkflowStateId::IMPLEMENT.as_str();
    let mut runs = Vec::new();
    for scoped in &users {
        let pairs_path = format!("/v1/projects/{}/states/{state}/agent-pairs", scoped.project);
        let pairs = ok(read(url, &pairs_path, owner));
        send(
            url,
            Method::PUT,
            &pairs_path,
            owner,
            json!({"base_revision": pairs["revision"],"pairs":[{"model":scoped.model,"effort":scoped.effort}]}),
        )
        .error_for_status()
        .unwrap();
        let collection = format!("/v1/projects/{}/issues", scoped.project);
        let parent = create_issue(
            url,
            &collection,
            scoped.user,
            "Needs an approved prerequisite",
        );
        let (stream, agent) = scoped.launch(origin, &workflow, state);
        let child = ok(post(
            &proposal_path(origin, &agent.id),
            &agent.key,
            json!({"execution_id":agent.execution,"request_id":Uuid::new_v4(),
                "title":"Proposed prerequisite","blocks":[parent]}),
        ));
        let child = child["issue_id"].as_str().unwrap().to_owned();
        let path = format!("{collection}/{child}");
        let view = || ok(read(url, &path, scoped.user));
        let queue = || ok(agent.queue(origin, &agent.key));
        assert_eq!(view()["status"], "quarantined");
        assert!(
            !queue()
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["issue"] == child)
        );
        send(
            url,
            Method::POST,
            &format!("{path}/review"),
            scoped.user,
            json!({"base_version":1,"decision":"approve"}),
        )
        .error_for_status()
        .unwrap();
        let consent = format!("{path}/runner-consent");
        let observed = ok(read(url, &consent, scoped.user));
        assert_eq!(observed["allowed"], false, "approval is not runner consent");
        wait_until_named("prerequisite routed before consent", || {
            let issue = view();
            issue["workflow_state"] == state
                && issue["proposal"]["decision"] == "approved"
                && issue["route"]["kind"] == "agent"
                && issue["pickup_hold_reason"] == "agent_pair_unavailable"
        });
        assert!(
            !queue()
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["issue"] == child),
            "an eligible run saw an approved issue without consent"
        );
        send(
            url,
            Method::PUT,
            &consent,
            scoped.user,
            json!({"base_version":observed["version"],"allowed":true}),
        )
        .error_for_status()
        .unwrap();
        let mut candidate = None;
        wait_until_named("approved prerequisite in the admitted queue", || {
            candidate = queue()
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["issue"] == child)
                .cloned();
            candidate.is_some()
        });
        let candidate = candidate.unwrap();
        assert!(
            !queue()
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["issue"] == parent)
        );
        let claim = agent.claim(origin, &candidate);
        let text = format!("private log for {}", scoped.project);
        post(
            &agent.path(origin, "logs"),
            &agent.key,
            json!({"execution_id":agent.execution,"report":{
                "sequence":1,"stream":"stdout","text":text,"truncated":false,
            }}),
        )
        .error_for_status()
        .unwrap();
        runs.push((stream, agent, child, claim, candidate, text));
    }
    let other = |i: usize| &users[1 - i];
    for (i, (_, agent, child, claim, _, text)) in runs.iter().enumerate() {
        let scoped = &users[i];
        let history = scoped.history(url, agent);
        assert_eq!(history["model"], scoped.model);
        assert_eq!(history["effort"], scoped.effort);
        assert_eq!(history["claims"][0]["id"], *claim);
        assert_eq!(history["claims"][0]["issue_id"], *child);
        assert!(history["claims"][0]["outcome"].is_null());
        assert_eq!(history["logs"][0]["text"], *text);
        assert_eq!(
            ok(read(
                url,
                &format!("/v1/projects/{}/issues/{child}", scoped.project),
                other(i).user
            ))["issue_id"],
            *child,
        );
        assert_eq!(
            read(url, &format!("/v1/agents/{}", agent.id), other(i).user).status(),
            StatusCode::NOT_FOUND
        );
    }

    let second = tempfile::tempdir().unwrap();
    let (_isolated, isolated) = NamedInstance::start(second.path(), "isolated");
    let isolated_url = &isolated.url;
    let isolated_owner = &isolated.owner;
    let local = create_issue(
        isolated_url,
        "/v1/projects/default/issues",
        isolated_owner,
        "Different instance",
    );
    let (_, agent, foreign_issue, _, _, _) = &runs[0];
    assert_eq!(
        read(isolated_url, "/v1/projects/default/issues/1", owner).status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        read(isolated_url, "/v1/projects/default/issues/1", &member).status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        read(
            url,
            &format!("/v1/projects/default/issues/{local}"),
            isolated_owner
        )
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        read(
            isolated_url,
            &format!("/v1/projects/default/issues/{foreign_issue}"),
            isolated_owner
        )
        .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        read(
            isolated_url,
            &format!("/v1/agents/{}", agent.id),
            isolated_owner
        )
        .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        ok(read(
            isolated_url,
            "/v1/projects/default/issues/1",
            isolated_owner
        ))["issue_id"],
        local
    );

    for (i, (_, agent, _, claim, candidate, _)) in runs.iter().enumerate() {
        let scoped = &users[i];
        if i == 0 {
            agent
                .action(
                    origin,
                    claim,
                    "complete",
                    candidate["version"].as_i64().unwrap(),
                    graph["revision"].as_u64().unwrap() as u32,
                )
                .error_for_status()
                .unwrap();
        }
        let result = agent.finish(
            origin,
            &json!({"process":{"status":"exited","code":0,"checkouts":[]}}),
        );
        let expected = if i == 0 { "progress" } else { "stalled" };
        assert_eq!(result["outcome"], expected);
        post(
            &agent.path(origin, "ownership"),
            scoped.runner,
            json!({"execution_id":agent.execution,"observation":"stopped"}),
        )
        .error_for_status()
        .unwrap();
    }
    // Compare both histories only after both runs have finished and reported stop.
    for (i, (_, agent, child, claim, candidate, text)) in runs.iter().enumerate() {
        let scoped = &users[i];
        let path = format!("/v1/projects/{}/issues/{child}", scoped.project);
        let issue = ok(read(url, &path, scoped.user));
        let history = scoped.history(url, agent);
        let expected_version = candidate["version"].as_i64().unwrap() + 1;
        let (phase, outcome) = if i == 0 {
            ("progress", "transitioned")
        } else {
            ("stalled", "stalled")
        };
        assert_eq!(issue["version"], expected_version);
        assert_eq!(issue["strikes"], i);
        assert!(issue["claim"].is_null());
        assert_eq!(issue["recent_claims"].as_array().unwrap().len(), 1);
        assert_eq!(issue["recent_claims"][0]["id"], *claim);
        assert_eq!(issue["recent_claims"][0]["outcome"], outcome);
        assert_eq!(history["settlement"]["outcome"], phase);
        assert_eq!(history["stop_pending"], false);
        assert_eq!(history["claims"].as_array().unwrap().len(), 1);
        assert_eq!(history["claims"][0]["id"], *claim);
        assert_eq!(history["claims"][0]["issue_id"], *child);
        assert_eq!(history["claims"][0]["outcome"], outcome);
        assert_eq!(history["logs"][0]["text"], *text);
    }
}
