use super::declarations::{claim_fixture, connect_work, register};
use super::*;
use reqwest::StatusCode;
use reqwest::blocking::Response;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

fn json_response(response: Response) -> Value {
    let status = response.status();
    let body = response.text().unwrap();
    assert!(status.is_success(), "{status}: {body}");
    serde_json::from_str(&body).unwrap()
}

fn success(cmd: &mut Command) -> Value {
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn serve(path: &Path) -> (Process, String) {
    let mut child = Process(
        command()
            .env("SHUNT_SERVER_SEED", SEED)
            .args(["serve", "--listen", "127.0.0.1:0", "--deployment"])
            .arg(path)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stdout = child.0.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(BufReader::new(stdout).lines().next());
    });
    let url = rx
        .recv_timeout(WAIT)
        .expect("deployment readiness")
        .expect("deployment stopped before announcing readiness")
        .unwrap();
    (child, url)
}

fn post(url: &str, key: &str, body: Value) -> Response {
    http()
        .post(url)
        .bearer_auth(key)
        .json(&body)
        .send()
        .unwrap()
}

fn get(url: &str, key: &str) -> Response {
    http().get(url).bearer_auth(key).send().unwrap()
}

fn shutdown(mut server: Process) {
    rustix::process::kill_process(
        rustix::process::Pid::from_child(&server.0),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(server.wait_for_exit().success());
}

fn new_issue(url: &str, key: &str, instance: &str) -> Value {
    success(
        command()
            .env("SHUNT_SERVER", url)
            .env("SHUNT_API_KEY", key)
            .args([
                "--instance",
                instance,
                "issue",
                "create",
                "--title",
                instance,
            ]),
    )
}

#[test]
fn deployment_runner_has_one_slot_across_instances_through_held_restore() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    let bundle = root.path().join("backup");
    let restored = root.path().join("restored");
    fs::DirBuilder::new().mode(0o700).create(&source).unwrap();
    let key_file = root.path().join("owner.key");
    let proof = success(
        command()
            .args(["member", "key", "--key-file"])
            .arg(&key_file),
    );
    let owner = fs::read_to_string(&key_file).unwrap();
    let owner = owner.trim();
    let maintenance = |subcommand| {
        let mut cmd = Command::new("/bin/sh");
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("SHUNT_SERVER_SEED", SEED)
            .args([
                "-c",
                r#"umask 000; exec "$@""#,
                "fixture",
                BIN,
                "instance",
                subcommand,
            ]);
        cmd
    };
    success(
        maintenance("init")
            .args(["--deployment"])
            .arg(&source)
            .args([
                "--user",
                "alice",
                "--fingerprint",
                proof["fingerprint"].as_str().unwrap(),
            ]),
    );
    for id in ["alpha", "beta"] {
        success(
            maintenance("create")
                .args(["--deployment"])
                .arg(&source)
                .args([id, "--owner", "alice"]),
        );
    }
    let assert_private = |root: &Path| {
        let mode = |path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(root.to_owned()), 0o700);
        assert_eq!(mode(root.join("registry.sqlite3")), 0o600);
        assert_eq!(mode(root.join("instances")), 0o700);
        for instance in fs::read_dir(root.join("instances")).unwrap() {
            assert_eq!(mode(instance.unwrap().path()), 0o600);
        }
    };
    assert_private(&source);
    let (server, url) = serve(&source);
    // Owner keys are deployment-owned. A rotation does not lose instance
    // ownership, but the former key loses authorization in both instances.
    let replacement_file = root.path().join("owner-replacement.key");
    let replacement_proof = success(
        command()
            .args(["member", "key", "--key-file"])
            .arg(&replacement_file),
    );
    let change_key = |method, url: &str, name: &str, key: &str, body: Value| {
        http()
            .request(method, format!("{url}/v1/member-keys/{name}"))
            .bearer_auth(key)
            .json(&body)
            .send()
            .unwrap()
    };
    assert_eq!(
        change_key(
            reqwest::Method::DELETE,
            &url,
            "default",
            owner,
            json!({"generation":1})
        )
        .status(),
        StatusCode::CONFLICT
    );
    let replacement = fs::read_to_string(&replacement_file).unwrap();
    let replacement = replacement.trim();
    let rotate = json!({"generation":1,"fingerprint":replacement_proof["fingerprint"]});
    assert_eq!(
        json_response(change_key(
            reqwest::Method::PUT,
            &url,
            "default",
            owner,
            rotate.clone()
        ))["generation"],
        2
    );
    assert_eq!(
        json_response(change_key(
            reqwest::Method::PUT,
            &url,
            "default",
            replacement,
            rotate
        ))["generation"],
        2
    );
    for id in ["alpha", "beta"] {
        let restore = format!("{url}/instances/{id}/v1/restore");
        assert_eq!(get(&restore, owner).status(), StatusCode::FORBIDDEN);
        assert_eq!(get(&restore, replacement).status(), StatusCode::OK);
    }
    assert_eq!(
        get(&format!("{url}/v1/member-keys"), owner).status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get(&format!("{url}/v1/instances"), owner).status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        json_response(get(&format!("{url}/v1/instances"), replacement)),
        json!(["alpha", "beta"])
    );
    let retired_owner = owner;
    let owner = replacement;
    let scoped = |url: &str, id: &str| format!("{url}/instances/{id}");
    let registered = json_response(post(
        &format!("{url}/v1/runners"),
        owner,
        json!({
            "name":"local test runner","bearer":RUNNER
        }),
    ));
    let runner = registered["id"].as_str().unwrap();
    let mut scopes = Vec::new();
    for id in ["alpha", "beta"] {
        let instance = scoped(&url, id);
        http().put(format!("{instance}/v1/policy"))
            .bearer_auth(owner)
            .json(&json!({"base_revision":1,"source":"package shunt.routing\ndestination := {\"kind\":\"agent\"}"}))
            .send().unwrap().error_for_status().unwrap();
        let project = json_response(get(
            &format!("{instance}/v1/projects/default/pickup"),
            owner,
        ));
        scopes.push(json!({
            "instance_id":id,"project_id":"default",
            "workflow":project["default_workflow_id"],
            "state":WorkflowStateId::IMPLEMENT.as_str()
        }));
    }
    let mut declaration =
        serde_json::to_value(shunt::runner_declaration::Declaration::local_command()).unwrap();
    declaration["enabled_agents"] = json!(scopes);
    let open = |url| {
        BufReader::new(
            connect_work(url, RUNNER, &declaration, WAIT)
                .error_for_status()
                .unwrap(),
        )
    };

    let beta_issue = new_issue(&url, owner, "beta");
    let mut stream = open(&url);
    let beta_offer = frame(&mut stream);
    assert_eq!(beta_offer["instance_id"], "beta");
    let alpha_issue = new_issue(&url, owner, "alpha");
    assert_eq!(alpha_issue["number"], beta_issue["number"]);
    let issue_in = |instance: &str| {
        let issue = match instance {
            "alpha" => &alpha_issue,
            "beta" => &beta_issue,
            _ => panic!("unexpected fixture instance: {instance}"),
        };
        issue["issue_id"].as_str().unwrap()
    };
    let projects =
        |url: &str, instance: &str| format!("{}/v1/projects/default", scoped(url, instance));
    let issue_path =
        |url: &str, instance: &str, id: &str| format!("{}/issues/{id}", projects(url, instance));
    let show = |url: &str, instance: &str| {
        json_response(get(&issue_path(url, instance, issue_in(instance)), owner))
    };
    let alpha_offer = loop {
        let offer = frame(&mut stream);
        if offer["instance_id"] == "alpha" {
            break offer;
        }
    };
    let alpha_request = Uuid::new_v4();
    let beta_request = Uuid::new_v4();
    let ready = std::sync::Barrier::new(2);
    let (alpha, beta) = thread::scope(|scope| {
        let alpha = scope.spawn(|| {
            ready.wait();
            register(&url, alpha_request, &alpha_offer)
        });
        ready.wait();
        let beta = register(&url, beta_request, &beta_offer);
        (alpha.join().unwrap(), beta)
    });
    let (winner_id, request, winning_offer, assignment, sibling_id, losing_offer, refused) =
        if alpha.status().is_success() {
            (
                "alpha",
                alpha_request,
                &alpha_offer,
                alpha,
                "beta",
                &beta_offer,
                beta,
            )
        } else {
            (
                "beta",
                beta_request,
                &beta_offer,
                beta,
                "alpha",
                &alpha_offer,
                alpha,
            )
        };
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    assert!(refused.text().unwrap().contains("runner slot is occupied"));
    let assignment = json_response(assignment);
    assert_eq!(
        json_response(register(&url, request, winning_offer)),
        assignment
    );
    assert_eq!(
        register(&url, request, losing_offer).status(),
        StatusCode::CONFLICT
    );

    let pickup = |url: &str, revision: i64, paused: bool| {
        json_response(
            http()
                .put(format!("{url}/v1/runners/{runner}/pickup"))
                .bearer_auth(owner)
                .json(&json!({"base_revision":revision,"paused":paused}))
                .send()
                .unwrap(),
        )
    };
    assert_eq!(pickup(&url, 1, true), json!({"paused":true,"revision":2}));
    assert_eq!(pickup(&url, 1, true), json!({"paused":true,"revision":2}));
    assert_eq!(
        json_response(register(&url, request, winning_offer)),
        assignment
    );

    let run = assignment["run_id"].as_str().unwrap();
    let run_key = assignment["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    assert_eq!(
        post(
            &format!("{url}/v1/runs/{run}/start"),
            run_key,
            json!({"execution_id":execution})
        )
        .status(),
        StatusCode::CONFLICT,
    );
    assert_eq!(pickup(&url, 2, false), json!({"paused":false,"revision":3}));
    assert_eq!(
        post(
            &format!("{url}/v1/runs/{run}/start"),
            run_key,
            json!({"execution_id":execution})
        )
        .status(),
        204
    );
    let old_claim = claim_fixture(&url, run, run_key, execution);
    assert!(!old_claim.is_empty());
    let history_comment = Uuid::new_v4();
    for instance in ["alpha", "beta"] {
        post(
            &format!(
                "{}/comments",
                issue_path(&url, instance, issue_in(instance))
            ),
            owner,
            json!({"request_id":history_comment,"body":instance,"blind":true}),
        )
        .error_for_status()
        .unwrap();
    }
    assert!(
        !get(
            &format!("{}/v1/agents/{run}", scoped(&url, sibling_id)),
            owner
        )
        .status()
        .is_success()
    );
    let holds = |url| json_response(get(&format!("{url}/v1/runner/holds"), RUNNER));
    assert_eq!(holds(&url), json!([run]));
    let activity = |url| json_response(get(&format!("{url}/v1/runners/activity"), owner));
    let cursor = activity(&url)["next_cursor"].as_str().unwrap().to_owned();

    drop(stream);
    shutdown(server);
    let backup = success(
        maintenance("backup")
            .args(["--deployment"])
            .arg(&source)
            .arg(&bundle),
    );
    assert_eq!(backup["instances"][winner_id]["stop_holds"], 1);
    assert_eq!(backup["instances"][sibling_id]["stop_holds"], 0);
    success(maintenance("verify").arg(&bundle));
    success(maintenance("restore").arg(&bundle).arg(&restored));
    assert_private(&restored);
    let (server, url) = serve(&restored);
    let instances = format!("{url}/v1/instances");
    assert_eq!(
        json_response(get(&instances, owner)),
        json!(["alpha", "beta"])
    );
    for key in [retired_owner, RUNNER, run_key] {
        assert_eq!(get(&instances, key).status(), StatusCode::FORBIDDEN);
    }
    for (instance, other) in [("alpha", "beta"), ("beta", "alpha")] {
        let restored_issue = json_response(get(&issue_path(&url, instance, "1"), owner));
        assert_eq!(restored_issue["issue_id"], issue_in(instance));
        assert_eq!(restored_issue["title"], instance);
        assert_eq!(
            get(&issue_path(&url, other, issue_in(instance)), owner).status(),
            StatusCode::NOT_FOUND,
        );
        let comments = json_response(get(
            &format!(
                "{}/comments",
                issue_path(&url, instance, issue_in(instance))
            ),
            owner,
        ));
        assert_eq!(comments["items"].as_array().unwrap().len(), 1);
        assert_eq!(comments["items"][0]["body"], instance);
    }
    let old_history_path = format!("{}/v1/agents/{run}", scoped(&url, winner_id));
    let restored_history = json_response(get(&old_history_path, owner));
    assert_eq!(restored_history["runner_name"], "local test runner");
    assert_eq!(restored_history["harness"], "local-command");
    assert_eq!(restored_history["claims"].as_array().unwrap().len(), 1);
    assert_eq!(restored_history["claims"][0]["id"], old_claim);
    assert_eq!(
        restored_history["claims"][0]["issue_id"],
        issue_in(winner_id)
    );
    assert_eq!(
        get(
            &format!("{}/v1/agents/{run}", scoped(&url, sibling_id)),
            owner
        )
        .status(),
        StatusCode::NOT_FOUND,
    );
    assert_eq!(holds(&url), json!([run]));
    assert_eq!(
        post(
            &format!("{url}/v1/runs/{run}/start"),
            run_key,
            json!({"execution_id":execution})
        )
        .status(),
        StatusCode::CONFLICT,
        "an admitted execution's pre-restore start replay must not renew its authority",
    );
    let old_queue = http()
        .get(format!("{url}/v1/agents/{run}/queue"))
        .bearer_auth(run_key)
        .query(&[("execution_id", execution)])
        .send()
        .unwrap();
    assert_eq!(old_queue.status(), StatusCode::CONFLICT);
    assert_eq!(
        http()
            .get(format!("{url}/v1/runners/activity"))
            .bearer_auth(owner)
            .query(&[("after", cursor)])
            .send()
            .unwrap()
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let restore_path = |id: &str| format!("{}/v1/restore", scoped(&url, id));
    let restore_id = |id: &str| json_response(get(&restore_path(id), owner))["restore_id"].clone();
    let winner_hold = restore_id(winner_id);
    let sibling_hold = restore_id(sibling_id);
    assert!(winner_hold.is_string() && sibling_hold.is_string());
    assert_ne!(winner_hold, sibling_hold);
    let release = |id: &str, hold: &Value| {
        post(
            &restore_path(id),
            owner,
            json!({"restore_id":hold,"original_fenced":true}),
        )
    };
    assert!(release(sibling_id, &sibling_hold).status().is_success());
    assert_eq!(
        release(winner_id, &winner_hold).status(),
        StatusCode::CONFLICT
    );
    let stop = |executor| {
        post(
            &format!("{url}/v1/runs/{run}/ownership"),
            RUNNER,
            json!({"execution_id":executor,"observation":"stopped"}),
        )
    };
    assert!(stop(Uuid::new_v4()).status().is_success());
    assert_eq!(holds(&url), json!([run]));
    assert!(stop(execution).status().is_success());
    assert_eq!(holds(&url), json!([]));

    // The original instance is still held. The matching stop alone releases
    // its charge so its independently activated sibling may run.
    let mut stream = open(&url);
    let offer = frame(&mut stream);
    assert_eq!(offer["instance_id"], sibling_id);
    // Probe the held scope with the current connection generation while
    // capacity is free, so a stale session or the slot limit cannot mask it.
    let mut held_offer = winning_offer.clone();
    held_offer["generation"] = offer["generation"].clone();
    let held_launch = register(&url, Uuid::new_v4(), &held_offer);
    assert_eq!(held_launch.status(), StatusCode::CONFLICT);
    assert_eq!(held_launch.text().unwrap(), "dispatch held after restore");
    let assignment = json_response(register(&url, Uuid::new_v4(), &offer));
    let complete = |instance: &str, run: &str, key: &str, execution: Uuid| {
        let before = show(&url, instance);
        assert_eq!(before["claim"]["run_id"], run);
        post(
            &format!("{url}/v1/agents/{run}/issues/{}/action", issue_in(instance)),
            key,
            json!({"execution_id":execution,"action":"complete","body":{
                "base_version":before["version"],"workflow_revision":before["workflow_revision"]
            }}),
        )
        .error_for_status()
        .unwrap();
        let after = show(&url, instance);
        assert_eq!(after["workflow_state"], WorkflowStateId::DONE.as_str());
        assert!(after["claim"].is_null());
    };
    assert_eq!(
        json_response(get(&format!("{url}/v1/runners/{runner}/pickup"), owner)),
        json!({"paused":false,"revision":3,"backoff_until":null})
    );

    // The old credential loses its stream, reservations and agent authority
    // as one registry fence. Only its exact stop can return its occupied slot.
    let run = assignment["run_id"].as_str().unwrap();
    let run_key = assignment["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    assert_eq!(
        post(
            &format!("{url}/v1/runs/{run}/start"),
            run_key,
            json!({"execution_id":execution})
        )
        .status(),
        204
    );
    assert!(!claim_fixture(&url, run, run_key, execution).is_empty());
    complete(sibling_id, run, run_key, execution);
    assert_eq!(restore_id(sibling_id), Value::Null);
    assert_eq!(restore_id(winner_id), winner_hold);
    assert_eq!(
        show(&url, winner_id)["workflow_state"],
        WorkflowStateId::IMPLEMENT.as_str()
    );
    assert_eq!(
        release(winner_id, &sibling_hold).status(),
        StatusCode::CONFLICT
    );
    assert!(release(winner_id, &winner_hold).status().is_success());

    // Keep the active-claim fence covered during key rotation, using different
    // work from the issue already completed while the sibling was held.
    let rotation_issue = new_issue(&url, owner, sibling_id);
    wait_until_named("rotation fixture issue routes to its agent", || {
        let candidates = json_response(
            http()
                .get(format!("{url}/v1/agents/{run}/queue"))
                .bearer_auth(run_key)
                .query(&[("execution_id", execution)])
                .send()
                .unwrap(),
        );
        candidates
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["issue"] == rotation_issue["issue_id"])
    });
    assert!(!claim_fixture(&url, run, run_key, execution).is_empty());
    let successor = format!("sk-shn-{}", "73".repeat(32));
    let rotate = |replacement: &str| {
        http()
            .put(format!("{url}/v1/runners/{runner}/key"))
            .bearer_auth(owner)
            .json(&json!({"generation":1,"bearer":replacement}))
            .send()
            .unwrap()
    };
    let rotated = json_response(rotate(&successor));
    assert_eq!(rotated, json!({"generation":2,"revoked":false}));
    assert_eq!(json_response(rotate(&successor)), rotated);
    assert_eq!(rotate(RUNNER).status(), StatusCode::CONFLICT);
    assert_eq!(
        connect_work(&url, RUNNER, &declaration, WAIT).status(),
        StatusCode::FORBIDDEN
    );
    let idle = http()
        .get(format!("{url}/v1/agents/{run}/queue"))
        .bearer_auth(run_key)
        .query(&[("execution_id", execution)])
        .send()
        .unwrap();
    assert_eq!(idle.status(), StatusCode::FORBIDDEN);
    assert_eq!(holds(&url), json!([run]));
    let stop_path = format!("{url}/v1/runs/{run}/ownership");
    let stop = json!({"execution_id":execution,"observation":"stopped"});
    assert_eq!(
        post(&stop_path, &successor, stop.clone()).status(),
        StatusCode::NOT_FOUND
    );
    // Both Stores have a generation-one projection. The replacement must
    // connect before the old executor's stop, without taking its slot.
    let replacement_stream = connect_work(&url, &successor, &declaration, WAIT)
        .error_for_status()
        .unwrap();
    assert_eq!(holds(&url), json!([run]));
    assert!(post(&stop_path, RUNNER, stop).status().is_success());
    assert_eq!(holds(&url), json!([]));

    // Keep the broad rotation check above. For the final work proof, select
    // only the original winning scope: the rotation fixture may now be
    // queued in its sibling, which need not yield the next offer.
    let mut winner_only = declaration.clone();
    winner_only["enabled_agents"]
        .as_array_mut()
        .unwrap()
        .retain(|scope| scope["instance_id"] == winner_id);
    assert_eq!(winner_only["enabled_agents"].as_array().unwrap().len(), 1);
    let mut winner_stream = BufReader::new(
        connect_work(&url, &successor, &winner_only, WAIT)
            .error_for_status()
            .unwrap(),
    );
    drop(replacement_stream);
    let fresh_offer = frame(&mut winner_stream);
    assert_eq!(fresh_offer["instance_id"], winner_id);
    let resumed = json_response(post(
        &format!("{url}/v1/agent-launches"),
        &successor,
        json!({"request":Uuid::new_v4(),"available":fresh_offer}),
    ));
    let fresh_id = resumed["run_id"].as_str().unwrap();
    let fresh_key = resumed["run_key"].as_str().unwrap();
    assert_ne!(fresh_id, run);
    let fresh_execution = Uuid::new_v4();
    assert_eq!(
        post(
            &format!("{url}/v1/runs/{fresh_id}/start"),
            fresh_key,
            json!({"execution_id":fresh_execution})
        )
        .status(),
        StatusCode::NO_CONTENT,
    );
    assert!(!claim_fixture(&url, fresh_id, fresh_key, fresh_execution).is_empty());
    complete(winner_id, fresh_id, fresh_key, fresh_execution);
    assert_eq!(restore_id(winner_id), Value::Null);
    assert_eq!(
        show(&url, sibling_id)["workflow_state"],
        WorkflowStateId::DONE.as_str()
    );
    let fresh_stop = post(
        &format!("{url}/v1/runs/{fresh_id}/ownership"),
        &successor,
        json!({"execution_id":fresh_execution,"observation":"stopped"}),
    );
    assert!(fresh_stop.status().is_success());
    drop(winner_stream);
    drop(stream);
    shutdown(server);
    let rotated_bundle = root.path().join("rotated-backup");
    success(
        maintenance("backup")
            .args(["--deployment"])
            .arg(&restored)
            .arg(&rotated_bundle),
    );
    success(maintenance("verify").arg(&rotated_bundle));
}

