use super::blockers::{issue_activity, new_issue, run_executor};
use super::*;
use reqwest::blocking::{RequestBuilder, Response};

fn ok(request: RequestBuilder) -> Value {
    let response = request.send().unwrap().error_for_status().unwrap();
    serde_json::from_slice(&response.bytes().unwrap()).unwrap()
}
fn get(route: &str, key: &str) -> RequestBuilder {
    http().get(route).bearer_auth(key)
}
fn post(route: &str, key: &str, body: &Value) -> RequestBuilder {
    http().post(route).bearer_auth(key).json(body)
}
fn prompt(route: &str, key: &str, base: i64, state: Option<&str>, body: Option<&str>) -> Response {
    http()
        .put(route)
        .bearer_auth(key)
        .json(&json!({"base_revision":base,"workflow_revision":state.map(|_|2),"name":"same","state":state,"body":body}))
        .send()
        .unwrap()
}

#[test]
fn frozen_guidance_and_journal_survive_transition_retries_and_offline_restore() {
    let mut f = Fixture::new();
    let (mut server, url) = f.server("base");
    let scoped = Uuid::new_v4();
    let broad = Uuid::new_v4();
    let scoped_url = format!("{url}/v1/prompts/{scoped}");
    let broad_url = format!("{url}/v1/prompts/{broad}");
    prompt(&scoped_url, USER, 0, Some("implement"), Some("state one"))
        .error_for_status()
        .unwrap();
    prompt(&broad_url, USER, 0, None, Some("broad"))
        .error_for_status()
        .unwrap();
    assert_eq!(
        prompt(&broad_url, RUNNER, 1, None, Some("wrong")).status(),
        403
    );
    let issue = new_issue(&url, "first");
    let (_stream, a) = assignment(&url);
    assert_eq!(a.as_object().unwrap().len(), 4);
    let run = a["run_id"].as_str().unwrap();
    let key = a["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    let first_route = format!("{url}/v1/runs/{run}");
    let journal = format!("{first_route}/journal");
    let request =
        |text: &str| json!({"execution_id":execution,"request_id":Uuid::new_v4(),"body":text});
    let one = request("first contender");
    let two = request("second contender");
    assert_eq!(post(&journal, key, &one).send().unwrap().status(), 409);
    prompt(&scoped_url, USER, 1, Some("implement"), Some("state two"))
        .error_for_status()
        .unwrap();
    assert_eq!(
        prompt(&scoped_url, USER, 1, None, Some("obsolete")).status(),
        409
    );
    post(
        &format!("{first_route}/start"),
        key,
        &json!({"execution_id":execution}),
    )
    .send()
    .unwrap()
    .error_for_status()
    .unwrap();
    let launch = ok(get(&format!("{first_route}/launch"), key));
    assert_eq!(launch["guidance"], "base\n\nbroad\n\nstate one");
    assert_eq!(
        launch["prompt_versions"],
        json!([{"item":broad,"revision":1},{"item":scoped,"revision":1}])
    );
    assert_eq!(launch["journal_revision"], 0);
    let before = cli(&url, &["show", &issue]);
    let version = cli(&url, &["show", &issue])["version"].clone();

    let activity_before = issue_activity(&url, &issue, 0);
    let mut wrong_scope = one.clone();
    wrong_scope["state"] = json!("done");
    assert_eq!(
        post(&journal, key, &wrong_scope).send().unwrap().status(),
        422
    );
    let mut wrong = one.clone();
    wrong["execution_id"] = json!(Uuid::new_v4());
    for (credential, body) in [
        (key, &wrong),
        (RUNNER, &one),
        (EXTERNAL, &one),
        (USER, &one),
    ] {
        assert_eq!(
            post(&journal, credential, body).send().unwrap().status(),
            403
        );
    }
    let barrier = std::sync::Barrier::new(2);
    let receipts = thread::scope(|pair| {
        let left = pair.spawn(|| {
            barrier.wait();
            ok(post(&journal, key, &one))
        });
        barrier.wait();
        let right = ok(post(&journal, key, &two));
        [left.join().unwrap(), right]
    });
    let mut revisions = receipts.each_ref().map(|r| r["revision"].as_i64().unwrap());
    revisions.sort();
    assert_eq!(revisions, [1, 2]);
    let proxy = proxy::Proxy::start(url.clone());
    let third = request("lost acknowledgement");
    let via = format!("{}/v1/runs/{run}/journal", proxy.url);
    assert!(post(&via, key, &third).send().is_err());
    let receipt = ok(post(&via, key, &third));
    assert_eq!(receipt["revision"], 3);
    assert_eq!(receipt["state"], "implement");
    let mut other = third.clone();
    other["body"] = json!("different");
    assert_eq!(post(&journal, key, &other).send().unwrap().status(), 409);
    other["body"] = json!("é".repeat(4097));
    assert_eq!(
        post(&journal, key, &other).send().unwrap().status(),
        409,
        "changed intent with a retained receipt must conflict"
    );
    assert_eq!(cli(&url, &["show", &issue])["version"], version);
    let read = |root: &str| format!("{root}/v1/runs/{run}/journal?execution_id={execution}");
    assert_eq!(ok(get(&read(&url), key))["entries"], json!([]));
    let wrong_read = format!("{journal}?execution_id={}", Uuid::new_v4());
    assert_eq!(get(&wrong_read, key).send().unwrap().status(), 403);
    for actor in [RUNNER, EXTERNAL, key] {
        assert_eq!(get(&scoped_url, actor).send().unwrap().status(), 403);
        assert_eq!(
            get(&format!("{url}/v1/journals/2/done"), actor)
                .send()
                .unwrap()
                .status(),
            403
        );
    }
    let history = issue_activity(&url, &issue, 0);
    assert_eq!(history, activity_before);
    let snapshot = frame(&mut sse_stream(
        &format!("{url}/v1/issues/{issue}/activity?snapshot=true"),
        EXTERNAL,
        WAIT,
    ));
    assert_eq!(snapshot["type"], "snapshot");
    for visible in [snapshot.to_string(), json!(history).to_string()] {
        for private in [
            "state one",
            "state two",
            "lost acknowledgement",
            "first contender",
            key,
        ] {
            assert!(!visible.contains(private));
        }
    }
    let owner = ok(get(&format!("{url}/v1/journals/2/implement"), USER));
    assert_eq!(owner["entries"].as_array().unwrap().len(), 3);
    assert_eq!(
        ok(get(&format!("{url}/v1/journals/2/done"), USER))["through"],
        0
    );
    assert_eq!(
        get(&format!("{url}/v1/journals/2/implement"), key)
            .send()
            .unwrap()
            .status(),
        403
    );
    ok(post(
        &format!("{url}/v1/issues/{issue}/workflow/complete"),
        EXTERNAL,
        &json!({"workflow_revision":before["workflow_revision"],"base_version":before["version"]}),
    ));
    let late_append = request("after state exit");
    assert_eq!(
        post(&journal, key, &late_append).send().unwrap().status(),
        409
    );
    assert_eq!(ok(post(&journal, key, &third)), receipt);
    let prompts = ok(get(&format!("{url}/v1/prompts"), USER));

    rustix::process::kill_process(
        rustix::process::Pid::from_child(&server.0),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(server.wait_for_exit().success());
    let bundle = f.root.path().join("bundle");
    let restored = f.root.path().join("restored");
    for (action, paths) in [
        ("create", vec![&f.db, &bundle]),
        ("verify", vec![&bundle]),
        ("restore", vec![&bundle, &restored]),
    ] {
        let out = command()
            .args(["backup", action])
            .args(paths)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["live_claims"], 1);
    }
    f.db = restored.join("shunt.sqlite");
    let (_server, url) = f.server("base");
    assert_eq!(ok(get(&format!("{url}/v1/prompts"), USER)), prompts);
    let route = format!("{url}/v1/runs/{run}");
    let journal = format!("{route}/journal");
    assert_eq!(
        get(&format!("{route}/launch"), key)
            .send()
            .unwrap()
            .status(),
        409
    );
    assert_eq!(cli(&url, &["show", &issue])["run"]["launch"], launch);
    assert_eq!(
        ok(get(&format!("{url}/v1/prompts/{scoped}?revision=1"), USER))["body"],
        "state one"
    );
    assert_eq!(ok(post(&journal, key, &third)), receipt);
    assert_eq!(
        ok(get(&format!("{url}/v1/journals/2/implement"), USER)),
        owner
    );
    ok(post(
        &format!("{route}/finish"),
        key,
        &json!({"execution_id":execution,"report":{"process":{"status":"exited","code":0,"revision":f.revision}}}),
    ));
    assert_eq!(post(&journal, key, &third).send().unwrap().status(), 403);
    assert_eq!(get(&read(&url), key).send().unwrap().status(), 403);
    post(
        &format!("{route}/ownership"),
        RUNNER,
        &json!({"execution_id":execution,"observation":"stopped"}),
    )
    .send()
    .unwrap()
    .error_for_status()
    .unwrap();
    let state = ok(get(&format!("{url}/v1/restore"), USER));
    ok(post(
        &format!("{url}/v1/restore"),
        USER,
        &json!({"restore_id":state["restore_id"],"original_fenced":true}),
    ));
    let second = new_issue(&url, "next visit");
    let (_stream, a) = assignment(&url);
    let file = f.root.path().join("input");
    let gate = f.root.path().join("release");
    let mut child = run_executor(
        &url,
        &a,
        "cat > \"$1\"; for i in $(seq 1 300); do test ! -e \"$2\" || exit 0; sleep 0.05; done; exit 98",
        &[&file, &gate],
    );
    let id = child.execution_id();
    wait_until(|| {
        fs::read(&file)
            .ok()
            .is_some_and(|b| serde_json::from_slice::<Value>(&b).is_ok())
    });
    let actual: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(actual["issue_id"], second);
    assert_eq!(actual["guidance"], "base\n\nbroad\n\nstate two");
    assert_eq!(actual["journal_revision"], 3);
    assert!(!actual.to_string().contains("lost acknowledgement"));
    let next = format!(
        "{url}/v1/runs/{}/journal?execution_id={id}",
        a["run_id"].as_str().unwrap()
    );
    assert_eq!(ok(get(&next, a["run_key"].as_str().unwrap())), owner);
    assert_eq!(get(&next, key).send().unwrap().status(), 403);
    fs::write(gate, "ok").unwrap();
    assert!(child.wait_for_exit().success());
}

#[test]
fn required_text_holds_then_releases_after_prompt_retirement() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let route = format!("{url}/v1/prompts/{}", Uuid::new_v4());
    let exact = "é".repeat(4096);
    prompt(&route, USER, 0, None, Some(&exact))
        .error_for_status()
        .unwrap();
    let excess = format!("{url}/v1/prompts/{}", Uuid::new_v4());
    prompt(&excess, USER, 0, Some("implement"), Some("x"))
        .error_for_status()
        .unwrap();
    let issue = new_issue(&url, "oversize");
    let mut stream = assignments(&url);
    wait_until(|| {
        cli(&url, &["show", &issue])["hold_reason"] == "required guidance exceeds 8192 bytes"
    });
    assert!(cli(&url, &["show", &issue])["run"].is_null());
    prompt(&excess, USER, 1, Some("implement"), None)
        .error_for_status()
        .unwrap();
    assert!(frame(&mut stream)["run_id"].is_string());
    assert_eq!(
        cli(&url, &["show", &issue])["run"]["launch"]["guidance"],
        exact
    );
}

