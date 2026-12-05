use super::*;
use reqwest::blocking::Response;

pub(super) fn declaration(sequence: u64, group: &str, pairs: &[(&str, &str)]) -> Value {
    let pairs: Vec<_> = pairs
        .iter()
        .map(|(model, effort)| json!({"model":model,"effort":effort}))
        .collect();
    json!({"version":1,"sequence":sequence,"total_slots":1,"groups":[{"id":group,"slots":1,"pairs":pairs}]})
}
pub(super) fn generation(r: &Response) -> Uuid {
    r.headers()["shunt-runner-generation"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap()
}
pub(super) fn replace(url: &str, key: &str, g: Uuid, d: &Value) -> u16 {
    http()
        .put(format!("{url}/v1/runner/declarations/{g}"))
        .bearer_auth(key)
        .json(d)
        .send()
        .unwrap()
        .status()
        .as_u16()
}

pub(super) fn install_agent_policy(url: &str) {
    install_routing_policy(
        url,
        "package shunt.routing\ndestination := {\"kind\":\"agent\"}",
    );
}

pub(super) fn install_routing_policy(url: &str, source: &str) {
    http()
        .put(format!("{url}/v1/policy"))
        .bearer_auth(USER)
        .json(&json!({"base_revision":1,"source":source}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
}

pub(super) fn connect_work(
    url: &str,
    key: &str,
    declaration: &Value,
    deadline: Duration,
) -> Response {
    http()
        .post(format!("{url}/v1/work-availability"))
        .bearer_auth(key)
        .json(declaration)
        .timeout(deadline)
        .send()
        .unwrap()
}

pub(super) fn register(url: &str, request: Uuid, available: &Value) -> Response {
    http()
        .post(format!("{url}/v1/agent-launches"))
        .bearer_auth(RUNNER)
        .json(&json!({"request":request, "available":available}))
        .send()
        .unwrap()
}

pub(super) fn availability_stream(url: &str, deadline: Duration) -> BufReader<Response> {
    let declaration =
        serde_json::to_value(shunt::runner_declaration::Declaration::local_command()).unwrap();
    BufReader::new(
        connect_work(url, RUNNER, &declaration, deadline)
            .error_for_status()
            .unwrap(),
    )
}

pub(super) fn launch_fixture(url: &str) -> (BufReader<Response>, Value) {
    let mut stream = availability_stream(url, WAIT);
    let offer = frame(&mut stream);
    let run = register(url, Uuid::new_v4(), &offer)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    (stream, run)
}

pub(super) fn claim_fixture(url: &str, run: &str, key: &str, execution: Uuid) -> String {
    let route = format!("{url}/v1/agents/{run}");
    let queue: Value = http()
        .get(format!("{route}/queue"))
        .bearer_auth(key)
        .query(&[("execution_id", execution)])
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    http()
        .post(format!("{route}/claims"))
        .bearer_auth(key)
        .json(&json!({"execution_id":execution,"request":Uuid::new_v4(),"candidate":queue[0]}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap()
}

pub(super) fn agent_history(url: &str, run: &str) -> Value {
    http()
        .get(format!("{url}/v1/agents/{run}"))
        .bearer_auth(USER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap()
}

#[test]
fn replacement_stream_fences_old_close_and_replays_only_the_frozen_capability() {
    let f = Fixture::new();
    let (server, url) = f.server("original guidance");
    let pairs = [("local-command", "fixed"), ("local-command", "high")];
    let full = declaration(1, "shared", &pairs);
    for key in [USER, EXTERNAL] {
        assert_eq!(connect_work(&url, key, &full, WAIT).status(), 403);
    }
    let mut oversized = full.clone();
    oversized["groups"][0]["id"] = json!("x".repeat(4096));
    assert_eq!(connect_work(&url, RUNNER, &oversized, WAIT).status(), 413);
    let mut parallel = full.clone();
    parallel["total_slots"] = json!(2);
    assert_eq!(connect_work(&url, RUNNER, &parallel, WAIT).status(), 422);
    install_agent_policy(&url);
    let created = cli(&url, &["create", "--task", "frozen group"]);
    let mut first = BufReader::new(
        connect_work(&url, RUNNER, &full, WAIT)
            .error_for_status()
            .unwrap(),
    );
    let g1 = generation(first.get_ref());
    let mut available = frame(&mut first);
    assert_eq!(available["generation"], g1.to_string());
    assert_eq!(available["project_id"], "default");
    assert!(available.get("run_key").is_none());
    quarantine::post(
        &format!("{url}/v1/projects"),
        USER,
        json!({"id":"sibling","name":"Sibling","workflow_id":available["workflow"],
            "workflow_revision":shunt::workflow::WORKFLOW_REVISION}),
    )
    .error_for_status()
    .unwrap();
    quarantine::post(
        &format!("{url}/v1/projects/sibling/issues"),
        USER,
        json!({"task":"sibling work","request_id":Uuid::new_v4()}),
    )
    .error_for_status()
    .unwrap();

    let request = Uuid::new_v4();
    let mut sibling_offer = available.clone();
    sibling_offer["project_id"] = json!("sibling");
    assert_eq!(register(&url, request, &sibling_offer).status(), 409);
    let original: Value = register(&url, request, &available)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(original.as_object().unwrap().len(), 4);
    assert_eq!(original["model"], "local-command");
    assert_eq!(original["effort"], "fixed");
    let key = original["run_key"].as_str().unwrap();
    let run = original["run_id"].as_str().unwrap();
    let history = agent_history(&url, run);
    assert_eq!(history["project_id"], available["project_id"]);
    assert_eq!(history["claims"], json!([]));
    assert_eq!(register(&url, request, &sibling_offer).status(), 409);
    let owner = Uuid::new_v4();
    let start = |url: &str, execution_id| {
        http()
            .post(format!("{url}/v1/runs/{run}/start"))
            .bearer_auth(key)
            .json(&json!({"execution_id": execution_id}))
            .send()
            .unwrap()
            .status()
            .as_u16()
    };
    let withdrawn = declaration(1, "shared", &pairs[1..]);
    let quiet = connect_work(&url, RUNNER, &withdrawn, Duration::from_secs(2))
        .error_for_status()
        .unwrap();
    assert_eq!(start(&url, owner), 503);
    let end = BufReader::new(quiet)
        .lines()
        .find_map(|line| match line {
            Ok(line) => {
                assert!(
                    !line.starts_with("data:"),
                    "withdrawn capability advertised available work"
                );
                None
            }
            Err(error) => Some(error),
        })
        .expect("withdrawn stream closed before its deadline");
    assert!(
        end.get_ref()
            .and_then(|e| e.downcast_ref::<reqwest::Error>())
            .is_some_and(reqwest::Error::is_timeout)
    );
    let second = connect_work(&url, RUNNER, &withdrawn, WAIT)
        .error_for_status()
        .unwrap();
    let g2 = generation(&second);
    let previous = first.lines().collect::<Result<Vec<_>, _>>().unwrap();
    assert!(previous.iter().any(|s| s.contains("superseded")));
    assert_eq!(
        replace(&url, RUNNER, g1, &declaration(99, "shared", &pairs)),
        409
    );
    assert_eq!(
        replace(&url, USER, g2, &declaration(2, "shared", &pairs)),
        403
    );
    assert_eq!(
        replace(&url, RUNNER, g2, &declaration(2, "renamed", &pairs)),
        409
    );
    assert_eq!(start(&url, owner), 503);
    assert_eq!(
        replace(&url, RUNNER, g2, &declaration(2, "shared", &pairs)),
        204
    );
    assert_eq!(replace(&url, RUNNER, g2, &withdrawn), 409);
    assert_eq!(register(&url, request, &available).status(), 503);
    available["generation"] = json!(g2);
    assert_eq!(
        register(&url, request, &available)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        original
    );
    assert_eq!(register(&url, Uuid::new_v4(), &available).status(), 409);
    drop(server);

    let (server, url) = f.server("changed guidance");
    assert_eq!(start(&url, owner), 503);
    assert_eq!(
        replace(&url, RUNNER, g2, &declaration(3, "shared", &pairs)),
        409
    );
    let restored = connect_work(&url, RUNNER, &full, WAIT)
        .error_for_status()
        .unwrap();
    let g3 = generation(&restored);
    available["generation"] = json!(g3);
    assert_eq!(
        register(&url, request, &available)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        original
    );
    assert_eq!(start(&url, owner), 204);
    let launch: Value = http()
        .get(format!("{url}/v1/runs/{run}/launch"))
        .bearer_auth(key)
        .query(&[("execution_id", owner)])
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(launch["launch"]["guidance"], "original guidance");
    assert_eq!(
        replace(&url, RUNNER, g3, &declaration(2, "shared", &[])),
        204
    );
    assert_eq!(start(&url, owner), 204);
    assert_eq!(start(&url, Uuid::new_v4()), 403);
    assert_eq!(agent_history(&url, run)["stop_pending"], true);
    assert!(cli(&url, &["show", created["issue_id"].as_str().unwrap()])["claim"].is_null());
    drop(restored);
    activity::stop_activity_server(server);
    let db = rusqlite::Connection::open(&f.db).unwrap();
    let (runs, registrations, same_scope): (i64, i64, bool) = db
        .query_row(
            "SELECT (SELECT count(*) FROM runs),
                    (SELECT count(*) FROM activity WHERE kind='agent_registered'),
                    EXISTS(SELECT 1 FROM issues i JOIN issues sibling
                        USING(number,workflow_id,workflow_state)
                        WHERE i.project_id='default' AND sibling.project_id='sibling')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!((runs, registrations, same_scope), (1, 1, true));
}

#[test]
fn withdrawing_an_enabled_agent_fences_new_work_and_preserves_replay() {
    let fixture = Fixture::new();
    let (_server, url) = fixture.server("");
    install_agent_policy(&url);
    let first = blockers::new_issue(&url, "first claim");
    let second = blockers::new_issue(&url, "second claim");
    let mut stream = availability_stream(&url, WAIT);
    let offer = frame(&mut stream);
    let generation = generation(stream.get_ref());
    let request = Uuid::new_v4();
    let mut declaration = declaration(1, "local", &[("local-command", "fixed")]);
    let enabled = json!([{"project_id":offer["project_id"],"workflow":offer["workflow"],
        "state":offer["state"]}]);
    let mut sibling = declaration.clone();
    sibling["sequence"] = json!(2);
    sibling["enabled_agents"] = enabled.clone();
    sibling["enabled_agents"][0]["project_id"] = json!("sibling");
    assert_eq!(replace(&url, RUNNER, generation, &sibling), 422);
    let mut invalid = sibling;
    invalid["enabled_agents"] = json!([enabled[0], enabled[0]]);
    assert_eq!(replace(&url, RUNNER, generation, &invalid), 422);
    invalid["enabled_agents"] = enabled.clone();
    invalid["enabled_agents"][0]["state"] = json!(Uuid::nil());
    assert_eq!(replace(&url, RUNNER, generation, &invalid), 422);
    let update = |body: &mut Value, sequence, scopes| {
        body["sequence"] = json!(sequence);
        body["enabled_agents"] = scopes;
        replace(&url, RUNNER, generation, body)
    };
    assert_eq!(update(&mut declaration, 2, json!([])), 204);
    assert_eq!(register(&url, request, &offer).status(), 409);
    assert_eq!(update(&mut declaration, 2, enabled.clone()), 409);
    assert_eq!(register(&url, request, &offer).status(), 409);
    assert_eq!(update(&mut declaration, 3, enabled.clone()), 204);
    let assignment: Value = register(&url, request, &offer)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let run = assignment["run_id"].as_str().unwrap();
    let key = assignment["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    let post = |path: &str, body| quarantine::post(&format!("{url}/v1/{path}"), key, body);
    let start = || {
        post(
            &format!("runs/{run}/start"),
            json!({"execution_id":execution}),
        )
    };
    let register_again = || {
        register(&url, request, &offer)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap()
    };
    assert_eq!(update(&mut declaration, 4, json!([])), 204);
    assert_eq!(register_again(), assignment);
    assert_eq!(start().status(), 503);
    assert_eq!(agent_history(&url, run)["stop_pending"], false);
    assert_eq!(update(&mut declaration, 5, enabled), 204);
    assert_eq!(start().status(), 204);
    let queue = || {
        http()
            .get(format!("{url}/v1/agents/{run}/queue"))
            .bearer_auth(key)
            .query(&[("execution_id", execution)])
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Vec<Value>>()
            .unwrap()
    };
    let candidate = |issue: &str| {
        queue()
            .into_iter()
            .find(|row| row["issue"] == issue)
            .unwrap()
    };
    let claim_body = |issue| {
        json!({"execution_id":execution,"request":Uuid::new_v4(),
        "candidate":candidate(issue)})
    };
    wait_until(|| queue().iter().any(|row| row["issue"] == second));
    let first_request = claim_body(&first);
    let second_request = claim_body(&second);
    let claim = |body: Value| post(&format!("agents/{run}/claims"), body);
    let receipt: Uuid = claim(first_request.clone())
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(update(&mut declaration, 6, json!([])), 204);
    assert!(queue().is_empty());
    assert_eq!(claim(second_request).status(), 503);
    assert_eq!(claim(first_request).json::<Uuid>().unwrap(), receipt);
    assert_eq!(register_again(), assignment);
    assert_eq!(start().status(), 204);
    post(&format!("agents/{run}/claims/{receipt}/action"), json!({"execution_id":execution,
        "action":"complete","body":{"base_version":1,"workflow_revision":shunt::workflow::WORKFLOW_REVISION}}))
        .error_for_status().unwrap();
    let finish = || {
        post(
            &format!("runs/{run}/finish"),
            json!({"execution_id":execution,
        "report":{"process":{"status":"exited","code":0,"revision":fixture.revision}}}),
        )
    };
    let settlement: Value = finish().error_for_status().unwrap().json().unwrap();
    assert_eq!(settlement["outcome"], "progress");
    assert_eq!(finish().json::<Value>().unwrap(), settlement);
    assert_eq!(agent_history(&url, run)["stop_pending"], true);
    quarantine::stop(&url, run, &execution.to_string());
    assert_eq!(agent_history(&url, run)["stop_pending"], false);
}

// Accept the first candidate, then release it through the ordinary CLI.
pub(super) const COMPLETE_FIRST: &str = r#"
    cat >/dev/null
    candidate=$("$SHUNT_AGENT_CLI" issue queue | jq -ce '.[0]')
    "$SHUNT_AGENT_CLI" issue claim --candidate "$candidate" >/dev/null
    issue=$(printf '%s' "$candidate" | jq -er .issue)
    version=$(printf '%s' "$candidate" | jq -er .version)
    "$SHUNT_AGENT_CLI" issue transition "$issue" complete --base-version "$version" --workflow-revision 2 >/dev/null
    echo "$SHUNT_AGENT_RUN" > "$1.run.tmp"
    mv "$1.run.tmp" "$1.run"
    echo invoked >> "$1"
"#;

#[test]
fn restored_executor_permission_runs_the_original_assignment_once() {
    use std::os::unix::fs::PermissionsExt;

    let f = Fixture::new();
    let (_server, url) = f.server("");
    install_agent_policy(&url);
    let project: Value = http()
        .get(format!("{url}/v1/project/pickup"))
        .bearer_auth(USER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let scope = format!(
        "{}/{}/{}",
        project["project_id"].as_str().unwrap(),
        project["default_workflow_id"].as_str().unwrap(),
        WorkflowStateId::IMPLEMENT.as_str()
    );
    let binary = f.root.path().join("runner");
    let calls = f.root.path().join("calls");
    fs::copy(BIN, &binary).unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    let mut runner = Process(
        Command::new(&binary)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("SHUNT_API_KEY", RUNNER)
            .args([
                "--server",
                &url,
                "runner",
                "--enable-agent",
                &scope,
                "--",
                "/bin/sh",
                "-ec",
                COMPLETE_FIRST,
                "fixture",
            ])
            .arg(&calls)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stderr = runner.0.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if line.contains("start executor process") && tx.send(line).is_err() {
                break;
            }
        }
    });
    // The runner is already executing this private copy. Only a new exec fails.
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o600)).unwrap();
    let created = cli(&url, &["create", "--task", "retry executor spawn"]);
    let issue = created["issue_id"].as_str().unwrap();
    let failure = rx.recv_timeout(WAIT).expect("executor spawn did not fail");
    assert!(failure.contains("Permission denied"), "{failure}");
    let run = failure
        .strip_prefix("executor spawn failed for ")
        .unwrap()
        .split(':')
        .next()
        .unwrap();
    Uuid::parse_str(run).unwrap();
    let pending = agent_history(&url, run);
    assert!(pending["activity_cutoff"].is_null());
    assert_eq!(pending["claims"], json!([]));
    assert!(!calls.exists());
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    wait_until(|| {
        let view = agent_history(&url, run);
        view["settlement"]["outcome"] == "progress" && view["stop_pending"] == false
    });
    assert_eq!(
        fs::read_to_string(calls.with_extension("run"))
            .unwrap()
            .trim(),
        run
    );
    let view = agent_history(&url, run);
    assert_eq!(view["settlement"]["process"]["code"], 0);
    assert_eq!(view["claims"].as_array().unwrap().len(), 1);
    assert_eq!(view["claims"][0]["issue_id"], issue);
    assert_eq!(fs::read_to_string(calls).unwrap(), "invoked\n");
    assert!(runner.0.try_wait().unwrap().is_none());
}
