use super::declarations::{connect_work, declaration, install_agent_policy};
use super::quarantine::{post, proposal_path};
use super::restore::restore_copy;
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

fn enroll(f: &Fixture, url: &str) -> String {
    let path = f.root.path().join("collaborator.key");
    let output = command()
        .args(["member", "key", "--key-file"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let proof: Value = serde_json::from_slice(&output.stdout).unwrap();
    let response = send(
        url,
        Method::POST,
        "/v1/members",
        USER,
        json!({"id":MEMBER,"fingerprint":proof["fingerprint"]}),
    );
    assert_eq!(ok(response)["id"], MEMBER);
    fs::read_to_string(path).unwrap().trim().to_owned()
}

fn new_project(url: &str, graph: &Value) {
    send(
        url,
        Method::POST,
        "/v1/projects",
        USER,
        json!({"id":"ops","name":"Operations","workflow_id":graph["id"],
            "workflow_revision":graph["revision"]}),
    )
    .error_for_status()
    .unwrap();
}

fn starter(url: &str) -> (String, Value) {
    let pickup = ok(read(url, "/v1/projects/default/pickup", USER));
    let workflow = pickup["default_workflow_id"].as_str().unwrap().to_owned();
    let graph = ok(read(url, &format!("/v1/workflows/{workflow}"), USER));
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
    let mut f = Fixture::new();
    let (server, url) = f.server("");
    let member = enroll(&f, &url);
    let (workflow, mut graph) = starter(&url);
    new_project(&url, &graph);

    let rejected_member = send(
        &url,
        Method::POST,
        "/v1/members",
        &member,
        json!({"id":"another-user","fingerprint":"a".repeat(64)}),
    );
    assert_eq!(rejected_member.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        send(
            &url,
            Method::POST,
            &format!("/v1/members/{MEMBER}/revoke"),
            &member,
            Value::Null,
        )
        .status(),
        StatusCode::FORBIDDEN
    );
    let policy = ok(read(&url, "/v1/policy", USER));
    assert_eq!(
        send(
            &url,
            Method::PUT,
            "/v1/policy",
            &member,
            json!({"base_revision":policy["revision"],
                "source":"package shunt.routing\ndestination := {\"kind\":\"agent\"}"}),
        )
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(ok(read(&url, "/v1/policy", USER)), policy);

    let mut references = Vec::new();
    for project in ["default", "ops"] {
        let collection = format!("/v1/projects/{project}/issues");
        let issue = create_issue(&url, &collection, USER, "Owner created");
        let issue_path = format!("{collection}/{issue}");
        let title = format!("Member edit in {project}");
        send(
            &url,
            Method::PATCH,
            &issue_path,
            &member,
            json!({"task":title,"base_version":1}),
        )
        .error_for_status()
        .unwrap();
        assert_eq!(ok(read(&url, &issue_path, USER))["title"], title);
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
                &url,
                Method::PUT,
                &item_path,
                &member,
                json!({"base_revision":base,"item":payload(body)}),
            ));
            assert_eq!(saved["revision"], base + 1);
        }
        let context = ok(read(&url, &item_path, USER));
        let revised = payload("Revised handoff");
        assert_eq!(context["revision"], 2);
        for key in ["name", "scope", "payload"] {
            assert_eq!(context[key], revised[key]);
        }
    }

    graph["description"] = json!("Shared edit by a member");
    let updated = ok(send(
        &url,
        Method::PUT,
        &format!("/v1/workflows/{workflow}"),
        &member,
        graph.clone(),
    ));
    assert_eq!(updated["description"], graph["description"]);
    assert_ne!(updated["revision"], graph["revision"]);
    for path in &references {
        assert_eq!(
            ok(read(&url, path, USER))["workflow_revision"],
            updated["revision"]
        );
    }

    f.db = restore_copy(&f, server).join("shunt.sqlite");
    let (_server, restored) = f.server("");
    let hold = ok(read(&restored, "/v1/restore", USER));
    assert!(hold["restore_id"].is_string());
    assert_eq!(
        send(
            &restored,
            Method::POST,
            "/v1/restore",
            &member,
            json!({"restore_id":hold["restore_id"],"original_fenced":true}),
        )
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(ok(read(&restored, "/v1/restore", USER)), hold);
    let active = send(
        &restored,
        Method::POST,
        "/v1/restore",
        USER,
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
        offer["enabled_agents"] =
            json!([{"project_id":self.project,"workflow":workflow,"state":state}]);
        let mut stream = BufReader::new(
            connect_work(url, self.runner, &offer, WAIT)
                .error_for_status()
                .unwrap(),
        );
        let ready = frame(&mut stream);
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

/// A second server has independent credentials and does not import the first database.
fn independent_instance(f: &Fixture, owner: &str) -> (Process, String) {
    let mut server = Process(
        command()
            .env("SHUNT_USER_KEY", owner)
            .env("SHUNT_SERVER_SEED", "ac".repeat(32))
            .args(["serve", "--listen", "127.0.0.1:0", "--database"])
            .arg(&f.db)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stdout = server.0.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        if let Some(Ok(line)) = BufReader::new(stdout).lines().next() {
            let _ = tx.send(line);
        }
    });
    (
        server,
        rx.recv_timeout(WAIT).expect("second instance readiness"),
    )
}

#[test]
fn two_users_claim_approved_prerequisites_with_distinct_pairs_and_private_logs() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let member = enroll(&f, &url);
    let (workflow, graph) = starter(&url);
    new_project(&url, &graph);
    install_agent_policy(&url);
    let member_runner = format!("sk-shn-{}", "ab".repeat(32));
    send(
        &url,
        Method::POST,
        "/v1/runners",
        &member,
        json!({"name":"collaborator runner","bearer":member_runner}),
    )
    .error_for_status()
    .unwrap();
    let users = [
        ScopedFixture {
            user: USER,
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
        let pairs = ok(read(&url, &pairs_path, USER));
        send(
            &url,
            Method::PUT,
            &pairs_path,
            USER,
            json!({"base_revision": pairs["revision"],"pairs":[{"model":scoped.model,"effort":scoped.effort}]}),
        )
        .error_for_status()
        .unwrap();
        let collection = format!("/v1/projects/{}/issues", scoped.project);
        let parent = create_issue(
            &url,
            &collection,
            scoped.user,
            "Needs an approved prerequisite",
        );
        let (stream, agent) = scoped.launch(&url, &workflow, state);
        let child = ok(post(
            &proposal_path(&url, &agent.id),
            &agent.key,
            json!({"execution_id":agent.execution,"request_id":Uuid::new_v4(),
                "title":"Proposed prerequisite","blocks":[parent]}),
        ));
        let child = child["issue_id"].as_str().unwrap().to_owned();
        let path = format!("{collection}/{child}");
        let view = || ok(read(&url, &path, scoped.user));
        let queue = || ok(agent.queue(&url, &agent.key));
        assert_eq!(view()["status"], "quarantined");
        assert!(
            !queue()
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["issue"] == child)
        );
        send(
            &url,
            Method::POST,
            &format!("{path}/review"),
            scoped.user,
            json!({"base_version":1,"decision":"approve"}),
        )
        .error_for_status()
        .unwrap();
        let consent = format!("{path}/runner-consent");
        let observed = ok(read(&url, &consent, scoped.user));
        assert_eq!(observed["allowed"], false, "approval is not runner consent");
        wait_until_named("prerequisite routed before consent", || {
            let issue = view();
            issue["workflow_state"] == state
                && issue["proposal"]["decision"] == "approved"
                && issue["hold_reason"].is_null()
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
            &url,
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
        let claim = agent.claim(&url, &candidate);
        let text = format!("private log for {}", scoped.project);
        post(
            &agent.path(&url, "logs"),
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
        let history = scoped.history(&url, agent);
        assert_eq!(history["model"], scoped.model);
        assert_eq!(history["effort"], scoped.effort);
        assert_eq!(history["claims"][0]["id"], *claim);
        assert_eq!(history["claims"][0]["issue_id"], *child);
        assert!(history["claims"][0]["outcome"].is_null());
        assert_eq!(history["logs"][0]["text"], *text);
        assert_eq!(
            ok(read(
                &url,
                &format!("/v1/projects/{}/issues/{child}", scoped.project),
                other(i).user
            ))["issue_id"],
            *child,
        );
        assert_eq!(
            read(&url, &format!("/v1/agents/{}", agent.id), other(i).user).status(),
            StatusCode::NOT_FOUND
        );
    }

    let second = Fixture::new();
    const ISOLATED: &str = "sk-shu-isolated-fixture-owner";
    let (_isolated, isolated) = independent_instance(&second, ISOLATED);
    let local = create_issue(
        &isolated,
        "/v1/projects/default/issues",
        ISOLATED,
        "Different instance",
    );
    let (_, agent, foreign_issue, _, _, _) = &runs[0];
    assert_eq!(
        read(&isolated, "/v1/projects/default/issues/1", USER).status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        read(&isolated, "/v1/projects/default/issues/1", &member).status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        read(
            &url,
            &format!("/v1/projects/default/issues/{local}"),
            ISOLATED
        )
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        read(
            &isolated,
            &format!("/v1/projects/default/issues/{foreign_issue}"),
            ISOLATED
        )
        .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        read(&isolated, &format!("/v1/agents/{}", agent.id), ISOLATED).status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        ok(read(&isolated, "/v1/projects/default/issues/1", ISOLATED))["issue_id"],
        local
    );

    for (i, (_, agent, _, claim, candidate, _)) in runs.iter().enumerate() {
        let scoped = &users[i];
        if i == 0 {
            agent
                .action(
                    &url,
                    claim,
                    "complete",
                    candidate["version"].as_i64().unwrap(),
                    graph["revision"].as_u64().unwrap() as u32,
                )
                .error_for_status()
                .unwrap();
        }
        let result = agent.finish(
            &url,
            &json!({"process":{"status":"exited","code":0,"checkouts":[]}}),
        );
        let expected = if i == 0 { "progress" } else { "stalled" };
        assert_eq!(result["outcome"], expected);
        post(
            &agent.path(&url, "ownership"),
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
        let issue = ok(read(&url, &path, scoped.user));
        let history = scoped.history(&url, agent);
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