#[test]
fn journal_pages_have_byte_and_entry_limits_and_exact_revision_cursors() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let issue = new_issue(&url, "contribute");
    let (_stream, a) = assignment(&url);
    let route = format!("{url}/v1/runs/{}", a["run_id"].as_str().unwrap());
    let key = a["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    post(
        &format!("{route}/start"),
        key,
        &json!({"execution_id":execution}),
    )
    .send()
    .unwrap()
    .error_for_status()
    .unwrap();
    let append = |body: &str| {
        post(
            &format!("{route}/journal"),
            key,
            &json!({"execution_id":execution,"request_id":Uuid::new_v4(),"body":body}),
        )
    };
    let too_long = "é".repeat(4097);
    let rejected = append(&too_long).send().unwrap();
    assert_eq!(rejected.status(), 422);
    assert!(!rejected.text().unwrap().contains('é'));
    let before = cli(&url, &["show", &issue]);
    for revision in 1..=9 {
        assert_eq!(ok(append(&"é".repeat(4096)))["revision"], revision);
    }
    assert_eq!(cli(&url, &["show", &issue]), before);
    let path = format!("{url}/v1/journals/2/implement");
    let first = ok(get(&path, USER));
    assert_eq!(first["through"], 9);
    assert_eq!(first["entries"].as_array().unwrap().len(), 8);
    let entries = first["entries"].as_array().unwrap();
    let body_bytes: usize = entries
        .iter()
        .map(|entry| entry["body"].as_str().unwrap().len())
        .sum();
    assert_eq!(body_bytes, 8 * 8192);
    for (index, entry) in entries.iter().enumerate() {
        assert_eq!(entry["revision"], index + 1);
    }
    let tail = ok(get(&format!("{path}?after=8"), USER));
    assert_eq!(tail["entries"].as_array().unwrap().len(), 1);
    assert_eq!(tail["entries"][0]["revision"], 9);
    assert_eq!(
        get(
            &format!("{route}/journal?execution_id={execution}&after=1"),
            key
        )
        .send()
        .unwrap()
        .status(),
        422
    );
}