#[test]
fn explicit_instance_selection_distinguishes_two_owners_and_named_integrations() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("distinct-owners");
    fs::DirBuilder::new().mode(0o700).create(&source).unwrap();
    let key = |name: &str| {
        let path = root.path().join(format!("{name}.key"));
        let output = success(command().args(["member", "key", "--key-file"]).arg(&path));
        let bearer = fs::read_to_string(path).unwrap().trim().to_owned();
        (bearer, output["fingerprint"].as_str().unwrap().to_owned())
    };
    let (alice, alice_proof) = key("alice");
    let (bob, bob_proof) = key("bob");
    let (carol, carol_proof) = key("carol");
    let instance_command = |verb| {
        let mut cmd = command();
        cmd.env("SHUNT_SERVER_SEED", SEED)
            .args(["instance", verb, "--deployment"])
            .arg(&source);
        cmd
    };
    success(instance_command("init").args(["--user", "alice", "--fingerprint", &alice_proof]));
    success(instance_command("create").args(["work", "--owner", "alice"]));
    let (server, url) = serve(&source);
    post(
        &format!("{url}/instances/work/v1/members"),
        &alice,
        json!({"id":"bob","fingerprint":bob_proof}),
    )
    .error_for_status()
    .unwrap();
    post(
        &format!("{url}/instances/work/v1/members"),
        &alice,
        json!({"id":"carol","fingerprint":carol_proof}),
    )
    .error_for_status()
    .unwrap();
    shutdown(server);
    success(instance_command("create").args(["lab", "--owner", "bob"]));
    let (_server, url) = serve(&source);
    assert_eq!(get(&format!("{url}/healthz"), "").status(), StatusCode::OK);
    wait_until(|| get(&format!("{url}/readyz"), "").status() == StatusCode::OK);
    let instances_url = format!("{url}/v1/instances");
    assert_eq!(json_response(get(&instances_url, &alice)), json!(["work"]));
    assert_eq!(
        json_response(get(&instances_url, &bob)),
        json!(["lab", "work"])
    );
    assert_eq!(json_response(get(&instances_url, &carol)), json!(["work"]));
    assert_eq!(
        success(
            command()
                .env("SHUNT_SERVER", &url)
                .env("SHUNT_API_KEY", &bob)
                .args(["instance", "list"])
        ),
        json!(["lab", "work"])
    );

    let runner = json_response(post(
        &format!("{url}/v1/runners"),
        &alice,
        json!({"name":"Alice's cooldown runner","bearer":RUNNER}),
    ));
    let runner = runner["id"].as_str().unwrap();
    let pickup = format!("{url}/v1/runners/{runner}/pickup");
    assert_eq!(
        json_response(get(&pickup, &alice)),
        json!({"paused":false,"revision":1,"backoff_until":null})
    );
    let project = json_response(get(
        &format!("{url}/instances/work/v1/projects/default/pickup"),
        &alice,
    ));
    let mut declaration =
        serde_json::to_value(shunt::runner_declaration::Declaration::local_command()).unwrap();
    declaration["enabled_agents"] = json!([{
        "instance_id":"work","project_id":"default",
        "workflow":project["default_workflow_id"],"state":WorkflowStateId::IMPLEMENT.as_str()
    }]);
    let stream = connect_work(&url, RUNNER, &declaration, WAIT)
        .error_for_status()
        .unwrap();
    declaration["sequence"] = json!(2);
    declaration["backoff_seconds"] = json!(3600);
    assert_eq!(
        super::declarations::replace(
            &url,
            RUNNER,
            super::declarations::generation(&stream),
            &declaration
        ),
        204
    );
    let visible = success(
        command()
            .env("SHUNT_SERVER", &url)
            .env("SHUNT_API_KEY", &alice)
            .args(["runner", "show", runner]),
    );
    assert_eq!(visible["paused"], false);
    assert_eq!(visible["revision"], 1);
    assert!(visible["backoff_until"].as_i64().unwrap() > 0);
    assert_eq!(get(&pickup, &bob).status(), StatusCode::NOT_FOUND);
    assert_eq!(get(&pickup, RUNNER).status(), StatusCode::FORBIDDEN);
    drop(stream);

    post(
        &format!("{url}/instances/work/v1/members/carol/revoke"),
        &alice,
        json!({}),
    )
    .error_for_status()
    .unwrap();
    assert_eq!(json_response(get(&instances_url, &carol)), json!([]));
    post(
        &format!("{url}/instances/work/v1/members/bob/revoke"),
        &alice,
        json!({}),
    )
    .error_for_status()
    .unwrap();

    assert_eq!(json_response(get(&instances_url, &bob)), json!(["lab"]));
    assert_eq!(
        get(&instances_url, "sk-shu-not-an-active-key").status(),
        StatusCode::FORBIDDEN
    );
    let a = new_issue(&url, &alice, "work");
    let b = new_issue(&url, &bob, "lab");
    assert_eq!(a["number"], b["number"]);
    let show = |instance: Option<&str>, owner: &str| {
        let mut cmd = command();
        if let Some(id) = instance {
            cmd.args(["--instance", id]);
        }
        cmd.env("SHUNT_SERVER", &url)
            .env("SHUNT_API_KEY", owner)
            .args(["issue", "show", "default/1"])
            .output()
            .unwrap()
    };
    for (own, other, owner, issue) in [("work", "lab", &alice, a), ("lab", "work", &bob, b)] {
        let visible = show(Some(own), owner);
        assert!(
            visible.status.success(),
            "{}",
            String::from_utf8_lossy(&visible.stderr)
        );
        let item: Value = serde_json::from_slice(&visible.stdout).unwrap();
        assert_eq!(item["issue_id"], issue["issue_id"]);
        let foreign = show(Some(other), owner);
        assert!(!foreign.status.success() && foreign.stdout.is_empty());
        let omitted = show(None, owner);
        assert!(!omitted.status.success() && omitted.stdout.is_empty());
    }

    let workflow = Uuid::new_v4();
    let state = Uuid::new_v4();
    json_response(post(
        &format!("{url}/instances/work/v1/workflows"),
        &alice,
        json!({
            "id": workflow, "name": "Work-only workflow", "initial_state_id": state,
            "states": [{"id":state,"name":"Work intake","category":"active","position":0}],
            "transitions": [],
        }),
    ));
    let create_with_workflow = |instance: &str, key: &str| {
        post(
            &format!("{url}/instances/{instance}/v1/projects/default/issues"),
            key,
            json!({"title":"Use the work graph","request_id":Uuid::new_v4(),"workflow_id":workflow}),
        )
    };
    assert_eq!(
        create_with_workflow("work", &bob).status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        create_with_workflow("lab", &bob).status(),
        StatusCode::NOT_FOUND
    );
    let issue = json_response(create_with_workflow("work", &alice));
    let view = json_response(get(
        &format!("{url}/instances/work/v1/projects/default/issues/2"),
        &alice,
    ));
    assert_eq!(view["issue_id"], issue["issue_id"]);
    assert_eq!(view["workflow_state"], json!(state));
    assert_eq!(
        get(
            &format!("{url}/instances/lab/v1/projects/default/issues/2"),
            &bob,
        )
        .status(),
        StatusCode::NOT_FOUND
    );

    let work_issue = issue["issue_id"].as_str().unwrap();
    let work_comments =
        format!("{url}/instances/work/v1/projects/default/issues/{work_issue}/comments");
    let lab_comments =
        format!("{url}/instances/lab/v1/projects/default/issues/{work_issue}/comments");
    json_response(post(
        &work_comments,
        &alice,
        json!({
            "request_id":Uuid::new_v4(),"blind":true,"body":"Work-only first comment",
        }),
    ));
    let edit = |path: &str, key| {
        http()
            .patch(format!("{path}/2"))
            .bearer_auth(key)
            .json(&json!({
                "request_id":Uuid::new_v4(),"base_revision":1,"body":"Work-only correction",
            }))
            .send()
            .unwrap()
    };
    assert_eq!(edit(&work_comments, &bob).status(), StatusCode::FORBIDDEN);
    assert_eq!(edit(&lab_comments, &bob).status(), StatusCode::NOT_FOUND);
    assert_eq!(
        get(&format!("{lab_comments}/2/history"), &bob).status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(json_response(edit(&work_comments, &alice))["revision"], 2);
    assert_eq!(
        json_response(get(&format!("{work_comments}/2/history"), &alice))["items"][1]["body"],
        "Work-only correction"
    );

    let register_actor = |instance: &str, owner: &str| {
        let base = format!("{url}/instances/{instance}/v1/integrations/ci");
        let registered = json_response(
            http()
                .put(format!("{base}/key"))
                .bearer_auth(owner)
                .json(&json!({"expected":null,"operation":"register"}))
                .send()
                .unwrap(),
        );
        let grant = json_response(get(&format!("{base}/grant"), owner));
        http().put(format!("{base}/grant")).bearer_auth(owner)
            .json(&json!({"expected":grant["version"],"grant":{"scope":"selected","project_ids":["default"],"capabilities":["manage-context","manage-journals"]}}))
            .send().unwrap().error_for_status().unwrap();
        registered["bearer"].as_str().unwrap().to_owned()
    };
    let work_ci = register_actor("work", &alice);
    let lab_ci = register_actor("lab", &bob);
    assert_ne!(work_ci, lab_ci);
    let item = "5dfad185-68e4-4a37-9ded-f2996f309838";
    let state = shunt::workflow::WorkflowStateId::IMPLEMENT.as_str();
    let context = format!("context/items/{item}");
    let journal = format!("states/{state}/journal");
    let endpoint = |instance: &str, resource: &str| {
        format!("{url}/instances/{instance}/v1/projects/default/{resource}")
    };
    for (instance, key) in [("work", &work_ci), ("lab", &lab_ci)] {
        let put = http()
            .put(endpoint(instance, &context))
            .bearer_auth(key)
            .json(&json!({
                "base_revision":0,"item":{
                    "scope":{"scope":"project","project_id":"default"},
                    "position":0,"name":"local","payload":{"kind":"prompt","body":instance}
                }
            }))
            .send()
            .unwrap();
        assert_eq!(json_response(put)["revision"], 1);
        let append = post(
            &endpoint(instance, &journal),
            key,
            json!({"request_id":item,"entry":instance}),
        );
        assert_eq!(json_response(append)["version"], 1);
    }
    for (own, other, bearer) in [("work", "lab", work_ci), ("lab", "work", lab_ci)] {
        assert_eq!(get(&instances_url, &bearer).status(), StatusCode::FORBIDDEN);
        assert_eq!(
            json_response(get(&endpoint(own, &context), &bearer))["payload"]["body"],
            own
        );
        assert_eq!(
            json_response(get(&endpoint(own, &journal), &bearer))["body"],
            own
        );
        for resource in [&context, &journal] {
            let foreign = endpoint(other, resource);
            assert_eq!(get(&foreign, &bearer).status(), StatusCode::FORBIDDEN);
        }
        let scoped = |id| format!("{url}/instances/{id}/v1/projects/default/activity");
        assert_eq!(get(&scoped(own), &bearer).status(), StatusCode::OK);
        assert_eq!(get(&scoped(other), &bearer).status(), StatusCode::FORBIDDEN);
        assert_eq!(
            get(&format!("{url}/v1/projects/default/activity"), &bearer).status(),
            StatusCode::NOT_FOUND
        );
    }
}

#[test]
fn instance_list_reports_standalone_is_unsupported() {
    let fixture = Fixture::new();
    let (_server, url) = fixture.server("");
    let output = command()
        .env("SHUNT_SERVER", &url)
        .env("SHUNT_API_KEY", USER)
        .args(["instance", "list"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("Instance listing requires a Shunt deployment."));
    assert!(error.contains("HTTP 404"));
}