#[test]
fn editing_a_state_prompt_requires_explicit_scope() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let route = format!("{url}/v1/prompts/{}", Uuid::new_v4());
    prompt(&route, USER, 0, Some("done"), Some("handover checklist"))
        .error_for_status()
        .unwrap();
    let oversized = prompt(&route, USER, 1, Some("done"), Some(&"é".repeat(4097)));
    assert_eq!(oversized.status(), 422);
    assert!(!oversized.text().unwrap().contains('é'));
    let missing_scope = http()
        .put(&route)
        .bearer_auth(USER)
        .json(&json!({
            "base_revision":1,"name":"same","body":"edited handover checklist"
        }))
        .send()
        .unwrap();
    let stored = ok(get(&route, USER));
    assert_eq!(
        (
            missing_scope.status().as_u16(),
            stored["state"].clone(),
            stored["revision"].clone()
        ),
        (422, json!("done"), json!(1))
    );
}

#[test]
fn prompt_input_errors_keep_submitted_text_out_of_diagnostics() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let marker = "synthetic packing checklist";
    let response = http()
        .put(format!("{url}/v1/prompts/{}", Uuid::new_v4()))
        .bearer_auth(USER)
        .json(&json!({"base_revision":marker,"state":null,"name":"example","body":"example"}))
        .send()
        .unwrap();
    assert_eq!(response.status(), 422);
    assert!(
        !response.text().unwrap().contains(marker),
        "type error quoted submitted text"
    );
}

#[test]
fn equal_names_keep_creation_order_after_edits_and_retirement() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let prompts: [String; 4] =
        std::array::from_fn(|_| format!("{url}/v1/prompts/{}", Uuid::new_v4()));
    for (i, state, body) in [
        (0, Some("implement"), "state"),
        (1, None, "project first"),
        (2, None, "retired"),
        (3, None, "project last"),
    ] {
        prompt(&prompts[i], USER, 0, state, Some(body))
            .error_for_status()
            .unwrap();
    }
    prompt(&prompts[1], USER, 1, None, Some("project edited"))
        .error_for_status()
        .unwrap();
    prompt(&prompts[2], USER, 1, None, None)
        .error_for_status()
        .unwrap();
    let issue = new_issue(&url, "check order");
    let (_stream, _a) = assignment(&url);
    let launch = &cli(&url, &["show", &issue])["run"]["launch"];
    assert_eq!(
        launch["guidance"],
        "project edited\n\nproject last\n\nstate"
    );
    assert_eq!(launch["prompt_versions"].as_array().unwrap().len(), 3);
}

#[test]
fn imported_activation_and_handoff_freeze_distinct_attempts_and_isolate_same_named_states() {
    use super::quarantine::{run_cli, stop};
    let f = Fixture::new();
    let definition = f.root.path().join("workflow.json");
    fs::write(&definition,r#"{"revision": 13, "initial": "intake", "states": {"intake": "external_wait", "implement": "work", "shipped": "terminal"}, "actions": [{"id": "activate", "from": "intake", "to": "implement", "actors": ["external:tracer"]}, {"id": "complete", "from": "implement", "to": "shipped", "actors": ["run"]}]}"#).unwrap();
    let (mut server, url) = f.server_with_workflow("base", "127.0.0.1:0", Some(&definition));
    let item = format!("{url}/v1/prompts/{}", Uuid::new_v4());
    let edit = |base, rev, state: &str, body: &str| {
        http().put(&item).bearer_auth(USER)
        .json(&json!({"base_revision":base,"workflow_revision":rev,"state":state,"name":"guide","body":body}))
        .send().unwrap()
    };
    assert_eq!(edit(0, 13, "unknown", "invalid").status(), 422);
    edit(0, 13, "implement", "first private instructions")
        .error_for_status()
        .unwrap();
    for (state, body) in [
        (None, "project instructions"),
        (Some("implement"), "builtin only"),
    ] {
        prompt(
            &format!("{url}/v1/prompts/{}", Uuid::new_v4()),
            USER,
            0,
            state,
            Some(body),
        )
        .error_for_status()
        .unwrap();
    }
    let created = cli(
        &url,
        &["create", "--task", "imported", "--workflow-revision", "13"],
    );
    let issue = created["issue_id"].as_str().unwrap();
    let waiting = cli(&url, &["show", issue]);
    assert!(waiting["run"].is_null());
    ok(post(
        &format!("{url}/v1/issues/{issue}/workflow/activate"),
        EXTERNAL,
        &json!({"workflow_revision":waiting["workflow_revision"],"base_version":waiting["version"]}),
    ));
    let (_stream, a) = assignment(&url);
    let run = a["run_id"].as_str().unwrap();
    let key = a["run_key"].as_str().unwrap();
    let route = format!("{url}/v1/runs/{run}");
    let execution = Uuid::new_v4().to_string();
    post(
        &format!("{route}/start"),
        key,
        &json!({"execution_id":execution}),
    )
    .send()
    .unwrap()
    .error_for_status()
    .unwrap();
    let first = ok(get(&format!("{route}/launch"), key));
    assert_eq!(
        first["guidance"],
        "base\n\nproject instructions\n\nfirst private instructions"
    );
    assert_eq!(first["workflow_revision"], 13);
    assert_eq!(first["journal_revision"], 0);
    let child = run_cli(
        &url,
        key,
        &[
            "propose",
            run,
            "--execution-id",
            &execution,
            "--task",
            "pending",
            "--blocks-parent",
        ],
    );
    let child = child["issue_id"].as_str().unwrap();
    let pending = cli(&url, &["show", child]);
    assert_eq!(pending["status"], "quarantined");
    assert!(pending["run"].is_null());
    let v = run_cli(&url, key, &["inspect", run])["version"].to_string();
    run_cli(
        &url,
        key,
        &[
            "handoff",
            run,
            "--execution-id",
            &execution,
            "--base-version",
            &v,
        ],
    );
    let req = json!({"execution_id":execution,"request_id":Uuid::new_v4(),"body":"revision thirteen journal"});
    let receipt = ok(post(&format!("{route}/journal"), key, &req));
    assert_eq!(receipt["workflow_revision"], 13);
    edit(1, 13, "implement", "rearmed instructions")
        .error_for_status()
        .unwrap();
    ok(post(
        &format!("{route}/finish"),
        key,
        &json!({"execution_id":execution,"report":{"process":{"status":"exited","code":0,"revision":f.revision}}}),
    ));
    assert_eq!(
        post(&format!("{route}/journal"), key, &req)
            .send()
            .unwrap()
            .status(),
        403
    );
    assert!(
        command()
            .env("SHUNT_USER_KEY", USER)
            .args([
                "--server",
                &url,
                "issue",
                "reject",
                child,
                "--base-version",
                &pending["version"].to_string()
            ])
            .output()
            .unwrap()
            .status
            .success()
    );
    stop(&url, run, &execution);
    let (_new_stream, next) = assignment(&url);
    let second = next["run_id"].as_str().unwrap();
    let new_key = next["run_key"].as_str().unwrap();
    let new_route = format!("{url}/v1/runs/{second}");
    let owner = Uuid::new_v4();
    let contender = Uuid::new_v4();
    let journal = format!("{new_route}/journal");
    let read = format!("{journal}?execution_id={owner}");
    let wrong_read = format!("{journal}?execution_id={contender}");
    let late = json!({"execution_id":owner,"request_id":Uuid::new_v4(),"body":"before transition"});
    assert_eq!(get(&read, new_key).send().unwrap().status(), 409);
    assert_eq!(post(&journal, new_key, &late).send().unwrap().status(), 409);
    post(
        &format!("{new_route}/start"),
        new_key,
        &json!({"execution_id":owner}),
    )
    .send()
    .unwrap()
    .error_for_status()
    .unwrap();
    assert_eq!(
        post(
            &format!("{new_route}/start"),
            new_key,
            &json!({"execution_id":contender}),
        )
        .send()
        .unwrap()
        .status(),
        409
    );
    let current = ok(get(&format!("{new_route}/launch"), new_key));
    assert_ne!(second, run);
    assert_eq!(
        current["guidance"],
        "base\n\nproject instructions\n\nrearmed instructions"
    );
    assert_eq!(current["journal_revision"], 1);
    assert_eq!(
        cli(&url, &["show", issue, "--run", run])["run"]["launch"],
        first
    );
    assert_eq!(cli(&url, &["show", issue])["run"]["launch"], current);
    let frozen = ok(get(&read, new_key));
    assert_eq!(frozen["entries"][0]["body"], req["body"]);
    let rejected = get(&wrong_read, new_key).send().unwrap();
    assert_eq!(rejected.status(), 403);
    assert_eq!(
        rejected.text().unwrap(),
        "invalid credentials or run authority"
    );
    assert_eq!(get(&read, key).send().unwrap().status(), 403);
    let receipt = ok(post(&journal, new_key, &late));
    assert_eq!(receipt["state"], "implement");
    let v = cli(&url, &["show", issue])["version"].clone();
    ok(post(
        &format!("{new_route}/workflow/complete"),
        new_key,
        &json!({"execution_id":owner,"report":{"workflow_revision":13,"base_version":v}}),
    ));
    assert_eq!(
        post(
            &journal,
            new_key,
            &json!({"execution_id":owner,"request_id":Uuid::new_v4(),"body":"fresh after exit"})
        )
        .send()
        .unwrap()
        .status(),
        409
    );
    let mut wrong_replay = late.clone();
    wrong_replay["execution_id"] = json!(contender);
    let rejected = post(&journal, new_key, &wrong_replay).send().unwrap();
    assert_eq!(rejected.status(), 403);
    assert_eq!(
        rejected.text().unwrap(),
        "invalid credentials or run authority"
    );
    assert_eq!(ok(get(&read, new_key))["through"], 1);
    assert_eq!(
        ok(get(&format!("{url}/v1/journals/13/shipped"), USER))["through"],
        0
    );
    let owner_history = ok(get(&format!("{url}/v1/journals/13/implement"), USER));
    assert_eq!(owner_history["through"], 2);
    rustix::process::kill_process(
        rustix::process::Pid::from_child(&server.0),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(server.wait_for_exit().success());
    let (_server, url) = f.server("base");
    let new_route = format!("{url}/v1/runs/{second}");
    let journal = format!("{new_route}/journal");
    let read = format!("{journal}?execution_id={owner}");
    assert_eq!(ok(get(&read, new_key)), frozen);
    assert_eq!(ok(post(&journal, new_key, &late)), receipt);
    let wrong_read = format!("{journal}?execution_id={contender}");
    assert_eq!(get(&wrong_read, new_key).send().unwrap().status(), 403);
    assert_eq!(
        post(&journal, new_key, &wrong_replay)
            .send()
            .unwrap()
            .status(),
        403
    );
    ok(post(
        &format!("{new_route}/finish"),
        new_key,
        &json!({"execution_id":owner,"report":{"process":{"status":"exited","code":0,"revision":f.revision}}}),
    ));
    assert_eq!(get(&read, new_key).send().unwrap().status(), 403);
    assert_eq!(post(&journal, new_key, &late).send().unwrap().status(), 403);
    assert_eq!(
        ok(get(&format!("{url}/v1/journals/13/implement"), USER)),
        owner_history
    );
    stop(&url, second, &owner.to_string());

    let builtin = new_issue(&url, "same named state on revision two");
    let (_builtin_stream, b) = assignment(&url);
    let other = cli(&url, &["show", &builtin]);
    assert_eq!(other["run"]["id"], b["run_id"]);
    assert_eq!(other["run"]["launch"]["journal_revision"], 0);
    assert_eq!(
        other["run"]["launch"]["guidance"],
        "base\n\nproject instructions\n\nbuiltin only"
    );
    assert_eq!(
        ok(get(&format!("{url}/v1/journals/2/implement"), USER))["through"],
        0
    );
    let visible = json!(issue_activity(&url, issue, 0)).to_string();
    for private in [
        "private instructions",
        "rearmed instructions",
        "revision thirteen journal",
        "before transition",
        key,
        new_key,
    ] {
        assert!(!visible.contains(private));
    }
}

#[test]
fn owner_discovers_latest_prompt_metadata_in_stable_pages() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let index = format!("{url}/v1/prompts");
    assert_eq!(
        ok(get(&index, USER)),
        json!({"next_cursor":null,"items":[]})
    );

    let ids: Vec<_> = (0..34).map(|_| Uuid::new_v4()).collect();
    let path = |item: Uuid| format!("{index}/{item}");
    for (i, item) in ids.iter().enumerate() {
        let state = (i >= 32).then_some("implement");
        prompt(&path(*item), USER, 0, state, Some("private prompt text"))
            .error_for_status()
            .unwrap();
    }
    prompt(&path(ids[33]), USER, 1, Some("implement"), None)
        .error_for_status()
        .unwrap();
    let issue = new_issue(&url, "prompt discovery");
    let (_stream, assignment) = assignment(&url);
    let run = assignment["run_id"].as_str().unwrap();
    let key = assignment["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    let route = format!("{url}/v1/runs/{run}");
    post(
        &format!("{route}/start"),
        key,
        &json!({"execution_id":execution}),
    )
    .send()
    .unwrap()
    .error_for_status()
    .unwrap();
    let launch = ok(get(&format!("{route}/launch"), key));
    assert_eq!(launch["issue_id"], issue);

    assert_eq!(http().get(&index).send().unwrap().status(), 403);
    for actor in [RUNNER, EXTERNAL, key] {
        assert_eq!(get(&index, actor).send().unwrap().status(), 403);
    }
    let first = ok(get(&index, USER));
    let items = first["items"].as_array().unwrap();
    assert_eq!(
        items
            .iter()
            .map(|entry| entry["item"].clone())
            .collect::<Vec<_>>(),
        ids[..32].iter().map(|item| json!(item)).collect::<Vec<_>>()
    );
    assert_eq!(
        items[0],
        json!({"item":ids[0],"revision":1,"workflow_revision":null,
        "state":null,"name":"same","retired":false})
    );

    let added = Uuid::new_v4();
    prompt(&path(ids[32]), USER, 1, None, Some("new project scope"))
        .error_for_status()
        .unwrap();
    prompt(&path(added), USER, 0, None, Some("new item"))
        .error_for_status()
        .unwrap();

    let cursor = first["next_cursor"].as_str().unwrap();
    let next = format!("{index}?cursor={cursor}");
    let second = ok(get(&next, USER));
    assert_eq!(
        second,
        json!({"next_cursor":null,"items":[
            {"item":ids[32],"revision":1,"workflow_revision":2,"state":"implement","name":"same","retired":false},
            {"item":ids[33],"revision":2,"workflow_revision":2,"state":"implement","name":"same","retired":true}
        ]})
    );
    let fresh = ok(get(&index, USER));
    let fresh_cursor = fresh["next_cursor"].as_str().unwrap();
    assert_ne!(cursor, fresh_cursor);
    let next = format!("{index}?cursor={fresh_cursor}");
    let second = ok(get(&next, USER));
    assert_eq!(
        second,
        json!({"next_cursor":null,"items":[
            {"item":ids[32],"revision":2,"workflow_revision":null,"state":null,"name":"same","retired":false},
            {"item":ids[33],"revision":2,"workflow_revision":2,"state":"implement","name":"same","retired":true},
            {"item":added,"revision":1,"workflow_revision":null,"state":null,"name":"same","retired":false}
        ]})
    );
    for suffix in [
        "cursor=",
        "cursor=1",
        "cursor=1.2.3",
        "cursor=-1.35",
        "cursor=1.999999999999999999999",
        "cursor=35.32",
        "cursor=35.35",
        "cursor=35.37",
        "cursor=1.100",
    ] {
        assert_eq!(
            get(&format!("{index}?{suffix}"), USER)
                .send()
                .unwrap()
                .status(),
            422
        );
    }
    assert_eq!(ok(get(&path(ids[32]), USER))["body"], "new project scope");
    assert_eq!(
        ok(get(&format!("{}?revision=1", path(ids[32])), USER))["body"],
        "private prompt text"
    );
    assert_eq!(ok(get(&format!("{route}/launch"), key)), launch);
}
